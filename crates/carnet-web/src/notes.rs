//! The viewer's state, in plain Rust (so it is tested natively): this
//! device's identity, its session, and every doc it has: the notes and the
//! vault. What lib.rs binds for the browser.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use carnet_sync::crypto::BlobId;

use carnet_core::export::Picture;
use carnet_core::{compare, doc, name};
use carnet_sync::crypto::{DeviceKey, Random, RecoveryCode, Ring};
use carnet_sync::session::{DeviceInfo, Docs, Event, Identity, PasskeyInfo, Session, Transfer};
use carnet_sync::wire::{AccountRow, InviteRow};
use carnet_sync::vault::{self, Place};
use carnet_sync::{Key, NoteDoc, Origin, Version};

/// Who this browser is: what it logs in with.
#[derive(Clone)]
pub struct Me {
    pub account: Vec<u8>,
    pub device: Vec<u8>,
    pub key: DeviceKey,
    pub ring: Ring,
}

fn put(out: &mut Vec<u8>, b: &[u8]) {
    out.extend((b.len() as u32).to_be_bytes());
    out.extend(b);
}

fn take<'a>(b: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (n, rest) = b.split_at_checked(4)?;
    let n = u32::from_be_bytes(n.try_into().ok()?) as usize;
    let (v, rest) = rest.split_at_checked(n)?;
    *b = rest;
    Some(v)
}

impl Me {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = b"CRW1".to_vec();
        for part in [&self.account[..], &self.device, &self.key.secret(), &self.ring.to_bytes()] {
            put(&mut out, part);
        }
        out
    }

    pub fn from_bytes(b: &[u8]) -> Option<Me> {
        let mut b = b.strip_prefix(b"CRW1".as_slice())?;
        let account = take(&mut b)?.to_vec();
        let device = take(&mut b)?.to_vec();
        let key = DeviceKey::from_secret(take(&mut b)?.try_into().ok()?);
        let ring = Ring::from_bytes(take(&mut b)?)?;
        Some(Me { account, device, key, ring })
    }
}

/// The docs this browser has: by room, each made as it is first asked for.
pub struct Rooms {
    pub peer: u64,
    pub docs: BTreeMap<String, NoteDoc>,
    /// This browser's device id: each change written here names it.
    pub author: Vec<u8>,
}

impl Rooms {
    fn made(&self) -> NoteDoc {
        let d = NoteDoc::new(self.peer);
        d.set_author(Some(&self.author));
        d
    }
}

impl Docs for Rooms {
    fn rooms(&self) -> Vec<String> {
        let mut r: Vec<String> = self.docs.keys().cloned().collect();
        // The vault first, as the desktop joins it.
        r.sort_by_key(|k| k != vault::ROOM);
        r
    }

    fn doc(&mut self, room: &str) -> &NoteDoc {
        if !self.docs.contains_key(room) {
            let d = self.made();
            self.docs.insert(room.to_string(), d);
        }
        &self.docs[room]
    }
}

/// A note as the library lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub key: String,
    pub title: String,
    pub folder: String,
    pub pinned: bool,
    pub trashed: bool,
    pub snippet: String,
    /// Checkboxes ticked, and in all.
    pub done: usize,
    pub todos: usize,
    /// Its last change, in seconds since 1970.
    pub modified: i64,
}

/// The vault's notes' places, and the notes deleted forever, as one
/// version of it has them.
#[derive(Default)]
struct Placed {
    notes: BTreeMap<Key, Place>,
    gone: BTreeSet<Key>,
}

/// What happened beside the notes, for the page to show.
#[derive(Clone, Debug, PartialEq)]
pub enum Said {
    /// The account's devices, as asked for: this one first.
    Devices(Vec<DeviceInfo>),
    /// A pairing opened: the code for the new device.
    PairCode(String),
    /// A new device came in by the code: its id.
    Paired(Vec<u8>),
    /// The pairing ended with no device let in, and why.
    PairFailed(String),
    /// The recovery code is set on the server.
    RecoverySet,
    /// A new key came (a device was removed): the identity is to be kept
    /// again, or a reload would lose it.
    Rekeyed,
    /// More notes are new here than a login takes, those taken real: the
    /// page connects again now, for the rest.
    MoreToCome,
    /// This browser was removed from the account, on another device; or
    /// (`account`) the whole account, by the server's owner.
    Removed { account: bool },
    /// The browser's app and the server don't get on (`compat`): the
    /// words to show, and whether syncing goes on meanwhile.
    Outdated { message: &'static str, syncing: bool },
    /// Whether this account is the server's owner's, and if it is, the
    /// invites waiting (with the code of each the vault keeps: all made by
    /// the account's devices, but those from before Carnet kept them there)
    /// and every account.
    Invites { owner: bool, waiting: Vec<(InviteRow, Option<String>)>, accounts: Vec<AccountRow> },
    /// A file put in here is on the server, and in the vault: its id.
    Uploaded(String),
    /// What the account keeps on the server, and may, as asked.
    Usage(carnet_sync::session::Usage),
    /// With the devices: whether the server takes passwords, the email the
    /// account's signs in as, and the only one it may (a hosted service:
    /// the email signed up with), if the server holds it to one.
    Password { allowed: bool, id: Option<String>, only: Option<String> },
    /// The password is set, changed, or gone, as asked.
    PasswordSet,
    /// With the devices: the account's passkeys, the oldest first.
    Passkeys(Vec<PasskeyInfo>),
    /// A passkey is added, or taken away, as asked.
    PasskeySet,
    /// The account can write again (a plan renewed, a suspension lifted):
    /// what waited here is on its way, and the read-only words go.
    Writable,
    /// The account can't write for now: the page says so once, in its
    /// status line and the account's card, until [`Said::Writable`].
    ReadOnly,
}

/// A version of a note, as its history lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Past {
    /// Its [`Version`], in hex: what the page names it by.
    pub version: String,
    /// When, in seconds since 1970.
    pub time: i64,
    pub origin: Option<Origin>,
    /// The device that made it, when it said; and whether that's this one.
    pub by: Option<Vec<u8>>,
    pub mine: bool,
    /// Words it added and took away, against the version before.
    pub added: usize,
    pub removed: usize,
}

/// What the library shows of a note, apart from its place: worked out
/// from its text, and kept until the note changes.
#[derive(Clone)]
struct Summary {
    title: Option<String>,
    snippet: String,
    done: usize,
    todos: usize,
    modified: i64,
    empty: bool,
}

impl Summary {
    fn of(d: &NoteDoc) -> Summary {
        let text = d.text();
        let (title, body) = doc::from_markdown(&text);
        let blocks = body.blocks();
        // As the desktop's library has it: the first words, plain.
        let snippet = body.snippet();
        let (mut done, mut todos) = (0, 0);
        for b in blocks {
            if let doc::Kind::Item { style: doc::ListStyle::Todo, done: d, .. } = b.kind {
                todos += 1;
                done += usize::from(d);
            }
        }
        Summary { title: title.filter(|t| !t.trim().is_empty()), snippet, done, todos, modified: d.modified(), empty: text.is_empty() }
    }

    /// The note's title: its words', or else the name it has in the vault
    /// (a desktop note's file name); none for one untitled.
    fn named<'a>(&'a self, place: &'a Place) -> Option<&'a str> {
        self.title.as_deref().or((!place.name.is_empty()).then_some(place.name.as_str()))
    }
}

pub struct Notes {
    pub me: Me,
    pub session: Session,
    pub rooms: Rooms,
    /// Rooms changed since last asked: the page draws them again
    /// ([`Notes::take_changed`]).
    changed: BTreeSet<String>,
    /// The vault changed since the notes deleted forever elsewhere were
    /// last looked for: looked for once the page asks what changed, not
    /// at every frame, as reading the vault's every note is the length of
    /// the library.
    vault_moved: bool,
    /// The vault's notes' places, and the notes deleted forever, read once
    /// for each version of it.
    layout: RefCell<Option<(Version, Rc<Placed>)>>,
    /// How many times that was read: what taking notes in costs, which
    /// stays a few reads however many come (tests/viewer.rs).
    vault_reads: Cell<usize>,
    /// Files come, by id: the page shows them.
    pub files: Vec<([u8; 32], Vec<u8>)>,
    /// Files asked for that didn't come (the server hasn't one, or it
    /// didn't open, or the fetch failed): the page says so, and asks
    /// again when the notes change.
    pub missing: Vec<[u8; 32]>,
    /// What went wrong, for the page to say.
    pub errors: Vec<String>,
    /// What else happened, for the page to show.
    pub said: Vec<Said>,
    /// Each note's [`Summary`], by room, and the version it was made at:
    /// a change in one note works out only that one again.
    summaries: RefCell<HashMap<String, (Version, Summary)>>,
    /// Each doc as last kept, and its version then: [`Notes::save`]
    /// exports only the docs that changed since.
    kept: RefCell<HashMap<String, (Version, Vec<u8>)>>,
    /// Notes made here and not yet written, by room: the folder each goes
    /// in. Such a note reaches the vault (and the other devices) with its
    /// first words; left blank, it's dropped.
    fresh: HashMap<String, String>,
    /// Only a matching file id observed when this browser trashed the
    /// note is eligible for immediate deletion. After a reload or a
    /// remote deletion the regular desktop sweep can check it later.
    trashed_files: HashMap<String, BTreeMap<String, String>>,
    /// Files put in here and not yet on the server, by id: every path
    /// each goes at (`attachments/…`; the same file put in twice is
    /// sent once and named at both) and its bytes. Offered once logged
    /// in, sent if the server lacks it, then put in the vault, so no
    /// device asks for a file the server hasn't got.
    uploads: HashMap<BlobId, (Vec<String>, Vec<u8>)>,
    /// Of those, the ones offered, the server's word awaited, and the
    /// ones it wanted, being sent: not offered again meanwhile. One the
    /// server held back (the account full, or read only) is neither.
    offered: HashSet<BlobId>,
    sending: HashSet<BlobId>,
    /// Dropped files shown again, asked for by the id they had: the
    /// paths each is named at again when it comes.
    reviving: HashMap<BlobId, Vec<String>>,
    /// Why the files put in here wait, when it's something trying
    /// again won't mend by itself (the server's file storage out of
    /// reach, or turning them away): for the page to say. They're tried
    /// again all the same; forgotten once one goes, or at a new login.
    held: Option<&'static str>,
}

/// What a put that got no answer at all is said as ([`Notes::transferred`]),
/// by a page that knows the server itself is reachable: the file
/// storage is out of this browser's reach (as one that doesn't let pages
/// of another host put to it is).
pub const UNREACHABLE: &str = "unreachable";

/// The most a Markdown file dropped on the page may be to come in as a
/// note: the desktop's (`store::IMPORT_MOST`), 8 MB.
pub const IMPORT_MOST: u64 = 8 << 20;

/// Why files wait when the server's file storage refuses them.
pub use carnet_sync::session::FILES_TURNED_AWAY as TURNED_AWAY;

/// Why a put that failed (`error`, as [`Notes::transferred`] has it)
/// won't go however often it's tried, in words; none for a failure that
/// passes (offline, a timeout, the storage busy or down a while).
fn lasting(error: &str) -> Option<&'static str> {
    if error == UNREACHABLE {
        return Some(carnet_sync::session::FILES_UNREACHABLE);
    }
    let code: u16 = error.strip_prefix("HTTP ")?.trim().parse().ok()?;
    ((400..500).contains(&code) && code != 408 && code != 429).then_some(TURNED_AWAY)
}

impl Notes {
    /// With `state` as [`Notes::save`] left it (or none, the first time),
    /// brought up to this build's [`STATE`]. A newer build's is refused,
    /// for the page to say so rather than start again over it.
    pub fn open(origin: &str, me: Me, name: &str, state: &[u8], peer: u64) -> Result<Notes, StateError> {
        let body = state_body(state)?;
        let mut rooms = Rooms { peer, docs: BTreeMap::new(), author: me.device.clone() };
        let mut kept = HashMap::new();
        let mut snapshot = Snapshot::default();
        if let Some(body) = &body {
            snapshot = read_snapshot(body, |room, bytes| {
                let doc = NoteDoc::load(bytes, peer).ok()?;
                doc.set_author(Some(&me.device));
                kept.insert(room.to_string(), (doc.version(), bytes.to_vec()));
                rooms.docs.insert(room.to_string(), doc);
                Some(())
            }).ok_or(StateError::Damaged)?;
        }
        let id = Identity {
            origin: origin.to_string(),
            account: me.account.clone(),
            device: me.device.clone(),
            key: me.key.clone(),
            ring: me.ring.clone(),
            name: name.to_string(),
        };
        let mut notes = Notes { session: Session::new(id, snapshot.cursor), me, rooms, changed: BTreeSet::new(), vault_moved: false, layout: RefCell::new(None), vault_reads: Cell::new(0), files: Vec::new(), missing: Vec::new(), errors: Vec::new(), said: Vec::new(), summaries: RefCell::new(HashMap::new()), kept: RefCell::new(kept), fresh: HashMap::new(), trashed_files: HashMap::new(), uploads: HashMap::new(), offered: HashSet::new(), sending: HashSet::new(), reviving: HashMap::new(), held: None };
        notes.restore_pending(snapshot);
        notes.forget_gone();
        Ok(notes)
    }

    fn restore_pending(&mut self, snapshot: Snapshot<'_>) {
        // The first words may be waiting for replay. Only an unplaced
        // draft can still be discarded when its editor closes.
        for (key, folder) in snapshot.fresh {
            if self.place(key).is_none() && self.rooms.docs.get(key).is_some_and(|d| blank_draft(&d.text())) {
                self.fresh.insert(key.to_string(), folder.to_string());
            }
        }
        for key in snapshot.removed {
            self.session.remove_room(key);
        }
        // A connected tab sends drops immediately, before another login
        // could check for bytes reused under a new path in the merged vault.
        let mut dropped = snapshot.dropped;
        if !dropped.is_empty() {
            let live: HashSet<_> = self.file_ids().into_iter().collect();
            dropped.retain(|id| !live.contains(&hex(id)));
            self.session.drop_blobs(&dropped);
        }
    }

    /// Merge another tab's durable edits without adopting its socket
    /// cursor or its peer id. Stage only changed rooms, and reject the
    /// entire snapshot if even the last room doesn't read.
    pub fn merge_saved(&mut self, state: &[u8], rng: &mut impl Random) -> bool {
        let Ok(Some(body)) = state_body(state) else { return false };
        let mut incoming = BTreeMap::new();
        let Some(snapshot) = read_snapshot(&body, |room, bytes| {
            if self.kept.borrow().get(room).is_some_and(|(_, old)| old == bytes) { return Some(()); }
            let doc = NoteDoc::load(bytes, self.rooms.peer).ok()?;
            if let Some(local) = self.rooms.docs.get(room) {
                if local.version() == doc.version() { return Some(()); }
                doc.import(&local.updates()).ok()?;
                if local.version() == doc.version() { return Some(()); }
            }
            doc.set_author(Some(&self.me.device));
            incoming.insert(room.to_string(), doc);
            Some(())
        }) else { return false };
        let mut changed: Vec<_> = incoming.keys().cloned().collect();
        changed.sort_by_key(|room| room != vault::ROOM);
        self.rooms.docs.append(&mut incoming);
        self.restore_pending(snapshot);
        self.forget_gone();
        for room in changed {
            if !self.rooms.docs.contains_key(&room) { continue; }
            if self.place(&room).is_some() { self.fresh.remove(&room); }
            if !self.fresh.contains_key(&room) {
                self.session.saved(&room, &mut self.rooms, rng);
                self.changed.insert(room);
            }
        }
        true
    }

    /// A crash can leave a draft beside its saved edit. Another tab may
    /// since have changed the current text, so consult the exact version.
    pub fn has_edit(&self, key: &str, version: &str, text: &str) -> bool {
        let Some(doc) = self.rooms.docs.get(key) else { return false };
        let Some(v) = unhex(version).and_then(|b| Version::from_bytes(&b)) else { return false };
        doc.text_at(&v).is_ok_and(|at| at == text)
    }

    /// Up to `most` docs changed since last kept made ready for
    /// [`Notes::save`] now: a few at a time, the page drawn between, so
    /// the save after ten thousand notes came doesn't do them all at once.
    /// How many are still to do.
    pub fn keep_some(&self, most: usize) -> usize {
        let mut kept = self.kept.borrow_mut();
        let (mut done, mut left) = (0, 0);
        for (room, doc) in &self.rooms.docs {
            let v = doc.version();
            if kept.get(room).is_some_and(|(at, _)| *at == v) {
                continue;
            }
            if done < most {
                kept.insert(room.clone(), (v, doc.to_bytes()));
                done += 1;
            } else {
                left += 1;
            }
        }
        left
    }

    /// Everything kept: the cursor and every doc, after the header.
    pub fn save(&self) -> Vec<u8> {
        let mut out = header(STATE).to_vec();
        put(&mut out, &self.session.cursor().to_be_bytes());
        let mut kept = self.kept.borrow_mut();
        let mut fresh = Vec::new();
        for (room, doc) in &self.rooms.docs {
            let v = doc.version();
            if kept.get(room).is_none_or(|(at, _)| *at != v) {
                kept.insert(room.clone(), (v, doc.to_bytes()));
            }
            put(&mut out, room.as_bytes());
            put(&mut out, &kept[room].1);
            if let Some(folder) = self.fresh.get(room) {
                put(&mut fresh, room.as_bytes());
                put(&mut fresh, folder.as_bytes());
            }
        }
        if !fresh.is_empty() {
            put(&mut out, FRESH.as_bytes());
            put(&mut out, &fresh);
        }
        let (rooms, ids) = self.session.pending_removals();
        if !rooms.is_empty() || !ids.is_empty() {
            let text: String = rooms.iter().map(|r| format!("room {r}\n")).chain(ids.iter().map(|id| format!("picture {}\n", hex(id)))).collect();
            put(&mut out, FORGOTTEN.as_bytes());
            put(&mut out, text.as_bytes());
        }
        out
    }

    pub fn receive(&mut self, frame: &[u8], rng: &mut impl Random) {
        self.session.receive(frame, &mut self.rooms, rng);
        self.take_events(rng);
    }

    /// Files to put or fetch over HTTP, by the links the server gave.
    pub fn take_transfers(&mut self) -> Vec<Transfer> {
        self.session.take_transfers()
    }

    /// How a transfer went: a fetch's sealed bytes, or why not (`HTTP`
    /// and the status, [`UNREACHABLE`], or anything else, as the page has
    /// it). A put that won't go however often it's tried says why.
    pub fn transferred(&mut self, id: BlobId, put: bool, result: Result<Vec<u8>, String>, rng: &mut impl Random) {
        if put {
            // The HTTP request outlives the socket that gave its link.
            // Only its own answer (or failure) ends it.
            self.sending.remove(&id);
            if let Err(e) = &result {
                self.held = lasting(e).or(self.held);
            }
        }
        self.session.transferred(id, put, result);
        self.take_events(rng);
    }

    fn take_events(&mut self, rng: &mut impl Random) {
        for e in self.session.take_events() {
            match e {
                Event::Changed(room) => {
                    if room == vault::ROOM {
                        self.vault_moved = true;
                    }
                    self.changed.insert(room);
                }
                Event::BlobGot(id, bytes) => {
                    // Brought back: named again, for every device.
                    let paths = self.reviving.remove(&id).unwrap_or_default();
                    let vault = self.rooms.doc(vault::ROOM);
                    let mut changed = false;
                    for p in paths {
                        changed |= vault.set_file(&p, &hex(&id));
                    }
                    if changed {
                        self.session.saved(vault::ROOM, &mut self.rooms, rng);
                    }
                    self.files.push((id, bytes));
                }
                Event::Rekeyed(_) => {
                    self.me.ring = self.session.ring().clone();
                    self.said.push(Said::Rekeyed);
                }
                Event::MoreToCome => self.said.push(Said::MoreToCome),
                // Taken out of the account elsewhere (as the desktop
                // reads it): its keys are no use now.
                Event::Removed { account } => self.said.push(Said::Removed { account }),
                Event::Outdated(fit) => match fit.refusal() {
                    Some(message) => self.said.push(Said::Outdated { message, syncing: false }),
                    None => self.said.push(Said::Outdated { message: carnet_sync::compat::UPDATE_SOON, syncing: true }),
                },
                // Each waiting with its code, as the vault keeps it. The
                // codes of the rest forgotten only as the list says (used,
                // taken back), never on an empty one, and once run out.
                Event::Invites { owner, invites, accounts } => {
                    let vault = self.rooms.doc(vault::ROOM);
                    let hashes: Vec<[u8; 32]> = invites.iter().map(|i| i.hash).collect();
                    if vault.forget_invites_but(&hashes, now_secs()) {
                        self.session.saved(vault::ROOM, &mut self.rooms, rng);
                        self.changed.insert(vault::ROOM.to_string());
                    }
                    let vault = self.rooms.doc(vault::ROOM);
                    let waiting = invites
                        .into_iter()
                        .map(|i| {
                            let code = vault.invite_code(&i.hash).map(|c| c.text());
                            (i, code)
                        })
                        .collect();
                    self.said.push(Said::Invites { owner, waiting, accounts });
                }
                Event::Denied(why) => self.errors.push(format!("The server turned this browser away: {why}")),
                // Files held back: no word comes for each, so none is
                // awaited; offered again once there's room. Read only,
                // the page says so already.
                Event::Refused(why) if why == carnet_sync::session::READ_ONLY => self.offered.clear(),
                Event::Refused(why) => {
                    if why == carnet_sync::session::FULL {
                        self.offered.clear();
                    }
                    self.errors.push(carnet_sync::session::refusal_words(&why));
                }
                // Why the files wait: said with them, not as an error.
                Event::Failed(why) if why == carnet_sync::session::FILES_UNREACHABLE => {
                    self.held = Some(carnet_sync::session::FILES_UNREACHABLE);
                }
                // This browser's own words: as they are.
                Event::Failed(why) => self.errors.push(why),
                Event::Usage(u) => {
                    // Room again (a plan raised): files held back go.
                    if u.has_room() {
                        self.offer_again();
                    }
                    self.said.push(Said::Usage(u));
                }
                Event::Password { allowed, id, only } => self.said.push(Said::Password { allowed, id, only }),
                Event::PasswordSet => self.said.push(Said::PasswordSet),
                Event::Passkeys(list) => self.said.push(Said::Passkeys(list)),
                Event::PasskeySet => self.said.push(Said::PasskeySet),
                Event::ReadOnly => self.said.push(Said::ReadOnly),
                Event::Writable => {
                    self.offer_again();
                    self.said.push(Said::Writable);
                }
                Event::Devices(mut list) => {
                    list.sort_by(|a, b| b.you.cmp(&a.you).then_with(|| a.name.cmp(&b.name)));
                    self.said.push(Said::Devices(list));
                }
                Event::PairCode(code) => self.said.push(Said::PairCode(code)),
                Event::Paired(device) => self.said.push(Said::Paired(device)),
                Event::PairFailed(why) => self.said.push(Said::PairFailed(why)),
                Event::RecoverySet => self.said.push(Said::RecoverySet),
                Event::LoggedIn => {
                    self.held = None;
                    self.offered.clear();
                    self.offer_again();
                }
                Event::BlobWanted(id) => {
                    self.offered.remove(&id);
                    // A retry can leave two links on their way here.
                    if let Some((_, bytes)) = self.uploads.get(&id)
                        && !self.sending.contains(&id)
                        && self.session.put_blob(bytes, rng)
                    {
                        self.sending.insert(id);
                    }
                }
                Event::BlobStored(id) => {
                    self.offered.remove(&id);
                    if let Some((paths, _)) = self.uploads.remove(&id) {
                        self.held = None;
                        let vault = self.rooms.doc(vault::ROOM);
                        let (mut changed, mut unused) = (false, Vec::<BlobId>::new());
                        for path in &paths {
                            let (c, u) = vault.put_file(path, &hex(&id));
                            changed |= c;
                            unused.extend(u.and_then(|u| unhex(&u)).and_then(|b| BlobId::try_from(b).ok()));
                        }
                        if changed {
                            self.session.saved(vault::ROOM, &mut self.rooms, rng);
                            // The page told: a note it shows with this
                            // picture "not on the server yet" asks again.
                            self.changed.insert(vault::ROOM.to_string());
                        }
                        self.session.drop_blobs(&unused);
                        self.said.push(Said::Uploaded(hex(&id)));
                    }
                }
                // One being put is offered again at the next login, or
                // once there's room; one asked for, the page is told of.
                Event::BlobFailed(id) if self.uploads.contains_key(&id) => {
                    self.offered.remove(&id);
                }
                Event::BlobFailed(id) => {
                    self.reviving.remove(&id);
                    self.missing.push(id);
                }
                _ => {}
            }
        }
    }

    /// The rooms changed since last asked, for the page to draw again;
    /// the notes another device deleted forever since, gone here first
    /// (among them). However many frames came between, the vault is read
    /// for them once.
    pub fn take_changed(&mut self) -> Vec<String> {
        self.gone_now();
        std::mem::take(&mut self.changed).into_iter().collect()
    }

    /// The notes another device deleted forever, if the vault moved since
    /// they were last looked for, gone here now: before a note is written
    /// here, so nothing is sent to one gone.
    fn gone_now(&mut self) {
        if std::mem::take(&mut self.vault_moved) {
            self.forget_gone();
        }
    }

    /// How many times the vault's every note's place was read.
    pub fn vault_reads(&self) -> usize {
        self.vault_reads.get()
    }

    /// Whether anything changed since last asked.
    pub fn has_changed(&self) -> bool {
        !self.changed.is_empty()
    }

    /// The vault's notes' places, and those deleted forever: read again
    /// only when the vault has moved since.
    fn placed(&self) -> Rc<Placed> {
        let Some(vault) = self.rooms.docs.get(vault::ROOM) else { return Rc::default() };
        let v = vault.version();
        let mut cache = self.layout.borrow_mut();
        if let Some((at, placed)) = cache.as_ref()
            && *at == v
        {
            return placed.clone();
        }
        self.vault_reads.set(self.vault_reads.get() + 1);
        let (layout, gone) = vault.layout_and_gone();
        let placed = Rc::new(Placed { notes: layout.notes, gone });
        *cache = Some((v, placed.clone()));
        placed
    }

    fn place(&self, key: &str) -> Option<Place> {
        self.rooms.docs.get(vault::ROOM)?.place(Key::parse(key)?)
    }

    /// A Markdown link resolved by the vault's file names, never by a
    /// displayed title (a file imported from another app may differ).
    pub fn linked_note(&self, folder: &str, href: &str) -> Option<String> {
        let (path, _) = doc::note_link(folder, href)?;
        let stem = path.rsplit_once('.')?.0;
        self.note_paths().into_iter().find_map(|(key, path)| (path.rsplit_once('.').is_some_and(|(p, _)| p == stem) && self.rooms.docs.contains_key(&key)).then_some(key))
    }

    fn note_paths(&self) -> carnet_core::navigation::Paths {
        let placed = self.placed();
        carnet_core::navigation::file_paths(placed.notes.iter().filter(|(k, p)| !p.trashed && !placed.gone.contains(k)).map(|(key, p)| (key.to_string(), p.folder.clone(), p.name.clone())).collect())
    }

    fn repair_note_links(&mut self, before: &carnet_core::navigation::Paths, rng: &mut impl Random) {
        use carnet_core::navigation as nav;
        let after = self.note_paths();
        let moved = nav::moves(before, &after);
        if moved.is_empty() { return; }
        for (room, to) in after {
            let Some(d) = self.rooms.docs.get(&room) else { continue };
            let from = before.get(&room).unwrap_or(&to);
            if let Some(text) = nav::rewrite(&d.text(), from, &to, &moved) {
                d.record(&text, Origin::Save);
                self.changed.insert(room.clone());
                self.session.saved(&room, &mut self.rooms, rng);
            }
        }
    }

    pub fn link_notes(&self, query: &str) -> Vec<carnet_core::navigation::Note> {
        let paths = self.note_paths();
        let notes = self.notes().into_iter().filter_map(|n| Some(carnet_core::navigation::Note { path: paths.get(&n.key)?.clone(), id: n.key, title: n.title })).collect::<Vec<_>>();
        carnet_core::navigation::search(&notes, query)
    }

    pub fn link_sections(&self, key: &str) -> Vec<carnet_core::navigation::Section> {
        self.rooms.docs.get(key).map(|d| carnet_core::navigation::sections(&doc::from_markdown(&d.text()).1)).unwrap_or_default()
    }

    /// Each note's [`Summary`], by room: made again only for a note whose
    /// version moved since.
    fn summaries(&self) -> std::cell::RefMut<'_, HashMap<String, (Version, Summary)>> {
        let mut summaries = self.summaries.borrow_mut();
        for (room, d) in &self.rooms.docs {
            if Key::parse(room).is_none() {
                continue;
            }
            let v = d.version();
            if summaries.get(room).is_none_or(|(at, _)| *at != v) {
                summaries.insert(room.clone(), (v, Summary::of(d)));
            }
        }
        summaries
    }

    /// Every note this browser has: title, folder, pinned and so on, as the
    /// library lists them; those in the trash too, marked.
    pub fn notes(&self) -> Vec<Listed> {
        let placed = self.placed();
        let summaries = self.summaries();
        let mut out = Vec::with_capacity(self.rooms.docs.len());
        for room in self.rooms.docs.keys() {
            let Some(key) = Key::parse(room) else { continue };
            let s = &summaries[room].1;
            // Deleted forever elsewhere, not yet forgotten here.
            if s.empty || placed.gone.contains(&key) {
                continue;
            }
            let place = placed.notes.get(&key).cloned().unwrap_or_default();
            let title = s.named(&place).unwrap_or("Untitled").to_string();
            out.push(Listed {
                key: room.clone(),
                title,
                folder: place.folder,
                pinned: place.pinned,
                trashed: place.trashed,
                snippet: s.snippet.clone(),
                done: s.done,
                todos: s.todos,
                modified: s.modified,
            });
        }
        out
    }

    /// One note as [`Notes::notes`] lists it, read alone: the open note's
    /// card after an edit, without listing ten thousand.
    pub fn listed(&self, key: &str) -> Option<Listed> {
        let k = Key::parse(key)?;
        let d = self.rooms.docs.get(key)?;
        let s = Summary::of(d);
        let place = self.place(key).unwrap_or_default();
        if s.empty || self.placed().gone.contains(&k) {
            return None;
        }
        let title = s.named(&place).unwrap_or("Untitled").to_string();
        self.summaries.borrow_mut().insert(key.to_string(), (d.version(), s.clone()));
        Some(Listed { key: key.to_string(), title, folder: place.folder, pinned: place.pinned, trashed: place.trashed, snippet: s.snippet, done: s.done, todos: s.todos, modified: s.modified })
    }

    /// The rooms the server may not have as they are here: those waiting
    /// to be sent, and those of `before` (waiting when this browser last
    /// looked, perhaps before a reload, when this session knew nothing
    /// yet) the server hasn't said it keeps since.
    pub fn unsent(&self, before: &[String]) -> Vec<String> {
        let mut rooms: Vec<String> = self.session.waiting_rooms().map(str::to_string).collect();
        for room in before {
            let kept = self.rooms.docs.get(room).is_none_or(|d| self.session.is_kept(room, d));
            if !kept {
                rooms.push(room.clone());
            }
        }
        rooms.sort_unstable();
        rooms.dedup();
        rooms
    }

    /// The notes of `rooms` as Markdown files, by where the desktop keeps
    /// them (`folder/Title.md`), each name once; every note, where the
    /// library is among them (a note moved or renamed, not yet sent).
    pub fn note_files(&self, rooms: &[String]) -> Vec<(String, String)> {
        let all = rooms.iter().any(|r| r == vault::ROOM);
        let mut taken = HashSet::new();
        let mut out = Vec::new();
        for n in self.notes() {
            if !all && !rooms.contains(&n.key) {
                continue;
            }
            let Some(d) = self.rooms.docs.get(&n.key) else { continue };
            let folder = if n.trashed { "Deleted".to_string() } else { n.folder.clone() };
            let stem = name::slug(&n.title);
            let path = (1..)
                .map(|i| {
                    let file = if i == 1 { format!("{stem}.md") } else { format!("{stem} {i}.md") };
                    if folder.is_empty() { file } else { format!("{folder}/{file}") }
                })
                .find(|p| !taken.contains(&p.to_lowercase()))
                .expect("a free name");
            taken.insert(path.to_lowercase());
            out.push((path, d.text()));
        }
        out
    }

    /// Paths with verified bytes in memory, including every name for a shared file.
    pub fn upload_paths(&self) -> Vec<String> {
        self.uploads.values().flat_map(|(paths, _)| paths.iter().cloned()).collect()
    }

    /// Include files from closed tabs. Prefer the open vault's verified
    /// bytes if the shared list still names an older copy.
    pub fn unsent_zip(&self, rooms: &[String], other: impl Iterator<Item = (String, Vec<u8>)>) -> Vec<u8> {
        let mut files: BTreeMap<_, _> = other.collect();
        for (paths, bytes) in self.uploads.values() {
            files.extend(paths.iter().map(|p| (p.clone(), bytes.clone())));
        }
        let mut entries: Vec<_> = self.note_files(rooms).into_iter().map(|(p, t)| (p, t.into_bytes())).collect();
        entries.extend(files);
        crate::zip::zip(&entries)
    }

    /// The folders, as the vault has them, in the desktop's order.
    pub fn folders(&self) -> Vec<String> {
        let mut folders: Vec<String> = self.rooms.docs.get(vault::ROOM).map(|v| v.folders().into_iter().collect()).unwrap_or_default();
        // As the desktop lists them: by name, case aside.
        folders.sort_by_key(|f| f.to_lowercase());
        folders
    }

    /// A note as the page shows it. A picture the page fetches itself has
    /// no `src` but `data-picture="<path from the notes folder>"`: the
    /// browser asks for nothing before the page has it (pictures.ts).
    pub fn html(&self, key: &str) -> String {
        let Some(d) = self.rooms.docs.get(key) else { return String::new() };
        self.draw(key, &d.text())
    }

    /// `md`, a version of the note at `key`, as the page shows it.
    fn draw(&self, key: &str, md: &str) -> String {
        let folder = self.place(key).map(|p| p.folder).unwrap_or_default();
        let files = self.vault_files();
        carnet_core::export::viewer(md, |src, wiki| match find(&folder, src, wiki, &files) {
            Some(path) => Picture::Fetch(path),
            // In the note itself: as it is.
            None if src.starts_with("data:") => Picture::Url(src.to_string()),
            // On the web: not loaded, as the desktop doesn't (a picture
            // there can tell its server who reads the note); the page says
            // so in its place (pictures.ts). A file outside the notes
            // folder: only on the device that has it, which the page says
            // too, as it does of one the vault doesn't name.
            None => Picture::Fetch(src.to_string()),
        })
    }

    /// The files the vault names, pictures and documents: what an
    /// Obsidian embed's picture (`![[photo.png]]`) is looked for among.
    fn vault_files(&self) -> doc::Files {
        doc::Files::new(self.rooms.docs.get(vault::ROOM).map(|v| v.files().into_keys().collect::<Vec<_>>()).unwrap_or_default())
    }

    /// Where a picture is, as a path from the notes folder, for a note in
    /// `folder` ([`find`]).
    pub fn picture_path(&self, folder: &str, src: &str, wiki: bool) -> Option<String> {
        find(folder, src, wiki, &self.vault_files())
    }

    /// The note's `n`th checkbox ticked or unticked: a one-character edit,
    /// sent at once.
    pub fn toggle_task(&mut self, key: &str, n: usize, rng: &mut impl Random) -> bool {
        self.gone_now();
        let Some(d) = self.rooms.docs.get(key) else { return false };
        let Some(text) = doc::toggle_task(&d.text(), n) else { return false };
        d.record(&text, carnet_sync::Origin::Save);
        self.session.saved(key, &mut self.rooms, rng);
        true
    }

    /// Notes whose title or words have `query` in them, without case, as
    /// the desktop's search has it: the title the library shows (a note
    /// from the desktop is titled by its file's name, which isn't in its
    /// words) and the words.
    pub fn search(&self, query: &str) -> Vec<String> {
        let q = query.to_lowercase();
        let placed = self.placed();
        let summaries = self.summaries();
        self.rooms
            .docs
            .iter()
            .filter(|(r, d)| {
                let Some(key) = Key::parse(r) else { return false };
                if placed.gone.contains(&key) {
                    return false;
                }
                let place = placed.notes.get(&key).cloned().unwrap_or_default();
                summaries[*r].1.named(&place).is_some_and(|t| t.to_lowercase().contains(&q)) || d.text().to_lowercase().contains(&q)
            })
            .map(|(r, _)| r.clone())
            .collect()
    }

    /// A note's Markdown, for the editor, and its version (in hex): what
    /// the next [`Notes::edit`] is made from.
    pub fn source(&self, key: &str) -> Option<(String, String)> {
        let d = self.rooms.docs.get(key)?;
        Some((d.text(), hex(&d.version().to_bytes())))
    }

    /// `text`, as typed from the note at `base` (a version from
    /// [`Notes::source`] or the last edit): what came from elsewhere since
    /// stays beside it, and the merged text comes back with its version,
    /// for the editor. Sent at once. A new title renames the note on every
    /// device; a new note goes into the vault with its first words.
    pub fn edit(&mut self, key: &str, base: &str, text: &str, rng: &mut impl Random) -> Option<(String, String)> {
        self.gone_now();
        let k = Key::parse(key)?;
        let d = self.rooms.docs.get(key)?;
        let base = unhex(base).and_then(|b| Version::from_bytes(&b))?;
        let before = d.text();
        let merged = if d.version() == base {
            d.record(text, Origin::Save);
            d.text()
        } else {
            d.apply_from(&base, text, Origin::Save).ok()?
        };
        let changed = merged != before;
        let title_changed = name::for_text(&before) != name::for_text(&merged);
        let paths_before = title_changed.then(|| self.note_paths());
        let wanted = name::for_text(&merged);
        let wanted = if title_changed {
            let folder = self.place(key).map(|p| p.folder).or_else(|| self.fresh.get(key).cloned()).unwrap_or_default();
            self.note_name_free_except(&folder, &wanted, Some(k))
        } else { wanted };
        // Where it goes: placed with its first words, renamed with its title.
        let vault = self.rooms.doc(vault::ROOM);
        let placed = match vault.place(k) {
            Some(mut p) if title_changed => {
                p.name = wanted;
                vault.set_place(k, &p)
            }
            Some(_) => false,
            // Words, not a bare `# ` a new note starts with.
            None if !blank_draft(&merged) => match self.fresh.remove(key) {
                Some(folder) => vault.set_place(k, &Place { folder, name: wanted, pinned: false, trashed: false }),
                None => false,
            },
            None => false,
        };
        // The vault first: the other devices learn where it goes before
        // its words come.
        if placed {
            self.session.saved(vault::ROOM, &mut self.rooms, rng);
        }
        if changed {
            self.session.saved(key, &mut self.rooms, rng);
        }
        if let Some(before) = paths_before { self.repair_note_links(&before, rng); }
        let d = self.rooms.docs.get(key)?;
        Some((d.text(), hex(&d.version().to_bytes())))
    }

    /// A new note, blank, in `folder`: its key. Nothing is sent until it
    /// has words ([`Notes::edit`]); [`Notes::discard`] drops it before.
    pub fn create(&mut self, folder: &str) -> String {
        let key = Key::random().to_string();
        let d = self.rooms.made();
        self.rooms.docs.insert(key.clone(), d);
        self.fresh.insert(key.clone(), folder.to_string());
        key
    }

    /// Where a new note will go with its first words, before it has a
    /// place in the vault.
    pub fn draft_folder(&self, key: &str) -> Option<String> {
        self.fresh.get(key).cloned()
    }

    /// A note made here and never written, dropped. False for any other.
    pub fn discard(&mut self, key: &str) -> bool {
        if self.fresh.remove(key).is_none() {
            return false;
        }
        self.rooms.docs.remove(key);
        true
    }

    /// Notes another device deleted forever, gone here too.
    fn forget_gone(&mut self) {
        let gone = self.placed().gone.clone();
        for key in gone {
            let room = key.to_string();
            if self.rooms.docs.remove(&room).is_some() {
                self.summaries.borrow_mut().remove(&room);
                self.kept.borrow_mut().remove(&room);
                self.fresh.remove(&room);
                self.trashed_files.remove(&room);
                self.session.remove_room(&room);
                self.changed.insert(room);
            }
        }
    }

    /// The files the notes show or link to, as paths from the notes
    /// folder, those in Deleted too.
    fn files_in_use(&self) -> std::collections::BTreeSet<String> {
        let mut used = std::collections::BTreeSet::new();
        let files = self.vault_files();
        for (room, d) in &self.rooms.docs {
            if Key::parse(room).is_none() {
                continue;
            }
            let folder = self.place(room).map(|p| p.folder).unwrap_or_default();
            used.extend(doc::file_paths(&folder, &d.text(), &files));
        }
        used
    }

    /// Check actual versions before dropping the last reference. A
    /// serialized CRDT need not contain a filename literally (compression,
    /// separate edits and percent escapes). If a note hasn't arrived yet
    /// or a version is unreadable, we cannot prove a file is unused.
    fn shown_in_history(&self, paths: &BTreeSet<String>) -> BTreeSet<String> {
        let mut shown = BTreeSet::new();
        if paths.is_empty() { return shown; }
        let placed = self.placed();
        if placed.notes.keys().any(|key| !self.rooms.docs.contains_key(&key.to_string())) {
            return paths.clone();
        }
        let files = self.vault_files();
        for (room, d) in &self.rooms.docs {
            if Key::parse(room).is_none() { continue; }
            let folder = self.place(room).map(|p| p.folder).unwrap_or_default();
            for r in d.history() {
                let Ok(text) = d.text_at(&r.version) else { return paths.clone() };
                if !text.contains("](") && !text.contains("[[") { continue; }
                let mut linked = doc::file_paths(&folder, &text, &files);
                // Earlier versions can predate a folder move. Keep a
                // possible root attachment even if the relative link
                // would resolve elsewhere from the current folder.
                if !folder.is_empty() || text.contains("../") {
                    linked.extend(doc::file_paths("", &text.replace("../", ""), &files));
                }
                for path in linked {
                    if let Some(original) = files.get(&path).filter(|p| paths.contains(*p)) {
                        shown.insert(original.to_string());
                    }
                }
                if shown.len() == paths.len() { return shown; }
            }
        }
        shown
    }

    fn linked_files(&self, key: &str, folder: &str) -> BTreeMap<String, String> {
        let Some(d) = self.rooms.docs.get(key) else { return BTreeMap::new() };
        let Some(vault) = self.rooms.docs.get(vault::ROOM) else { return BTreeMap::new() };
        let mut ids = vault.files();
        let files = doc::Files::new(ids.keys().cloned().collect::<Vec<_>>());
        let paths = doc::file_paths(folder, &d.text(), &files);
        ids.retain(|p, _| paths.contains(p));
        ids
    }

    /// Delete a trashed note and its history on every device. A path in
    /// an old revision alone cannot identify the file at that path now.
    pub fn delete_forever(&mut self, key: &str, rng: &mut impl Random) -> bool {
        let Some(k) = Key::parse(key) else { return false };
        let Some(place) = self.place(key).filter(|p| p.trashed) else { return false };
        let mut shown = BTreeSet::new();
        if let Some(before) = self.trashed_files.remove(key).filter(|m| !m.is_empty()) {
            for (path, id) in self.linked_files(key, &place.folder) {
                if before.get(&path) == Some(&id) { shown.insert(path); }
            }
        }
        self.rooms.doc(vault::ROOM).set_gone(k);
        self.rooms.docs.remove(key);
        self.summaries.borrow_mut().remove(key);
        self.kept.borrow_mut().remove(key);
        self.session.remove_room(key);
        let mut used = self.files_in_use();
        let rest: std::collections::BTreeSet<String> = shown.difference(&used).cloned().collect();
        used.extend(self.shown_in_history(&rest));
        let vault = self.rooms.doc(vault::ROOM);
        let held = vault.files();
        let mut unused = Vec::new();
        for p in shown.difference(&used).filter(|p| held.contains_key(*p)) {
            if let (_, Some(id)) = vault.drop_file(p)
                && let Some(id) = unhex(&id).and_then(|b| <[u8; 32]>::try_from(b).ok())
            {
                unused.push(id);
            }
        }
        self.session.drop_blobs(&unused);
        self.session.saved(vault::ROOM, &mut self.rooms, rng);
        self.changed.insert(key.to_string());
        true
    }

    /// The note moved to Deleted, or put back: on every device. Put back
    /// into a folder gone meanwhile (moved to Deleted with it), the folder
    /// comes back too, as on the desktop.
    pub fn set_trashed(&mut self, key: &str, trashed: bool, rng: &mut impl Random) -> bool {
        let Some(k) = Key::parse(key) else { return false };
        let vault = self.rooms.doc(vault::ROOM);
        let Some(mut p) = vault.place(k) else { return false };
        p.trashed = trashed;
        if !vault.set_place(k, &p) {
            return false;
        }
        if !trashed && !p.folder.is_empty() && !vault.folders().contains(&p.folder) {
            let (parent, name) = (vault::parent_of(&p.folder), vault::leaf_of(&p.folder));
            let _ = vault.make_folder(parent, name);
        }
        if trashed {
            let files = self.linked_files(key, &p.folder);
            self.trashed_files.insert(key.to_string(), files);
        } else {
            self.trashed_files.remove(key);
        }
        self.session.saved(vault::ROOM, &mut self.rooms, rng);
        true
    }

    /// The vault, changed by `change` as one, and sent if it did change.
    fn in_vault<T>(&mut self, rng: &mut impl Random, change: impl FnOnce(&NoteDoc) -> T) -> T {
        let vault = self.rooms.doc(vault::ROOM);
        let before = vault.version();
        let out = change(vault);
        if vault.version() != before {
            self.session.saved(vault::ROOM, &mut self.rooms, rng);
        }
        out
    }

    /// A new folder named `name` inside `parent` ("" for the top), on
    /// every device: its path, or why not, in words.
    pub fn make_folder(&mut self, parent: &str, name: &str, rng: &mut impl Random) -> Result<String, String> {
        self.in_vault(rng, |v| v.make_folder(parent, name)).map_err(|e| e.to_string())
    }

    /// `folder` renamed `name`, its folders and notes with it: its new
    /// path, or why not.
    pub fn rename_folder(&mut self, folder: &str, name: &str, rng: &mut impl Random) -> Result<String, String> {
        let before = self.note_paths();
        let r = self.in_vault(rng, |v| v.rename_folder(folder, name)).map_err(|e| e.to_string())?;
        self.relink(&r.notes, rng);
        self.repair_note_links(&before, rng);
        Ok(r.to)
    }

    /// `folder` into `parent` ("" for the top), its folders and notes with
    /// it; never into itself or a folder inside it: its new path, or why
    /// not.
    pub fn move_folder(&mut self, folder: &str, parent: &str, rng: &mut impl Random) -> Result<String, String> {
        let before = self.note_paths();
        let r = self.in_vault(rng, |v| v.move_folder(folder, parent)).map_err(|e| e.to_string())?;
        self.relink(&r.notes, rng);
        self.repair_note_links(&before, rng);
        Ok(r.to)
    }

    /// Where `folder` may go: the top ("") unless it's there, then every
    /// folder but itself, those inside it, and the one it's in
    /// ([`vault::may_go`]).
    pub fn folder_targets(&self, folder: &str) -> Vec<String> {
        std::iter::once(String::new()).chain(self.folders()).filter(|to| vault::may_go(folder, to)).collect()
    }

    /// Whether `folder` has nothing in it: deleted outright, where any
    /// other goes to Deleted whole.
    pub fn folder_is_bare(&self, folder: &str) -> bool {
        self.rooms.docs.get(vault::ROOM).is_none_or(|v| v.folder_is_bare(folder))
    }

    /// `folder` gone, and the folders inside it; their notes to Deleted,
    /// as the desktop's trash takes a folder whole. What went, for
    /// [`Notes::put_back_folder`]: the folders, and the notes' keys.
    pub fn delete_folder(&mut self, folder: &str, rng: &mut impl Random) -> (Vec<String>, Vec<String>) {
        let gone = self.in_vault(rng, |v| v.trash_folder(folder));
        (gone.folders, gone.notes.iter().map(Key::to_string).collect())
    }

    /// A folder deleted put back: its folders, and its notes out of
    /// Deleted.
    pub fn put_back_folder(&mut self, folders: &[String], notes: &[String], rng: &mut impl Random) -> bool {
        let gone = vault::TrashedFolder { folders: folders.to_vec(), notes: notes.iter().filter_map(|k| Key::parse(k)).collect() };
        self.in_vault(rng, |v| v.put_back_folder(&gone))
    }

    /// The note into `folder` ("" for the top), its pictures' paths
    /// rewritten from there ([`crate::relink`]). False if it's in Deleted,
    /// there already, or the folder is gone.
    pub fn move_note(&mut self, key: &str, folder: &str, rng: &mut impl Random) -> bool {
        let before = self.note_paths();
        let Some(k) = Key::parse(key) else { return false };
        let Some(from) = self.in_vault(rng, |v| v.move_note(k, folder)) else { return false };
        self.relink(&[(k, from)], rng);
        self.repair_note_links(&before, rng);
        true
    }

    /// The note pinned to the top of its list, or not, on every device.
    pub fn set_pinned(&mut self, key: &str, pinned: bool, rng: &mut impl Random) -> bool {
        let Some(k) = Key::parse(key) else { return false };
        self.in_vault(rng, |v| v.set_pinned(k, pinned))
    }

    /// Notes moved from the folders given, now in the vault's: each one's
    /// pictures' paths written from where it is, sent after its place, so
    /// the other devices learn where it goes before its words come.
    fn relink(&mut self, moved: &[(Key, String)], rng: &mut impl Random) {
        let files = self.vault_files();
        for (key, from) in moved {
            let room = key.to_string();
            let (Some(to), Some(d)) = (self.place(&room).map(|p| p.folder), self.rooms.docs.get(&room)) else { continue };
            if let Some(text) = crate::relink::relinked(&d.text(), from, &to, &files) {
                d.record(&text, Origin::Save);
                self.session.saved(&room, &mut self.rooms, rng);
            }
        }
    }

    /// A name for a new picture in the attachments folder (`stem.ext`,
    /// numbered past one the vault or an upload has already).
    pub fn picture_free(&self, stem: &str, ext: &str) -> String {
        self.attachment_free(stem, ext)
    }

    /// `attachments/stem.ext`, or `stem-2.ext` and on, past a name the
    /// vault or an upload has already, case aside (the desktop's file
    /// systems mostly see names so); with no `ext`, `stem`, `stem-2`.
    fn attachment_free(&self, stem: &str, ext: &str) -> String {
        let files = self.vault_files();
        let taken = |p: &str| files.get(p).is_some() || self.uploads.values().any(|(q, _)| q.iter().any(|q| q.to_lowercase() == p.to_lowercase()));
        let dot = if ext.is_empty() { "" } else { "." };
        let mut n = 1;
        loop {
            let name = if n == 1 { format!("attachments/{stem}{dot}{ext}") } else { format!("attachments/{stem}-{n}{dot}{ext}") };
            if !taken(&name) {
                return name;
            }
            n += 1;
        }
    }

    /// Where a file put in here, named `name` where it came from, goes in
    /// the attachments folder, as the desktop copies one in
    /// (`copy_in_file`): under its own name made plain, its spaces dashes,
    /// its kind lowercase or none, or the first such name free.
    pub fn file_free(&self, name: &str) -> String {
        let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() && !e.is_empty() && !e.contains(' ') => (s, e.to_lowercase()),
            _ => (name, String::new()),
        };
        self.attachment_free(&name::slug(stem).replace(' ', "-"), &ext)
    }

    /// The file a link in a note in `folder` leads to (its `href`, as the
    /// page shows it), as a path from the notes folder: one the vault
    /// names, or one put in here on its way to it. None for a web address,
    /// a place in the note, a note, or a file elsewhere: the link is the
    /// browser's to follow.
    pub fn linked_file(&self, folder: &str, href: &str) -> Option<String> {
        if href.starts_with('#') || !crate::relink::is_relative(href) {
            return None;
        }
        let decoded = crate::relink::decode(href.split(['?', '#']).next().unwrap_or(href));
        let path = doc::resolve_picture(folder, &decoded)?;
        if let Some(have) = self.vault_files().get(&path) {
            return Some(have.to_string());
        }
        self.uploads.values().flat_map(|(paths, _)| paths).find(|p| p.to_lowercase() == path.to_lowercase()).cloned()
    }

    /// A name for a note in `folder`: `stem`, or `stem 2` and on, past
    /// the names its other notes have, case aside, as the desktop finds a
    /// free file name (`free_path`).
    fn note_name_free_except(&self, folder: &str, stem: &str, except: Option<Key>) -> String {
        Self::free_name(stem, &self.taken_names(folder, except))
    }

    fn taken_names(&self, folder: &str, except: Option<Key>) -> HashSet<String> {
        let placed = self.placed();
        placed.notes.iter().filter(|(k, p)| Some(**k) != except && !p.trashed && p.folder == folder && !placed.gone.contains(*k)).map(|(_, p)| p.name.to_lowercase()).collect()
    }

    fn free_name(stem: &str, taken: &HashSet<String>) -> String {
        (1..).map(|n| if n == 1 { stem.to_string() } else { format!("{stem} {n}") }).find(|n| !taken.contains(&n.to_lowercase())).expect("a free name")
    }

    /// A note with `text`, put in `folder` under a free `name`, on every device: the vault first, so the others learn
    /// where it goes before its words come. Its key.
    fn place_new(&mut self, folder: &str, name: String, text: &str, origin: Origin, rng: &mut impl Random) -> String {
        self.gone_now();
        let key = Key::random();
        let room = key.to_string();
        let d = self.rooms.made();
        d.record(text, origin);
        self.rooms.docs.insert(room.clone(), d);
        let vault = self.rooms.doc(vault::ROOM);
        // Its folder gone meanwhile (on another device): made again, as a
        // note put back into one is.
        if !folder.is_empty() && !vault.folders().contains(folder) {
            let _ = vault.make_folder(vault::parent_of(folder), vault::leaf_of(folder));
        }
        vault.set_place(key, &Place { folder: folder.to_string(), name, pinned: false, trashed: false });
        self.session.saved(vault::ROOM, &mut self.rooms, rng);
        self.session.saved(&room, &mut self.rooms, rng);
        self.changed.insert(room.clone());
        room
    }

    /// A Markdown file dropped on the page (`file`, its name, and its
    /// words) brought in as a note in `folder`: a copy, under the file's
    /// name made plain, or the next one free there, its history starting
    /// with it. Its links to the files dropped with it, `brought` (each
    /// one's name and the path it was put at), rewritten to find them
    /// ([`crate::import::brought`]). Its key; or why not, in words.
    pub fn import_note(&mut self, folder: &str, file: &str, text: &str, brought: &[(String, String)], rng: &mut impl Random) -> Result<String, String> {
        self.import_notes(folder, [(file, text)], brought, rng).pop().expect("one file")
    }

    /// Reserve names as the drop is processed, reading the folder once.
    /// Keep the result for each file in order, including refusals.
    pub fn import_notes<'a>(&mut self, folder: &str, files: impl IntoIterator<Item = (&'a str, &'a str)>, brought: &[(String, String)], rng: &mut impl Random) -> Vec<Result<String, String>> {
        self.gone_now();
        let mut taken = self.taken_names(folder, None);
        files.into_iter().map(|(file, text)| {
            if text.is_empty() {
                return Err("there's nothing in it".into());
            }
            if text.len() as u64 > IMPORT_MOST {
                return Err("it's too big to be a note".into());
            }
            let file = file.rsplit(['/', '\\']).next().unwrap_or(file);
            let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
            let stem = if name::is_plain_name(stem) { stem.to_string() } else { name::slug(stem) };
            let name = Self::free_name(&stem, &taken);
            taken.insert(name.to_lowercase());
            let text = crate::import::brought(text, folder, brought);
            Ok(self.place_new(folder, name, &text, Origin::Import, rng))
        }).collect()
    }

    /// The welcome note asked for again (Settings' "Add the getting-started
    /// note"), `md` as this browser makes it: the one nobody has written
    /// in, if there is one (not in Deleted), rather than a second the same
    /// beside it; else a new one at the top level, under the first free
    /// name ("Welcome to Carnet 2" beside one written in), sent as any new
    /// note is. Its key.
    pub fn add_welcome(&mut self, md: &str, rng: &mut impl Random) -> String {
        self.gone_now();
        let placed = self.placed();
        let untouched = self.rooms.docs.iter().find(|(room, d)| {
            Key::parse(room).is_some_and(|k| placed.notes.get(&k).is_some_and(|p| !p.trashed) && !placed.gone.contains(&k)) && d.text() == md
        });
        if let Some((room, _)) = untouched {
            return room.clone();
        }
        drop(placed);
        let name = self.note_name_free_except("", carnet_core::welcome::TITLE, None);
        self.place_new("", name, md, Origin::Save, rng)
    }

    /// A file put in here at `path`, to go to the server and then the
    /// vault: its id, in hex. Nothing to do for one the vault has there
    /// already. `None` for one too big to send.
    pub fn upload(&mut self, path: &str, bytes: Vec<u8>) -> Option<String> {
        if bytes.len() > carnet_sync::crypto::MAX_BLOB {
            return None;
        }
        let id = self.session.blob_id(&bytes);
        let hexed = hex(&id);
        // Put in again at a path another file was on its way to: that
        // one goes there no more.
        for (other, (paths, _)) in &mut self.uploads {
            if *other != id {
                paths.retain(|p| p != path);
            }
        }
        self.uploads.retain(|_, (paths, _)| !paths.is_empty());
        if self.file_id(path).as_deref() == Some(hexed.as_str()) {
            return Some(hexed);
        }
        // The same file put in under another name too: sent once,
        // named at each.
        let (paths, _) = self.uploads.entry(id).or_insert_with(|| (Vec::new(), bytes));
        if !paths.iter().any(|p| p == path) {
            paths.push(path.to_string());
        }
        self.offer_again();
        Some(hexed)
    }

    /// How many files put in here the server hasn't got yet.
    pub fn files_waiting(&self) -> usize {
        self.uploads.len()
    }

    /// The files put in here the server hasn't got yet, by id in hex:
    /// what the page's own list of them keeps.
    pub fn uploading(&self) -> Vec<String> {
        self.uploads.keys().map(|id| hex(id)).collect()
    }

    /// Why the files waiting wait, if it's something that won't mend
    /// by itself: words to show. None while none waits.
    pub fn files_held(&self) -> Option<&'static str> {
        self.held.filter(|_| !self.uploads.is_empty())
    }

    /// The files waiting, offered again: a while after one didn't go.
    /// Those offered and not answered too (a link not followed is never
    /// answered).
    pub fn retry_files(&mut self) {
        self.offered.clear();
        self.offer_again();
    }

    /// Every file put in here and not on the server, but those being
    /// sent, offered (again): logged in, or the server has room again
    /// for the ones it held back (the account full, or read only).
    fn offer_again(&mut self) {
        // Not logged in: at the login.
        if !self.session.is_ready() {
            return;
        }
        let mut ids: Vec<(BlobId, usize)> =
            self.uploads.iter().filter(|(id, _)| !self.offered.contains(*id) && !self.sending.contains(*id)).map(|(id, (_, bytes))| (*id, bytes.len())).collect();
        ids.sort_unstable();
        self.offered.extend(ids.iter().map(|(id, _)| *id));
        self.session.offer_blobs(ids);
    }

    /// The id, in hex, of the file at `path` (from the notes folder).
    pub fn file_id(&self, path: &str) -> Option<String> {
        self.rooms.docs.get(vault::ROOM)?.files().get(path).cloned()
    }

    /// The picture at `path` (from the notes folder) asked for; it comes
    /// in [`Notes::files`]. Its id, in hex, or `None` if the vault
    /// doesn't have it. One dropped since (a version brought back shows
    /// it) is asked for by the id it had, and named again when it comes.
    pub fn get_picture(&mut self, path: &str) -> Option<String> {
        let id = match self.file_id(path) {
            Some(id) => id,
            None => {
                let id = self.rooms.docs.get(vault::ROOM)?.dropped_id(path)?;
                let blob: BlobId = unhex(&id)?.try_into().ok()?;
                self.reviving.entry(blob).or_default().push(path.to_string());
                id
            }
        };
        let bytes: Vec<u8> = (0..32).map(|i| u8::from_str_radix(id.get(2 * i..2 * i + 2).unwrap_or("00"), 16).unwrap_or(0)).collect();
        self.session.get_blob(bytes.try_into().ok()?);
        Some(id)
    }

    /// Every file the vault names, by id in hex: what is worth keeping.
    pub fn file_ids(&self) -> Vec<String> {
        self.rooms.docs.get(vault::ROOM).map(|v| v.files().into_values().collect()).unwrap_or_default()
    }

    /// Asks for the account's devices: they come as [`Said::Devices`].
    pub fn list_devices(&mut self) {
        self.session.list_devices();
    }

    /// A passkey made in this browser added to the account (§7), by its
    /// PRF output: [`Said::PasskeySet`] once the server keeps it.
    pub fn add_passkey(&mut self, name: &str, credential: &[u8], prf: &[u8], rng: &mut impl Random) -> Result<(), String> {
        self.session.add_passkey(name, credential, prf, rng)
    }

    /// The passkey `id` names taken away: it lets no device in from now.
    pub fn remove_passkey(&mut self, id: &[u8; 32]) {
        self.session.remove_passkey(id);
    }

    /// Asks what the account keeps, and may: it comes as [`Said::Usage`].
    pub fn usage(&mut self) {
        self.session.usage();
    }

    /// Takes `device` out of the account. Another device: a new key goes
    /// to every device kept, so it reads nothing written from now on, and
    /// every waiting invite is taken back, as it had their codes (the
    /// vault's). This browser: it leaves. True if invites were taken back.
    pub fn remove_device(&mut self, device: &[u8], rng: &mut impl Random) -> Result<bool, String> {
        self.session.revoke(device, rng)?;
        if device == self.me.device.as_slice() {
            return Ok(false);
        }
        let taken = self.rooms.doc(vault::ROOM).forget_all_invites();
        if taken.is_empty() {
            return Ok(false);
        }
        self.session.take_back_invites(&taken);
        self.session.saved(vault::ROOM, &mut self.rooms, rng);
        self.changed.insert(vault::ROOM.to_string());
        Ok(true)
    }

    /// What this browser is called in the others' lists, changed now; the
    /// list comes again.
    pub fn rename(&mut self, name: &str, rng: &mut impl Random) {
        self.session.rename(name, rng);
    }

    /// Whether this account is the server's owner's, and its invites and
    /// accounts: they come as [`Said::Invites`].
    pub fn list_invites(&mut self) {
        self.session.list_invites();
    }

    /// A new invite, for someone's own account on this server: its code,
    /// to give them. The list comes again. `None` when not connected. The
    /// server keeps only its hash; the code goes into the vault after it,
    /// for every device of the account to show again, after a reload too.
    pub fn make_invite(&mut self, rng: &mut impl Random) -> Option<String> {
        let code = self.session.invite(rng)?;
        if self.rooms.doc(vault::ROOM).keep_invite(&code, now_secs()) {
            self.session.saved(vault::ROOM, &mut self.rooms, rng);
        }
        Some(code.text())
    }

    /// An invite not used yet, taken back: its code forgotten in the vault.
    pub fn drop_invite(&mut self, hash: [u8; 32], rng: &mut impl Random) {
        self.session.drop_invite(hash);
        if self.rooms.doc(vault::ROOM).forget_invite(&hash) {
            self.session.saved(vault::ROOM, &mut self.rooms, rng);
        }
    }

    /// Another person's account taken off the server, with all it keeps.
    pub fn remove_account(&mut self, account: &[u8]) {
        self.session.remove_account(account);
    }

    /// Opens a pairing: the code comes as [`Said::PairCode`].
    pub fn pair_open(&mut self, rng: &mut impl Random) {
        self.session.pair_open(rng);
    }

    pub fn pair_cancel(&mut self) {
        self.session.pair_cancel();
    }

    /// A new recovery code, set on the server: its twelve words, shown
    /// once and kept nowhere here. `None` when not connected.
    pub fn make_recovery(&mut self, rng: &mut impl Random) -> Option<String> {
        if !self.session.is_ready() {
            return None;
        }
        let code = RecoveryCode::generate(rng);
        self.session.set_recovery(&code, rng);
        Some(code.words())
    }

    /// A note's versions, newest first.
    pub fn history(&self, key: &str) -> Vec<Past> {
        let Some(d) = self.rooms.docs.get(key) else { return Vec::new() };
        let history = d.history();
        let texts: Vec<String> = history.iter().map(|r| d.text_at(&r.version).unwrap_or_default()).collect();
        history
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let (added, removed) = compare::word_delta(texts.get(i + 1).map_or("", String::as_str), &texts[i]);
                let mine = r.device.as_deref() == Some(self.me.device.as_slice());
                Past { version: hex(&r.version.to_bytes()), time: r.time, origin: r.origin, by: r.device.clone(), mine, added, removed }
            })
            .collect()
    }

    /// A note as it was at `version`, what changed since the version
    /// before it marked as the desktop's history marks it. The first
    /// version is shown as it was.
    pub fn past_html(&self, key: &str, version: &str) -> Option<String> {
        let d = self.rooms.docs.get(key)?;
        let history = d.history();
        let at = history.iter().position(|r| hex(&r.version.to_bytes()) == version)?;
        let new = d.text_at(&history[at].version).ok()?;
        let md = match history.get(at + 1).and_then(|r| d.text_at(&r.version).ok()) {
            Some(old) => {
                let (title, marked) = compare::marked(&old, &new);
                doc::to_markdown(title.as_deref(), &marked)
            }
            None => new,
        };
        Some(self.draw(key, &md))
    }

    /// The note made what it was at `version`, by a new change (history
    /// only grows), sent at once. False if it already was, or there is
    /// no such version.
    pub fn restore(&mut self, key: &str, version: &str, rng: &mut impl Random) -> bool {
        self.gone_now();
        let Some(d) = self.rooms.docs.get(key) else { return false };
        let Some(v) = unhex(version).and_then(|b| Version::from_bytes(&b)) else { return false };
        if !matches!(d.restore(&v), Ok(true)) {
            return false;
        }
        self.session.saved(key, &mut self.rooms, rng);
        true
    }
}

/// How [`Notes::save`]'s bytes are laid out, named in their header:
/// `CRS`, then the layout as a digit's byte (`b'0' + n`), so layout 1 is
/// the `CRS1` every build before there were layouts wrote. Raised when a
/// release changes what follows, with a step in [`STATE_UPGRADES`] from
/// the one before.
pub const STATE: u32 = 1;

/// Seconds since 1970, by this browser's clock.
fn now_secs() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        (js_sys::Date::now() / 1000.0) as u64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }
}

/// Where a picture is ([`doc::find_picture`]), spelled as the vault
/// spells it: a desktop on a disk that doesn't mind case shows
/// `Hill.JPG` for `hill.jpg`, and so does this.
fn find(folder: &str, src: &str, wiki: bool, files: &doc::Files) -> Option<String> {
    let path = doc::find_picture(folder, src, wiki, files)?;
    Some(files.get(&path).map_or(path, str::to_string))
}

/// A step from one layout to the next: what follows the header in one,
/// as the next has it, or `None` if it doesn't read.
type StateUpgrade = fn(Vec<u8>) -> Option<Vec<u8>>;

/// The steps, oldest first: `STATE_UPGRADES[n - 1]` takes layout n to
/// n + 1. The page keeps the result at its next save.
const STATE_UPGRADES: &[StateUpgrade] = &[];
const _: () = assert!(STATE_UPGRADES.len() + 1 == STATE as usize && STATE < 200, "a step per layout, a byte each");

fn header(layout: u32) -> [u8; 4] {
    [b'C', b'R', b'S', b'0' + layout as u8]
}

/// Never silently start over a browser's only copy of offline work.
#[derive(Debug, PartialEq)]
pub enum StateError {
    Newer(u32),
    Damaged,
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Newer(_) => "The notes kept in this browser were saved by a newer Carnet. Reload the page to get it.",
            Self::Damaged => "Carnet couldn’t read this browser’s notes. The saved copy has been left untouched.",
        })
    }
}

/// What follows the header. Only a first start has no state.
pub fn state_body(state: &[u8]) -> Result<Option<Vec<u8>>, StateError> {
    if state.is_empty() { return Ok(None); }
    let Some((&[b'C', b'R', b'S', n], body)) = state.split_first_chunk::<4>() else { return Err(StateError::Damaged) };
    let layout = n.checked_sub(b'0').map(u32::from).filter(|l| *l >= 1).ok_or(StateError::Damaged)?;
    if layout > STATE {
        return Err(StateError::Newer(layout));
    }
    let bytes = STATE_UPGRADES[layout as usize - 1..].iter()
        .try_fold(body.to_vec(), |b, step| step(b)).ok_or(StateError::Damaged)?;
    Ok(Some(bytes))
}

#[derive(Default)]
struct Snapshot<'a> {
    cursor: u64,
    fresh: HashMap<&'a str, &'a str>,
    removed: Vec<&'a str>,
    dropped: Vec<BlobId>,
}

/// Opening and merging both require complete records all the way to EOF.
fn read_snapshot(mut body: &[u8], mut room: impl FnMut(&str, &[u8]) -> Option<()>) -> Option<Snapshot<'_>> {
    let cursor = u64::from_be_bytes(take(&mut body)?.try_into().ok()?);
    let mut snapshot = Snapshot { cursor, ..Snapshot::default() };
    let mut seen = HashSet::new();
    while !body.is_empty() {
        let key = std::str::from_utf8(take(&mut body)?).ok()?;
        if !seen.insert(key) { return None; }
        let bytes = take(&mut body)?;
        match key {
            FRESH => {
                let mut drafts = bytes;
                while !drafts.is_empty() {
                    let key = std::str::from_utf8(take(&mut drafts)?).ok()?;
                    let folder = std::str::from_utf8(take(&mut drafts)?).ok()?;
                    Key::parse(key)?;
                    if snapshot.fresh.insert(key, folder).is_some() { return None; }
                }
            }
            FORGOTTEN => {
                for line in std::str::from_utf8(bytes).ok()?.lines() {
                    match line.split_once(' ')? {
                        ("room", key) if Key::parse(key).is_some() => snapshot.removed.push(key),
                        ("picture", id) => snapshot.dropped.push(unhex(id)?.try_into().ok()?),
                        _ => return None,
                    }
                }
            }
            _ => room(key, bytes)?,
        }
    }
    if snapshot.fresh.keys().any(|key| !seen.contains(key)) { return None; }
    Some(snapshot)
}

/// Where [`Notes::save`] keeps what the server is still to be told of
/// things gone: beside the docs, under a name no room has.
const FORGOTTEN: &str = "~forgotten";

/// Optional room and folder pairs for drafts. As with `~forgotten`, an
/// older reader skips this record because its bytes aren't a Loro doc.
const FRESH: &str = "~fresh";

fn blank_draft(text: &str) -> bool {
    text.trim().trim_start_matches('#').trim().is_empty()
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(crate) fn unhex(s: &str) -> Option<Vec<u8>> {
    s.len().is_multiple_of(2).then(|| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect())?
}

#[cfg(test)]
mod tests {
    use carnet_core::doc::resolve_picture as resolve;

    #[test]
    fn a_picture_resolves_from_its_notes_folder() {
        assert_eq!(resolve("", "attachments/a.png").as_deref(), Some("attachments/a.png"));
        assert_eq!(resolve("Trips/Lisbon", "../../attachments/a%20b.png").as_deref(), Some("attachments/a b.png"));
        assert_eq!(resolve("", "../x.png"), None, "out of the notes folder");
        assert_eq!(resolve("", "https://e.com/x.png"), None);
    }
}
