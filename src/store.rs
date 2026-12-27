//! Notes on disk: one Markdown file per note in a plain folder, named after
//! its title. Writes are atomic and synced (a temp file flushed to disk,
//! then renamed over the old one), and deleting moves the file to
//! `.trash/` — nothing is ever destroyed.
//!
//! The folder is shared with whatever else the user opens it in. A file
//! loaded here is written back only after an edit here, and only if it has
//! not changed on disk since it was read: a note edited elsewhere is
//! reloaded when it has no edits of its own, and when it has, the two are
//! merged.
//!
//! Every text a file is written with or read back at is also kept in the
//! [`Replica`]: each note's CRDT, so an edit here and one made elsewhere
//! merge instead of forking, and every version is remembered. The files
//! stay the truth; without a replica (it could not be opened, or a newer
//! Carnet wrote it), a note changed in both places is kept twice, as
//! before.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use carnet_core::doc::{self, Block, Doc, Kind, ListStyle, Table};
use carnet_sync::invite::InviteCode;
use carnet_sync::session::Docs;
use carnet_sync::vault::{self, FolderRefusal, Layout, Place};
use carnet_sync::{Key, Newer, Origin, Replica, Revision, Version};

#[path = "store_owned.rs"]
mod owned;
pub use owned::{Moved, is_owned, same_file, set_cell_srcs, set_srcs};
#[cfg(test)]
pub use owned::SWEEP_GRACE;

pub struct Note {
    /// Process-unique; keys the note's editors and scroll position.
    pub id: u64,
    /// `None` until the first save.
    pub path: Option<PathBuf>,
    pub title: String,
    pub doc: Doc,
    pub modified: SystemTime,
    /// When the file was made (its modified time where the system keeps
    /// no birth time); now, for a note made here.
    pub created: SystemTime,
    pub pinned: bool,
    /// Edited since the last save.
    pub dirty: bool,
    /// Bumped on every change; what caches key on.
    pub rev: u64,
    /// The title is the file's first `# ` heading. A file that never had
    /// one is titled by its name, and keeps not having one.
    pub h1: bool,
    /// The title was edited here, so the file may follow it to a new name.
    /// A file whose name and heading disagree is left as named until then.
    pub renamable: bool,
    /// The file used CRLF line endings; it keeps them.
    pub crlf: bool,
    /// Modified time and length for quick folder rescans.
    pub disk: Option<(SystemTime, u64)>,
    /// Hash the actual file text (including a BOM or original formatting),
    /// since another editor can change it without changing either stamp.
    disk_hash: Option<u64>,
    /// The folder it lives in, relative to the notes folder with `/`
    /// between the parts; empty for the top level.
    pub folder: String,
    /// Which note this is in the replica, across renames and moves; `None`
    /// until its file is first written or read with a replica open.
    pub key: Option<Key>,
}

/// A zero-filled extent after an interrupted write is valid UTF-8, but
/// taking it for a Markdown edit would replace good text on every device.
fn read_markdown(path: &Path) -> io::Result<String> {
    let text = fs::read_to_string(path)?;
    if text.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "This note contains binary data. Check the original file and retry."));
    }
    Ok(text)
}

impl Note {
    pub fn new(title: &str, doc: Doc) -> Self {
        Self {
            id: doc::new_id(),
            path: None,
            title: title.to_string(),
            doc,
            modified: SystemTime::now(),
            created: SystemTime::now(),
            pinned: false,
            dirty: true,
            rev: 0,
            h1: true,
            renamable: true,
            crlf: false,
            disk: None,
            disk_hash: None,
            folder: String::new(),
            key: None,
        }
    }

    /// The note in the file at `path`.
    fn load(path: &Path) -> io::Result<Self> {
        Self::load_text(path).map(|(note, _)| note)
    }

    /// The note in the file at `path`, and the file's text as it is: what
    /// the replica keeps, which a note written back need not be byte for
    /// byte (a BOM, for one, is dropped).
    pub(crate) fn load_text(path: &Path) -> io::Result<(Self, String)> {
        let src = read_markdown(path)?;
        let (title, doc) = doc::from_markdown(&src);
        let stem = stem_of(path);
        let note = Note {
            id: doc::new_id(),
            h1: title.is_some(),
            title: title.unwrap_or(stem),
            doc,
            modified: stamp(path).map_or(SystemTime::UNIX_EPOCH, |s| s.0),
            created: fs::metadata(path)
                .and_then(|m| m.created().or_else(|_| m.modified()))
                .unwrap_or(SystemTime::UNIX_EPOCH),
            pinned: false,
            dirty: false,
            rev: 0,
            renamable: false,
            crlf: src.contains("\r\n"),
            disk: stamp(path),
            disk_hash: Some(carnet_sync::text_hash(&src)),
            folder: String::new(),
            path: Some(path.to_path_buf()),
            key: None,
        };
        Ok((note, src))
    }

    pub fn display_title(&self) -> &str {
        let t = self.title.trim();
        if t.is_empty() { "Untitled" } else { t }
    }

    /// Only a rename can change links in other notes on save.
    pub fn needs_rename(&self) -> bool {
        self.renamable && self.path.as_ref().is_some_and(|p| {
            let wanted = slug(self.display_title());
            !same_stem(&stem_of(p), &wanted) && !numbered_as(p, &wanted)
        })
    }

    pub fn touch(&mut self) {
        self.dirty = true;
        self.rev += 1;
        self.modified = SystemTime::now();
    }

    /// Nothing written in it: no title, and only empty text.
    pub fn is_blank(&self) -> bool {
        self.title.trim().is_empty()
            && self
                .doc
                .blocks()
                .iter()
                .all(|b| matches!(&b.kind, Kind::Text(t) if t.trim().is_empty()))
    }

    /// Check one file before writing over it or opening it in the editor.
    /// An unreadable file must leave an edit dirty for retry or rescue.
    fn changed_text(&self, path: &Path) -> io::Result<Option<String>> {
        match read_markdown(path) {
            Ok(text) => Ok((Some(carnet_sync::text_hash(&text)) != self.disk_hash).then_some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// This note as the file at `path` has it now: the same note — its id,
    /// key, pin and folder kept — at a new revision, so what was counted
    /// from the old text is counted again. With the file's text.
    fn reread(&self, path: &Path) -> io::Result<(Note, String)> {
        let (mut fresh, text) = Note::load_text(path)?;
        fresh.id = self.id;
        fresh.key = self.key;
        fresh.pinned = self.pinned;
        fresh.folder = self.folder.clone();
        fresh.rev = self.rev.wrapping_add(1);
        Ok((fresh, text))
    }

    /// Its file moved to `to` by a rename here: one with no heading is
    /// called by its file's name, so by the new one now, as it would be
    /// read from there.
    fn renamed_to(&mut self, to: PathBuf) {
        self.disk = stamp(&to);
        if !self.h1 {
            self.title = stem_of(&to);
        }
        self.path = Some(to);
    }

    /// Where its file is, relative to the notes folder: how the replica
    /// names it.
    fn rel_path(&self) -> Option<String> {
        let name = file_name(self.path.as_deref()?);
        Some(if self.folder.is_empty() { name } else { format!("{}/{name}", self.folder) })
    }

    pub fn markdown(&self) -> String {
        let title = self.h1.then_some(self.title.as_str());
        let text = doc::to_markdown(title, &self.doc);
        if self.crlf {
            text.replace('\n', "\r\n")
        } else {
            text
        }
    }
}

/// What a save did.
#[derive(Debug, PartialEq)]
pub enum Saved {
    /// Nothing to write.
    Clean,
    Written,
    /// The file had changed on disk: the edits here and the ones there
    /// were merged, written, and the note reloaded with both.
    Merged,
    /// The file had changed on disk and there was nothing to merge from:
    /// the edits here went to a new file — the note at this index — and
    /// the note was reloaded from disk.
    Conflict(usize),
}

/// Kept locked so a rescan cannot import a live writer's fallback.
struct CrashCopy {
    rev: u64,
    path: PathBuf,
    _lock: fs::File,
}

pub struct Store {
    crash_copies: HashMap<u64, CrashCopy>,
    /// Attachments observed when this device moved a note or folder to
    /// Deleted. After a restart, leave unverified files to the regular sweep.
    trashed_attachments: HashMap<PathBuf, HashMap<String, u64>>,
    pub dir: PathBuf,
    pub notes: Vec<Note>,
    /// A move can succeed even if the pin list couldn't be updated.
    pub pins_unsaved: bool,
    /// `.md` files that could not be read as plain text, by name: left alone,
    /// and said so.
    pub skipped: Vec<String>,
    /// An external edit removed most of a note. Tell the user where the
    /// old file is once any active Undo notice has finished.
    pub external_backup: bool,
    /// Existing files held out of sync until their contents can be
    /// validated and, when necessary, backed up.
    pub blocked_edits: HashSet<PathBuf>,
    /// Files temporarily unreadable (including cloud placeholders).
    /// Retried on rescan; never treated as empty notes or as invalid UTF-8.
    pub unavailable: Vec<PathBuf>,
    /// Subtrees whose enumeration failed. Absence below these paths is
    /// unknown, never evidence of deletion.
    pub incomplete: Vec<PathBuf>,
    /// Last known titles, kept beside the replica outside cloud Documents.
    catalog: HashMap<PathBuf, String>,
    /// Incoming changes waiting for readable local files, persisted beside
    /// the replica so an offline restart cannot lose the retry.
    deferred: BTreeSet<Key>,
    /// Every folder under the notes folder, as relative paths, sorted:
    /// subfolders are folders too, and an empty one is still one.
    pub folders: Vec<String>,
    /// Folders of pictures other than the attachments folder, as relative
    /// paths: an export's `Attachments`, at any depth. What
    /// [`gather_pictures`](Self::gather_pictures) takes pictures from.
    pub picture_folders: Vec<String>,
    /// Every file in the notes folder that is not a note, by its path from
    /// it, as last looked: what an Obsidian embed's picture
    /// (`![[photo.png]]`) is looked for among ([`doc::find_picture`]).
    pub files: doc::Files,
    /// Files in those folders already looked at and left where they are
    /// (no note links to them, or one does in a way that can't be
    /// rewritten): looked at once, not at every rescan.
    gather_seen: HashSet<PathBuf>,
    /// Every note's CRDT, on this device; `None` when it could not be
    /// opened, and the notes work as plain files.
    pub replica: Option<Replica>,
    /// Why there is no replica, in words for the user, when they can do
    /// something about it: it was written by a newer Carnet, and left
    /// alone until this one is updated.
    pub replica_refused: Option<String>,
    /// Notes whose files took a new text here (a save, another app's edit,
    /// a restore) since sync last asked: what it has to send.
    changed: Vec<Key>,
    /// The vault doc took changes made here, not yet sent.
    vault_changed: bool,
    /// Notes made here from another device's text before the vault said
    /// where they go: not this device's to place.
    from_remote: HashSet<Key>,
    /// Deleted forever, here or elsewhere, and files put out of use:
    /// what sync has to tell the server.
    forgotten: Forgotten,
    /// Notes reloaded with another device's change, by note id: their
    /// docs as they were just before, for the app to carry the caret of
    /// the open one through the change ([`carnet_core::compare::carry`]).
    /// The first since last taken is kept.
    pub before_remote: HashMap<u64, Doc>,
    /// The vault's layout as last read, and the vault's version then.
    vault_read: Option<(Version, Arc<Layout>)>,
}

/// A replica keeps history even when a file leaves the library. At login,
/// offer the files in this folder and resume incoming rooms awaiting a file.
pub struct FolderDocs<'a> {
    dir: &'a Path,
    notes: &'a [Note],
    replica: &'a mut Replica,
}

impl FolderDocs<'_> {
    fn file_filter(&self) -> impl Fn(Key) -> bool + '_ {
        let live: HashMap<_, _> = self.notes.iter().filter_map(|n| Some((n.key?, n.path.as_deref()?))).collect();
        move |key| {
            if let Some(path) = live.get(&key) {
                return path.is_file();
            }
            self.replica.entry(key).is_some_and(|e| trashed_file(self.dir, &e.path).is_some())
        }
    }
}

impl Docs for FolderDocs<'_> {
    fn rooms(&self) -> Vec<String> {
        let present = self.file_filter();
        let mut rooms = self.replica.rooms();
        rooms.retain(|room| Key::parse(room).is_none_or(|key| self.replica.entry(key).is_none() || present(key)));
        rooms
    }

    fn doc(&mut self, room: &str) -> &carnet_sync::NoteDoc {
        self.replica.doc(room)
    }
}

/// What sync has to tell the server of things gone (docs/SYNC.md §4): the
/// notes deleted forever, whose rooms go, and the files no note shows
/// any more (their blob ids, hex), which it may drop.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Forgotten {
    pub keys: Vec<Key>,
    pub files: Vec<String>,
}

impl Forgotten {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.files.is_empty()
    }
}

/// What a note changed on another device did here.
#[derive(Debug, PartialEq)]
pub enum Remote {
    /// Nothing to do: the file has it already.
    Same,
    /// Note `i`, with no edits here, reloaded with it.
    Updated(usize),
    /// Note `i` had edits here: the two merged, written, and reloaded.
    Merged(usize),
    /// A note new to this device: its file made, note `i`.
    Created(usize),
    /// Notes moved, renamed, pinned, trashed or put back, or folders made
    /// or gone, as another device did: the list is to be shown again.
    Layout,
    /// Files came from another device: ones shown as missing are to be
    /// tried again.
    Files,
}

/// `CARNET_DIR`, else `~/Documents/Carnet`.
/// Where the notes live: `CARNET_DIR` when set, else the folder the
/// settings chose, else `~/Documents/Carnet`.
pub fn default_dir(chosen: Option<&Path>) -> PathBuf {
    if let Some(d) = std::env::var_os("CARNET_DIR") {
        return PathBuf::from(d);
    }
    chosen.map_or_else(documents_dir, Path::to_path_buf)
}

/// `~/Documents/Carnet`.
pub fn documents_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Documents").join("Carnet")
}

/// The note gone whose text `text` is most like, when at least half the
/// lines of the shorter one are in the other, and no other comes as
/// close: it is that note, renamed and changed (a word or two added to a
/// short note changes most of it, but keeps all of its lines). Taken from
/// `vanished`, so it is matched once.
fn take_similar(vanished: &mut Vec<(Key, String)>, text: &str) -> Option<Key> {
    let lines = |s: &str| -> HashSet<String> {
        s.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
    };
    let now = lines(text);
    let score = |old: &str| {
        let was = lines(old);
        let shorter = was.len().min(now.len());
        if shorter == 0 { 0.0 } else { was.intersection(&now).count() as f64 / shorter as f64 }
    };
    let mut scored: Vec<(f64, usize)> = vanished.iter().enumerate().map(|(i, (_, t))| (score(t), i)).collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    match scored.as_slice() {
        [(best, i), rest @ ..] if *best >= 0.5 && rest.first().is_none_or(|r| r.0 < *best) => {
            Some(vanished.remove(*i).0)
        }
        _ => None,
    }
}

/// Where the replica of the notes folder `notes` lives: the app's data
/// folder, under a name made from the notes folder's path, so another
/// folder chosen in the settings has its own (docs/SYNC.md §4). Tests keep
/// theirs beside their notes folder.
fn replica_dir(notes: &Path) -> Option<PathBuf> {
    if cfg!(test) {
        return Some(notes.with_extension("replica"));
    }
    let data = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?).join("Carnet")
    } else if cfg!(target_os = "macos") {
        PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support/Carnet")
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?
            .join("carnet")
    };
    Some(replica_location(&data, notes))
}

fn replica_location(data: &Path, notes: &Path) -> PathBuf {
    // Keep the same key before the first open creates the folder, and
    // while it is missing. On Windows even an absolute path can gain a
    // verbatim prefix when canonicalized.
    let absolute = std::path::absolute(notes).unwrap_or_else(|_| notes.to_path_buf());
    let notes = absolute.ancestors().find_map(|parent| {
        let canonical = fs::canonicalize(parent).ok()?;
        let rest = absolute.strip_prefix(parent).ok()?;
        Some(if rest.as_os_str().is_empty() { canonical } else { canonical.join(rest) })
    }).unwrap_or(absolute);
    let name = format!("{:016x}", carnet_sync::text_hash(&notes.to_string_lossy()));
    data.join("replica").join(name)
}

const PINS: &str = ".pinned";
const TRASH: &str = ".trash";

/// A tracked file still in Deleted, relative to that directory.
fn trashed_file<'a>(dir: &Path, rel: &'a str) -> Option<&'a str> {
    let rest = rel.strip_prefix(TRASH)?.strip_prefix('/')?;
    let path = Path::new(rest);
    (path.components().all(|c| matches!(c, std::path::Component::Normal(_)))
        && dir.join(rel).is_file()).then_some(rest)
}
/// Inside `.trash/`: where each thing in it came from, and when it went —
/// a line each, `name in the trash`, tab, `folder`, tab, `its name there`,
/// tab, `milliseconds since 1970`. What lets the Deleted folder put anything
/// back where it was, long after the notice that offered Undo has gone.
const ORIGINS: &str = ".origins";

/// The most a Markdown file brought in may hold ([`Store::import_note`]):
/// a long book is a megabyte or two, so a file past this is not a note,
/// and would only stall the page that opened it.
pub const IMPORT_MOST: u64 = 8 << 20;

/// Whether a file is Markdown by its name (`.md`, `.markdown`): a note,
/// dropped on the window, rather than a file a note keeps.
pub fn is_markdown(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

/// A note or a folder in the trash, as the Deleted folder lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Trashed {
    /// Where it is now, in `.trash/`.
    pub path: PathBuf,
    /// The folder it was in ("" for the top level) and its name there:
    /// where it goes back to. Unknown (trashed before this was kept), the
    /// top level under its name in the trash.
    pub folder: String,
    pub name: String,
    /// A note's title, a folder's name.
    pub title: String,
    /// A note's first words; a folder's notes, counted.
    pub snippet: String,
    pub is_folder: bool,
    pub when: SystemTime,
}

/// The folder a user saw before confirming permanent deletion. Include
/// non-note files, too, since deleting the folder would remove them all.
pub type DeletedFolder = HashMap<PathBuf, (SystemTime, u64, Option<u64>)>;

/// A sync client can preserve both the size and modification date of a
/// replacement. Compare the bytes, even for large documents and videos.
fn deletion_fingerprint(path: &Path, size: u64) -> Option<u64> {
    use std::hash::{DefaultHasher, Hasher};
    use std::io::Read as _;
    let mut file = fs::File::open(path).ok()?;
    let mut hash = DefaultHasher::new();
    let mut buf = [0; 32 * 1024];
    let mut left = size;
    while left != 0 {
        let n = left.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n]).ok()?;
        hash.write(&buf[..n]);
        left -= n as u64;
    }
    (file.read(&mut buf[..1]).ok()? == 0).then(|| hash.finish())
}

impl Trashed {
    pub fn folder_contents(&self) -> Option<DeletedFolder> {
        if !self.is_folder { return None; }
        let mut contents = HashMap::new();
        let mut dirs = vec![self.path.clone()];
        while let Some(dir) = dirs.pop() {
            for item in fs::read_dir(dir).ok()? {
                let item = item.ok()?;
                let path = item.path();
                if crate::disk::cloud_original(&path).is_some() || crate::disk::needs_download(&path) {
                    return None;
                }
                let meta = item.metadata().ok()?;
                if meta.is_dir() { dirs.push(path.clone()); }
                let fingerprint = if meta.is_file() {
                    Some(deletion_fingerprint(&path, meta.len())?)
                } else { None };
                contents.insert(path, (meta.modified().ok()?, meta.len(), fingerprint));
            }
        }
        Some(contents)
    }
}

impl Store {
    pub(crate) fn note_paths(&self) -> carnet_core::navigation::Paths {
        self.notes.iter().filter_map(|n| Some((n.key.map_or_else(|| format!("local:{}", n.id), |k| k.to_string()), n.rel_path()?))).collect()
    }

    /// Repair by stable note identity, including both sides of a folder
    /// move. The Markdown stays readable by every other editor.
    fn repair_note_links(&mut self, before: &carnet_core::navigation::Paths) -> io::Result<bool> {
        if !self.unavailable.is_empty() { return Ok(false); }
        use carnet_core::navigation as nav;
        let after = self.note_paths();
        let moved = nav::moves(before, &after);
        if moved.is_empty() { return Ok(false); }
        let mut changed = false;
        for i in 0..self.notes.len() {
            let n = &self.notes[i];
            let id = n.key.map_or_else(|| format!("local:{}", n.id), |k| k.to_string());
            let (Some(path), Some(to)) = (n.path.clone(), after.get(&id)) else { continue };
            let from = before.get(&id).unwrap_or(to);
            let text = if n.dirty { n.markdown() } else { read_markdown(&path)? };
            if nav::rewrite(&text, from, to, &moved).is_none() { continue; }
            // Merge anything another editor wrote before changing URLs.
            if self.notes[i].dirty { self.save(i, false)?; }
            self.try_refresh(i)?;
            let text = read_markdown(&path)?;
            let Some(new) = nav::rewrite(&text, from, to, &moved) else { continue };
            write_atomic(&path, &new)?;
            let n = &mut self.notes[i];
            nav::rewrite_doc(&mut n.doc, from, to, &moved);
            n.touch();
            n.dirty = false;
            n.disk = stamp(&path);
            n.disk_hash = Some(carnet_sync::text_hash(&new));
            self.track(i, &new, Origin::Save);
            changed = true;
        }
        Ok(changed)
    }

    pub fn open(dir: PathBuf) -> io::Result<Self> {
        let replica = replica_dir(&dir);
        Self::open_with(dir, replica)
    }

    /// [`open`](Store::open), the notes' history kept in `replica` (none,
    /// with `None`) rather than in the app's data folder: the screenshots'
    /// library, which leaves nothing behind there (shots.rs).
    pub fn open_with(dir: PathBuf, replica: Option<PathBuf>) -> io::Result<Self> {
        // A previously opened vault that went away must not be silently
        // recreated. A first-time vault may of course be made here.
        // Older installations already have a replica directory, even
        // though they have never written a title catalog.
        let known = replica.as_ref().is_some_and(|d| d.is_dir());
        if !known && !crate::disk::needs_download(&dir) && let Err(e) = fs::create_dir_all(&dir)
            && !crate::disk::is_offloaded(&e) && e.kind() != io::ErrorKind::PermissionDenied {
            return Err(e);
        }
        let (replica, replica_refused) = match replica.map(|d| Replica::open(&d)) {
            Some(Ok(r)) => (Some(r), None),
            Some(Err(e)) => {
                let why = Newer::of(&e).map(Newer::to_string).unwrap_or_else(||
                    "Carnet couldn’t open the notes’ history. The notes are available without history or sync.".into());
                (None, Some(why))
            }
            None => (None, None),
        };
        let paths_before = replica.as_ref().map(|r| r.keys().into_iter().filter_map(|k| r.entry(k).map(|e| (k.to_string(), e.path.clone()))).collect()).unwrap_or_default();
        let mut store = Self {
            crash_copies: HashMap::new(),
            trashed_attachments: HashMap::new(),
            dir,
            notes: Vec::new(),
            pins_unsaved: false,
            skipped: Vec::new(),
            external_backup: false,
            blocked_edits: HashSet::new(),
            unavailable: Vec::new(),
            incomplete: Vec::new(),
            catalog: HashMap::new(),
            deferred: BTreeSet::new(),
            folders: Vec::new(),
            picture_folders: Vec::new(),
            files: doc::Files::default(),
            gather_seen: HashSet::new(),
            replica,
            replica_refused,
            changed: Vec::new(),
            vault_changed: false,
            from_remote: HashSet::new(),
            forgotten: Forgotten::default(),
            before_remote: HashMap::new(),
            vault_read: None,
        };
        store.read_catalog(&paths_before);
        if let Some(path) = store.replica_dir().map(|d| d.join("cloud-pending.txt")) {
            store.deferred = fs::read_to_string(path).unwrap_or_default().lines().filter_map(Key::parse).collect();
        }
        let pins = store.read_pins();
        let mut taken = HashSet::new();
        let mut files = store.note_files(true)?;
        files.extend(store.recover_drafts());
        for (path, folder) in files {
            match store.read_external(&path, &folder, None) {
                Ok((mut note, text)) => {
                    note.pinned = pins.contains(&pin_key(&folder, &path));
                    note.folder = folder;
                    store.notes.push(note);
                    // Changed while the app was closed: another app's edit.
                    store.track_in(store.notes.len() - 1, &text, Origin::OtherApp, &mut taken);
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData && !store.blocked_edits.contains(&path) => store.skipped.push(file_name(&path)),
                Err(_) => store.unavailable.push(path),
            }
        }
        store.unavailable.sort();
        store.unavailable.dedup();
        if store.notes.is_empty() && store.skipped.is_empty() && store.unavailable.is_empty() {
            store.notes.push(welcome());
            store.save(0, true)?;
        }
        store.retry_remote();
        store.repair_note_links(&paths_before)?;
        store.remember_catalog();
        Ok(store)
    }

    fn read_pins(&self) -> HashSet<String> {
        fs::read_to_string(self.dir.join(PINS))
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim().to_lowercase())
            .filter(|l| !l.is_empty())
            .collect()
    }

    /// Every note file under the notes folder with the folder it is in,
    /// and the folders as found. Hidden ones (`.trash`, `.git`, an
    /// editor's own) are not notes.
    fn note_files(&mut self, opening: bool) -> io::Result<Vec<(PathBuf, String)>> {
        let mut found = Found::default();
        if walk(&self.dir, "", 0, &mut found).is_err() {
            found.incomplete.push(self.dir.clone());
        }
        if opening {
            for (path, folder) in found.interrupted {
                if let Some(to) = self.recover_save(&path, &folder) {
                    found.files.push((to, folder));
                }
            }
        }
        let trash = self.dir.join(TRASH);
        if trash.try_exists().unwrap_or(true) || crate::disk::has_cloud_placeholder(&trash) {
            let mut deleted = Found::default();
            if walk(&trash, "", 0, &mut deleted).is_err() { found.incomplete.push(trash); }
            found.incomplete.extend(deleted.incomplete);
            found.incomplete.extend(deleted.files.into_iter().filter(|(p, _)| crate::disk::needs_download(p)).map(|(p, _)| p));
        }
        found.incomplete.extend(found.others.iter().map(|rel| self.dir.join(rel)).filter(|path| crate::disk::needs_download(path)));
        self.incomplete = found.incomplete;
        self.unavailable.extend(self.incomplete.iter().cloned());
        self.unavailable.extend(found.files.iter().filter(|(p, _)| crate::disk::needs_download(p)).map(|(p, _)| p.clone()));
        if !self.incomplete.is_empty() {
            found.folders.extend(self.folders.iter().filter(|f| self.incomplete.iter().any(|p| self.folder_dir(f).starts_with(p))).cloned());
            let mut unavailable: HashSet<_> = self.unavailable.iter().cloned().collect();
            for path in self.catalog.keys() {
                let blocked = self.incomplete.iter().any(|p| path.starts_with(p));
                if blocked && unavailable.insert(path.clone()) {
                    self.unavailable.push(path.clone());
                }
                if blocked {
                    let mut parent = path.parent();
                    while let Some(p) = parent.filter(|p| *p != self.dir && p.starts_with(&self.dir)) {
                        if let Ok(rel) = p.strip_prefix(&self.dir) {
                            found.folders.push(rel.to_string_lossy().replace('\\', "/"));
                        }
                        parent = p.parent();
                    }
                }
            }
        }
        found.folders.sort_by_key(|f: &String| f.to_lowercase());
        found.folders.dedup();
        self.folders = found.folders;
        self.picture_folders = found.pictures;
        found.others.extend(self.files.paths().filter(|rel| self.incomplete.iter().any(|p| self.dir.join(rel).starts_with(p))).map(str::to_string));
        self.files = doc::Files::new(found.others);
        Ok(found.files)
    }

    pub fn is_unavailable(&self, path: &Path) -> bool {
        self.unavailable.iter().any(|p| p == path) || self.incomplete.iter().any(|p| path.starts_with(p))
    }

    fn require_complete_folder(&self, folder: &str) -> io::Result<()> {
        let dir = self.folder_dir(folder);
        if self.is_unavailable(&dir) || self.unavailable.iter().any(|p| p.starts_with(&dir)) {
            Err(io::Error::other("Download this folder before moving or deleting it"))
        } else { Ok(()) }
    }

    /// Display-only entries: never inserted into `notes` or written as text.
    pub fn unavailable_entries(&self) -> Vec<(PathBuf, String)> {
        let dirty: HashSet<_> = self.notes.iter().filter(|n| n.dirty).filter_map(|n| n.path.as_ref()).collect();
        let mut entries: Vec<_> = self.unavailable.iter()
            .filter(|p| *p != &self.dir)
            .filter(|p| !p.starts_with(self.dir.join(TRASH)))
            .filter(|p| !dirty.contains(p))
            .map(|p| (p.clone(), self.catalog.get(p).cloned().unwrap_or_else(|| stem_of(p))))
            .collect();
        entries.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then(a.0.cmp(&b.0)));
        entries.dedup_by(|a, b| a.0 == b.0);
        entries
    }

    fn read_catalog(&mut self, known_paths: &carnet_core::navigation::Paths) {
        let Some(path) = self.replica_dir().map(|d| d.join("catalog.json")) else { return };
        let entries = fs::read_to_string(path).ok()
            .and_then(|text| serde_json::from_str::<HashMap<String, String>>(&text).ok())
            .unwrap_or_else(|| known_paths.values().map(|rel| (rel.clone(), stem_of(Path::new(rel)))).collect());
        self.catalog = entries.into_iter().filter_map(|(rel, title)| {
            let path = Path::new(&rel);
            if path.components().any(|c| !matches!(c, std::path::Component::Normal(_))) { return None; }
            Some((self.dir.join(path), title))
        }).collect();
    }

    fn remember_catalog(&mut self) {
        let unavailable: HashSet<_> = self.unavailable.iter().collect();
        let mut entries: HashMap<_, _> = self.catalog.iter()
            .filter(|(p, _)| unavailable.contains(p) || self.incomplete.iter().any(|dir| p.starts_with(dir)))
            .map(|(p, t)| (p.clone(), t.clone())).collect();
        for n in &self.notes {
            if let Some(p) = &n.path { entries.insert(p.clone(), n.display_title().to_string()); }
        }
        let unchanged = self.catalog == entries;
        self.catalog = entries;
        let Some(path) = self.replica_dir().map(|d| d.join("catalog.json")) else { return };
        if unchanged && path.exists() { return; }
        let relative: HashMap<_, _> = self.catalog.iter().filter_map(|(p, t)|
            Some((p.strip_prefix(&self.dir).ok()?.to_string_lossy().into_owned(), t))).collect();
        if let Ok(text) = serde_json::to_string(&relative) { let _ = write_atomic(&path, &text); }
    }

    fn keep_deferred(&self) -> io::Result<()> {
        if let Some(path) = self.replica_dir().map(|d| d.join("cloud-pending.txt")) {
            let text: String = self.deferred.iter().map(|k| format!("{k}\n")).collect();
            write_atomic(&path, &text)?;
        }
        Ok(())
    }

    fn retry_remote(&mut self) -> bool {
        if !self.unavailable.is_empty() { return false; }
        let mut changed = false;
        for key in self.deferred.iter().copied().collect::<Vec<_>>() {
            if let Ok(remote) = self.remote_changed(key) {
                changed |= !matches!(remote, Remote::Same);
            }
        }
        changed
    }

    /// Where a folder is on disk.
    pub fn folder_dir(&self, folder: &str) -> PathBuf {
        folder
            .split('/')
            .filter(|p| !p.is_empty())
            .fold(self.dir.clone(), |d, p| d.join(p))
    }

    /// `p`, if it is in the notes folder (or is it), `..` worked out as
    /// written. What a write, a rename, a removal or a folder made for
    /// sync, or for a path a note's text names, is checked by first: the
    /// vault reads a name that could reach out as not there, and this
    /// makes sure, whatever slipped past.
    pub(crate) fn inside(&self, p: PathBuf) -> io::Result<PathBuf> {
        if within(&self.dir, &p) {
            Ok(p)
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidInput, "that place is outside the notes folder"))
        }
    }

    /// A new folder named `name` inside `parent` ("" for the top level).
    /// Returns its relative path.
    pub fn create_folder(&mut self, parent: &str, name: &str) -> io::Result<String> {
        if self.is_unavailable(&self.folder_dir(parent)) {
            return Err(io::Error::other("Download this folder before creating a folder in it"));
        }
        // A folder named as the pictures' holds pictures, at any depth:
        // made here, it would not be listed. (The web's rule too.)
        let name = vault::folder_name(name).map_err(io::Error::other)?;
        let rel = if parent.is_empty() {
            name
        } else {
            format!("{parent}/{name}")
        };
        fs::create_dir_all(self.folder_dir(&rel))?;
        if !self.folders.iter().any(|f| same_stem(f, &rel)) {
            self.folders.push(rel.clone());
            self.folders.sort_by_key(|f| f.to_lowercase());
        }
        Ok(rel)
    }

    /// Whether a folder holds nothing: no note in it or under it (a new
    /// note nobody wrote in is not one).
    pub fn folder_is_empty(&self, folder: &str) -> bool {
        let under = format!("{folder}/");
        !self.notes.iter().any(|n| {
            (n.folder == folder || n.folder.starts_with(&under))
                && !(n.path.is_none() && n.is_blank())
        })
    }

    /// Renames `folder` to `name`, in the same parent: the folder on disk,
    /// then its subfolders, its notes' folders and files, and the pins
    /// that name them. Links between files inside it, and from it to the
    /// pictures' folder, keep working: it stays as deep as it was. A name
    /// another folder there has is refused; one that differs only in case
    /// is the same folder, renamed. Returns the new relative path. The
    /// notes' edits must be saved first.
    pub fn rename_folder(&mut self, folder: &str, name: &str) -> io::Result<String> {
        let name = vault::folder_name(name).map_err(io::Error::other)?;
        let parent = vault::parent_of(folder);
        let to = if parent.is_empty() { name } else { format!("{parent}/{name}") };
        if to == folder {
            return Ok(to);
        }
        if !same_stem(&to, folder) && self.folder_dir(&to).exists() {
            return Err(io::Error::other("there is a folder of that name already"));
        }
        self.relocate_folder(folder, &to)?;
        Ok(to)
    }

    /// Moves `folder` into `parent` ("" for the top level), under its own
    /// name: the folder on disk with everything in it, then as
    /// [`rename_folder`](Self::rename_folder) has it — its subfolders, its
    /// notes' folders and files, the pins. Not into itself or a folder
    /// inside it, nor where a folder of its name is. Links between files
    /// inside it keep working as they are; when it goes deeper or less
    /// deep, its notes' links to pictures outside it (the pictures'
    /// folder) are rewritten from where they now are, and those notes
    /// saved. Returns the new path and the notes rewritten. The notes'
    /// edits must be saved first.
    pub fn move_folder(&mut self, folder: &str, parent: &str) -> io::Result<(String, Vec<u64>)> {
        if vault::is_inside(parent, folder) {
            return Err(io::Error::other(FolderRefusal::IntoItself));
        }
        if !parent.is_empty() && !self.folders.iter().any(|f| f == parent) {
            return Err(io::Error::other(FolderRefusal::Gone));
        }
        let leaf = vault::leaf_of(folder);
        let to = if parent.is_empty() { leaf.to_string() } else { format!("{parent}/{leaf}") };
        if to == folder {
            return Ok((to, Vec::new()));
        }
        if self.folder_dir(&to).exists() || self.folders.iter().any(|f| same_stem(f, &to)) {
            return Err(io::Error::other(FolderRefusal::Taken(leaf.to_string())));
        }
        let depth = |f: &str| f.split('/').count();
        let deeper = depth(&to) != depth(folder);
        let from_dir = self.folder_dir(folder);
        let under = format!("{folder}/");
        // Where each embed's picture was found from, before: looked for
        // again from the note's new folder after.
        let was_files = self.files.clone();
        self.relocate_folder(folder, &to)?;
        if !deeper {
            return Ok((to, Vec::new()));
        }
        self.index_files();
        let to_under = format!("{to}/");
        // A path from the notes folder (or the folder's own) as it is now.
        let now = |f: &str| match f.strip_prefix(&under) {
            Some(rest) => format!("{to}/{rest}"),
            None if f == folder => to.clone(),
            None => f.to_string(),
        };
        let mut relinked = Vec::new();
        for i in 0..self.notes.len() {
            let new_folder = self.notes[i].folder.clone();
            if new_folder != to && !new_folder.starts_with(&to_under) {
                continue;
            }
            let old_folder = format!("{folder}{}", &new_folder[to.len()..]);
            let (old_dir, new_dir) = (self.folder_dir(&old_folder), self.folder_dir(&new_folder));
            let files = &self.files;
            let moved_src = |src: &str, wiki: bool| match wiki {
                // An embed is looked for, not followed: one found from the
                // note's old folder and not from its new one is named by
                // its path from the notes folder, as it now is.
                true => {
                    let was = doc::find_picture(&old_folder, src, true, &was_files).map(|w| now(&w));
                    was.filter(|w| doc::find_picture(&new_folder, src, true, files).as_ref() != Some(w))
                }
                false if is_relative(src) => {
                    let at = old_dir.join(decode_src(src));
                    // Moved with it: the link as it was still leads there.
                    if within(&from_dir, &at) {
                        return None;
                    }
                    Some(relative(&new_dir, &at))
                }
                false => None,
            };
            let note = &mut self.notes[i];
            let mut changed = false;
            for b in 0..note.doc.len() {
                let new = match &note.doc.blocks()[b].kind {
                    Kind::Image { src, wiki, .. } => moved_src(src, *wiki),
                    Kind::Table(t) => {
                        let mut cells = t.clone();
                        let mut any = false;
                        for cell in cells.rows.iter_mut().flat_map(|r| r.cells.iter_mut()) {
                            if let Some(new) = doc::relink_cell(cell, |p| moved_src(&p.src, p.wiki)) {
                                *cell = new;
                                any = true;
                            }
                        }
                        if any {
                            note.doc.block_mut(b).kind = Kind::Table(cells);
                            changed = true;
                        }
                        None
                    }
                    _ => None,
                };
                if let Some(new) = new
                    && let Kind::Image { src, .. } = &mut note.doc.block_mut(b).kind
                    && *src != new
                {
                    *src = new;
                    changed = true;
                }
            }
            if changed {
                self.notes[i].touch();
                self.save(i, false)?;
                relinked.push(self.notes[i].id);
            }
        }
        Ok((to, relinked))
    }

    /// `folder` to `to` on disk, and everything that names it here: its
    /// subfolders, its notes' folders and files, the pins.
    fn relocate_folder(&mut self, folder: &str, to: &str) -> io::Result<()> {
        self.require_complete_folder(folder)?;
        let before = self.note_paths();
        let (from_dir, to_dir) = (self.inside(self.folder_dir(folder))?, self.inside(self.folder_dir(to))?);
        rename_retrying(&from_dir, &to_dir)?;
        let moved = |f: &str| vault::relocated(f, folder, to);
        for f in &mut self.folders {
            if let Some(new) = moved(f) {
                *f = new;
            }
        }
        self.folders.sort_by_key(|f| f.to_lowercase());
        let mut pinned = false;
        for n in &mut self.notes {
            let Some(new) = moved(&n.folder) else { continue };
            pinned |= n.pinned;
            n.folder = new;
            if let Some(rest) = n.path.as_deref().and_then(|p| p.strip_prefix(&from_dir).ok()) {
                n.path = Some(to_dir.join(rest));
            }
        }
        self.pins_after_move(pinned);
        self.repair_note_links(&before)?;
        Ok(())
    }

    /// Whether a folder has a file in it or under it, a note or not: a
    /// picture, a PDF, the Finder's `.DS_Store`. One that has can't just be
    /// removed; it goes to the trash, whole.
    pub fn folder_has_files(&self, folder: &str) -> bool {
        fn any_file(dir: &Path, depth: usize) -> bool {
            let Ok(entries) = fs::read_dir(dir) else { return false };
            entries.flatten().any(|e| match e.file_type() {
                Ok(t) if t.is_dir() => depth >= 16 || any_file(&e.path(), depth + 1),
                _ => true,
            })
        }
        any_file(&self.folder_dir(folder), 0)
    }

    /// Removes an empty folder (and its empty subfolders). A folder with
    /// anything in it — a note, or a file Carnet does not show — stays:
    /// that one goes to the trash instead.
    pub fn delete_folder(&mut self, folder: &str) -> io::Result<()> {
        self.require_complete_folder(folder)?;
        if !self.folder_is_empty(folder) {
            return Err(io::Error::other("the folder still has notes in it"));
        }
        if self.folder_has_files(folder) {
            return Err(io::Error::other("the folder has files in it that aren't notes"));
        }
        // Deepest first, so each is empty when its turn comes: the
        // subfolders on disk, listed or not.
        fn remove_empty(dir: &Path) -> io::Result<()> {
            for e in fs::read_dir(dir)?.flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    remove_empty(&e.path())?;
                }
            }
            fs::remove_dir(dir)
        }
        remove_empty(&self.folder_dir(folder))?;
        let under = format!("{folder}/");
        self.folders.retain(|f| f != folder && !f.starts_with(&under));
        for n in &mut self.notes {
            if n.folder == folder || n.folder.starts_with(&under) {
                n.folder.clear();
            }
        }
        Ok(())
    }

    /// Moves a folder — its notes, pictures and whatever else is in it —
    /// to `.trash/`, whole, and forgets its notes. Their edits must be
    /// saved first. Returns where it went.
    pub fn trash_folder(&mut self, folder: &str) -> io::Result<PathBuf> {
        self.require_complete_folder(folder)?;
        let bin = self.dir.join(TRASH);
        fs::create_dir_all(&bin)?;
        let leaf = folder.rsplit('/').next().unwrap_or(folder);
        let mut to = bin.join(leaf);
        let mut n = 2;
        while occupied(&to)? {
            to = bin.join(format!("{leaf} {n}"));
            n += 1;
        }
        rename_retrying(&self.folder_dir(folder), &to)?;
        let (parent, _) = folder.rsplit_once('/').unwrap_or(("", folder));
        self.note_origin(&to, Some((parent, leaf, false)));
        let under = format!("{folder}/");
        let inside = |f: &str| f == folder || f.starts_with(&under);
        // Its notes kept in the replica at their places in the trash: the
        // vault says they're trashed, not gone.
        let in_trash = file_name(&to);
        if let Some(r) = self.replica.as_mut() {
            for n in self.notes.iter().filter(|n| inside(&n.folder)) {
                if let (Some(key), Some(rel)) = (n.key, n.rel_path()) {
                    let inner = if n.folder == folder { rel.rsplit('/').next().unwrap_or(&rel).to_string() } else { rel[under.len()..].to_string() };
                    let _ = r.moved(key, &format!("{TRASH}/{in_trash}/{inner}"));
                }
            }
        }
        let photos = self.attachment_snapshot(self.notes.iter().filter(|n| inside(&n.folder)));
        self.trashed_attachments.insert(to.clone(), photos);
        let pinned = self.notes.iter().any(|n| n.pinned && inside(&n.folder));
        self.notes.retain(|n| !inside(&n.folder));
        self.folders.retain(|f| !inside(f));
        self.pins_after_move(pinned);
        Ok(to)
    }

    /// Puts a trashed folder back where it was, its notes with it.
    pub fn restore_folder(&mut self, from: &Path, folder: &str) -> io::Result<()> {
        let to = self.inside(self.folder_dir(folder))?;
        if to.exists() {
            return Err(io::Error::other("a folder of that name is there again"));
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        rename_retrying(from, &to)?;
        // Two notes may have identical contents. Transfer the exact
        // paths before the scan, so each keeps its own history.
        if let Some(r) = self.replica.as_mut() {
            let prefix = format!("{TRASH}/{}/", file_name(from));
            for key in r.keys() {
                if let Some(inner) = r.entry(key).and_then(|e| e.path.strip_prefix(&prefix)) {
                    let _ = r.moved(key, &format!("{folder}/{inner}"));
                }
            }
        }
        self.trashed_attachments.remove(from);
        self.note_origin(from, None);
        self.rescan();
        Ok(())
    }

    /// Moves note `i` into `folder`, file and all, under its own name or
    /// the first free one there. Its pictures stay where they are; the
    /// note's links to them are rewritten from its new place: an edit,
    /// saved, which syncs like any other. The user's move, here; a note
    /// put where another device moved it follows with
    /// [`place_note`](Self::place_note) instead.
    pub fn move_note(&mut self, i: usize, folder: &str) -> io::Result<()> {
        if self.notes[i].folder == folder {
            return Ok(());
        }
        let before = self.note_paths();
        let old = self.place_note(i, folder)?;
        let (from_dir, to_dir) = (self.folder_dir(&old), self.folder_dir(folder));
        let mut relinked = false;
        let files = &self.files;
        // Where a picture is from the new folder, when it changes.
        let moved_src = |src: &str, wiki: bool| match wiki {
            // An embed is looked for, not followed: one found from the
            // note's old folder and not from its new one is named by its
            // path from the notes folder.
            true => {
                let was = doc::find_picture(&old, src, true, files);
                was.filter(|w| doc::find_picture(folder, src, true, files).as_ref() != Some(w))
            }
            false if is_relative(src) => Some(relative(&to_dir, &from_dir.join(decode_src(src)))),
            false => None,
        };
        let note = &mut self.notes[i];
        for b in 0..note.doc.len() {
            let new = match &note.doc.blocks()[b].kind {
                Kind::Image { src, wiki, .. } => moved_src(src, *wiki),
                // A table's pictures among its cells' words, the same way.
                Kind::Table(t) => {
                    let mut cells = t.clone();
                    let mut changed = false;
                    for cell in cells.rows.iter_mut().flat_map(|r| r.cells.iter_mut()) {
                        if let Some(new) = doc::relink_cell(cell, |p| moved_src(&p.src, p.wiki)) {
                            *cell = new;
                            changed = true;
                        }
                    }
                    if changed {
                        note.doc.block_mut(b).kind = Kind::Table(cells);
                        relinked = true;
                    }
                    None
                }
                _ => None,
            };
            if let Some(new) = new
                && let Kind::Image { src, .. } = &mut note.doc.block_mut(b).kind
                && *src != new
            {
                *src = new;
                relinked = true;
            }
        }
        if relinked {
            self.notes[i].touch();
            self.save(i, false)?;
        }
        self.pins_after_move(self.notes[i].pinned);
        self.repair_note_links(&before)?;
        Ok(())
    }

    /// Note `i`'s file moved into `folder`, under its own name or the
    /// first free one there, its text as it is. Where the vault says it
    /// lives, it goes so (docs/SYNC.md §4): its text was written there (a
    /// note come before its place, put at the top meanwhile), or rewritten
    /// by the device that moved it, and comes as that device's edit.
    /// Rewritten here as well, its links would be moved twice, or moved
    /// for a move nobody made. Returns the folder it was in.
    fn place_note(&mut self, i: usize, folder: &str) -> io::Result<String> {
        if self.notes[i].dirty {
            return Err(io::Error::other("it has changes that are not saved yet"));
        }
        // Changed in another app since it was read (a sync, a pull): that
        // is the version that moves, not ours from before.
        self.try_refresh(i)?;
        fs::create_dir_all(self.inside(self.folder_dir(folder))?)?;
        if let Some(from) = self.notes[i].path.clone() {
            let to = self.inside(self.free_path(&stem_of(&from), None, folder)?)?;
            publish_new(&from, &to)?;
            self.notes[i].renamed_to(to);
        }
        let old = std::mem::replace(&mut self.notes[i].folder, folder.to_string());
        if let (Some(key), Some(rel), Some(replica)) =
            (self.notes[i].key, self.notes[i].rel_path(), self.replica.as_mut())
        {
            let _ = replica.moved(key, &rel);
        }
        Ok(old)
    }

    /// Where an image's `src` points, for a note in `folder`: a file on
    /// disk, or `None` for a web address, or a file on another computer
    /// ([`on_network`]), which is never looked at.
    pub fn resolve(&self, folder: &str, src: &str) -> Option<PathBuf> {
        if is_web(src) {
            return None;
        }
        // As written (a share on Windows is a name with `\` in it here;
        // `file:////host/…` is one too), and as joined.
        let (named, p) = if let Some(rest) = src.strip_prefix("file://") {
            let path = decode_src(rest.strip_prefix('/').unwrap_or(rest));
            (PathBuf::from(decode_src(rest)), PathBuf::from(path))
        } else if Path::new(src).is_absolute() {
            (PathBuf::from(src), PathBuf::from(src))
        } else {
            let path = decode_src(src);
            (PathBuf::from(&path), self.folder_dir(folder).join(path))
        };
        (!on_network(&named) && !on_network(&p)).then_some(p)
    }

    /// Where a picture a note in `folder` shows is on disk: its `src`, and
    /// whether an Obsidian embed (`![[…]]`) names it, looked for as
    /// Obsidian looks ([`doc::find_picture`]). `None` for a web address.
    pub fn picture_file(&self, folder: &str, src: &str, wiki: bool) -> Option<PathBuf> {
        match wiki {
            true => doc::find_picture(folder, src, true, &self.files).map(|p| self.folder_dir(&p)),
            false => self.resolve(folder, src),
        }
    }

    /// The file a link in a note in `folder` points at, when it is one in
    /// the notes folder: an export's PDF, a recording. `None` for a web
    /// address, or a file elsewhere or not there.
    pub fn linked_file(&self, folder: &str, src: &str) -> Option<PathBuf> {
        let p = self.resolve(folder, src.trim())?;
        (p.is_file() && key_under(&self.dir, &p).is_some()).then_some(p)
    }

    /// Keeps a picture with the notes: `bytes` written to the attachments
    /// folder under a new name ending in `ext`. Returns the `src` a note in
    /// `folder` links to it by.
    pub fn save_attachment(&self, folder: &str, ext: &str, bytes: &[u8]) -> io::Result<String> {
        self.save_attachment_as(folder, &format!("pasted-{}", timestamp()), ext, bytes)
    }

    /// Keeps a picture with the notes, as [`save_attachment`](
    /// Self::save_attachment) does, named for `stem` made plain (or the
    /// first such name free).
    pub fn save_attachment_as(&self, folder: &str, stem: &str, ext: &str, bytes: &[u8]) -> io::Result<String> {
        let dir = self.dir.join(ATTACHMENTS);
        fs::create_dir_all(&dir)?;
        let path = free_file(&dir, &slug(stem).replace(' ', "-"), ext)?;
        write_attachment(&path, bytes, |_| {})?;
        Ok(relative(&self.folder_dir(folder), &path))
    }

    /// Copies a picture or a document from elsewhere into the attachments
    /// folder, under its own name (or the first free one), its kind kept,
    /// or none ([`copy_in_file`](Self::copy_in_file)). Returns its `src`,
    /// as `save_attachment` does.
    pub fn import_attachment(&self, folder: &str, from: &Path) -> io::Result<String> {
        let to = self.copy_in_file(from)?;
        Ok(relative(&self.folder_dir(folder), &to))
    }
    /// The files in an export's `Attachments` folders ([`picture_folders`](
    /// Self::picture_folders)) that notes link to move into the attachments
    /// folder, where pictures are kept and synced from, and the links follow
    /// them. Each goes under its own name made plain, or the first one free
    /// there: none is written over.
    ///
    /// A file moves only when every note that names it does so by a link
    /// that can be rewritten (`](…)`, `src="…"`, an Obsidian `[[…]]` or
    /// `![[…]]`, which stays one, named by its new path) and has no edits
    /// not yet saved. One no note links to stays, and so does one whose new
    /// name an Obsidian link elsewhere names, found by name: that link
    /// would find it there in place of its own. Each is
    /// copied first, then its notes' links are rewritten, and only then is
    /// the old file removed, so no link ever points at nothing; a note that
    /// can't be written keeps the old file where it was. An emptied folder
    /// goes. A file left where it is is not looked at again.
    pub fn gather_pictures(&mut self) -> Gathered {
        let mut out = Gathered::default();
        if !self.unavailable.is_empty() { return out; }
        // The files, by their paths from the notes folder.
        let mut files: HashMap<String, PathBuf> = HashMap::new();
        for f in &self.picture_folders {
            for p in files_under(&self.folder_dir(f), 0) {
                if !self.gather_seen.contains(&p)
                    && let Some(k) = key_under(&self.dir, &p)
                {
                    files.insert(k, p);
                }
            }
        }
        if files.is_empty() {
            return out;
        }
        // Who links to which; and notes that name an attachments folder
        // other than by a link, whose files can't follow.
        let mut links: HashMap<String, Vec<usize>> = HashMap::new();
        let mut odd: Vec<String> = Vec::new();
        // The names Obsidian links find other files by: a file that took
        // one in the attachments folder would be found in their place.
        let mut named: HashSet<String> = HashSet::new();
        for (i, n) in self.notes.iter().enumerate() {
            let text = n.markdown();
            let from = self.folder_dir(&n.folder);
            let (mut targets, wikis) = attachment_targets(&text);
            for r in &targets {
                let t = &text[r.clone()];
                if is_relative(t)
                    && let Some(k) = key_under(&self.dir, &from.join(decode_src(t)))
                    && files.contains_key(&k)
                {
                    links.entry(k).or_default().push(i);
                }
            }
            for r in &wikis {
                let t = &text[r.clone()];
                let Some(p) = doc::find_picture(&n.folder, t, true, &self.files) else { continue };
                let k = p.to_lowercase();
                if files.contains_key(&k) {
                    links.entry(k).or_default().push(i);
                } else if self.files.get(&p).is_some() && [format!("{}/{t}", n.folder), t.to_string()].iter().all(|q| self.files.get(q).is_none()) {
                    named.insert(t.rsplit('/').next().unwrap_or(t).to_lowercase());
                }
            }
            // Only names outside real links must stay in place. A code
            // example shouldn't prevent a different picture from moving.
            targets.extend(wikis);
            targets.sort_unstable_by_key(|r| r.start);
            let mut last = 0;
            for r in targets.into_iter().chain(std::iter::once(text.len()..text.len())) {
                if last < r.start {
                    let other = text[last..r.start].to_lowercase();
                    if other.contains("attachments/") {
                        odd.push(decode_src(&other));
                    }
                }
                last = last.max(r.end);
            }
        }
        let mut moved: HashMap<String, (PathBuf, PathBuf)> = HashMap::new();
        let dir = self.dir.join(ATTACHMENTS);
        for (k, from) in &files {
            let name = file_name(from).to_lowercase();
            let Some(notes) = links.get(k).filter(|_| !odd.iter().any(|t| t.contains(&name))) else {
                // Not linked, or linked in a way that can't follow.
                self.gather_seen.insert(from.clone());
                continue;
            };
            // Edits not saved yet: next time.
            if notes.iter().any(|&i| self.notes[i].dirty) || fs::create_dir_all(&dir).is_err() {
                continue;
            }
            let stem = slug(&stem_of(from)).replace(' ', "-");
            let ext = from.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
            let Ok(to) = free_file(&dir, &stem, &ext) else { continue };
            if named.contains(&file_name(&to).to_lowercase()) {
                self.gather_seen.insert(from.clone());
                continue;
            }
            if fs::hard_link(from, &to).is_err() && copy_new(from, &to).is_err() {
                continue;
            }
            moved.insert(k.clone(), (from.clone(), to));
        }
        // The links, note by note; a file stays put where one can't follow.
        let mut held: HashSet<String> = HashSet::new();
        let mut todo: Vec<usize> = moved.keys().flat_map(|k| links[k].iter().copied()).collect();
        todo.sort_unstable();
        todo.dedup();
        for i in todo {
            match self.relink(i, &moved) {
                Ok(true) => out.notes.push(self.notes[i].id),
                Ok(false) => {}
                Err(_) => {
                    for (k, notes) in &links {
                        if notes.contains(&i) {
                            held.insert(k.clone());
                        }
                    }
                }
            }
        }
        for (k, (from, to)) in &moved {
            if held.contains(k) || fs::remove_file(from).is_err() {
                continue;
            }
            out.files += 1;
            out.pictures += usize::from(crate::images::is_image(to));
        }
        // Emptied: gone.
        for f in &self.picture_folders {
            remove_empty_dirs(&self.folder_dir(f));
        }
        let dir = self.dir.clone();
        self.picture_folders.retain(|f| f.split('/').fold(dir.clone(), |d, p| d.join(p)).exists());
        if out.files > 0 {
            self.index_files();
        }
        out
    }

    /// Looks again at the files in the notes folder that are not notes
    /// ([`files`](Self::files)): pictures came, or moved.
    pub fn index_files(&mut self) {
        let mut found = Found::default();
        if walk(&self.dir, "", 0, &mut found).is_ok() {
            self.files = doc::Files::new(found.others);
        }
    }

    /// Note `i`'s links to the files in `moved` (by their keys, from where
    /// to where) rewritten to where they are now, in its file as it is on
    /// disk; the note reread. True when anything changed.
    fn relink(&mut self, i: usize, moved: &HashMap<String, (PathBuf, PathBuf)>) -> io::Result<bool> {
        // Changed in another app since it was read: that text is the one
        // rewritten.
        self.try_refresh(i)?;
        let Some(path) = self.notes[i].path.clone() else { return Ok(false) };
        let text = read_markdown(&path)?;
        let folder = &self.notes[i].folder;
        let from = self.folder_dir(folder);
        // Each target that names a moved file, and what it says now: a
        // link its path from the note, an Obsidian one its path from the
        // notes folder.
        let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
        let (targets, wikis) = attachment_targets(&text);
        for r in targets {
            let t = &text[r.clone()];
            if let Some((_, to)) = is_relative(t)
                .then(|| key_under(&self.dir, &from.join(decode_src(t))))
                .flatten()
                .and_then(|k| moved.get(&k))
            {
                edits.push((r, encode_src(&relative(&from, to))));
            }
        }
        for r in wikis {
            let t = &text[r.clone()];
            if let Some((_, to)) = doc::find_picture(folder, t, true, &self.files).and_then(|p| moved.get(&p.to_lowercase()))
                && let Some(k) = to.strip_prefix(&self.dir).ok().map(|p| p.to_string_lossy().replace('\\', "/"))
                && !k.contains(['[', ']', '|', '#'])
            {
                edits.push((r, k));
            }
        }
        if edits.is_empty() {
            return Ok(false);
        }
        edits.sort_by_key(|(r, _)| r.start);
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for (r, new) in edits {
            if r.start < last {
                continue;
            }
            out.push_str(&text[last..r.start]);
            out.push_str(&new);
            last = r.end;
        }
        out.push_str(&text[last..]);
        write_atomic(&path, &out)?;
        let (fresh, written) = self.notes[i].reread(&path)?;
        self.notes[i] = fresh;
        self.track(i, &written, Origin::Save);
        Ok(true)
    }

    /// Check an outside write before replacing the editor or admitting a
    /// new revision to sync. A failed check leaves the old note in memory.
    fn read_external(&mut self, path: &Path, folder: &str, current: Option<usize>) -> io::Result<(Note, String)> {
        let key = current.and_then(|i| self.notes[i].key).or_else(|| {
            let rel = path.strip_prefix(&self.dir).ok()?.to_str()?.replace('\\', "/");
            self.replica.as_ref()?.key_at_path(&rel)
        });
        let read = match current {
            Some(i) => self.notes[i].reread(path),
            None => Note::load_text(path),
        };
        let (note, text) = read.inspect_err(|e| {
            if key.is_some() && e.kind() == io::ErrorKind::InvalidData {
                self.blocked_edits.insert(path.to_path_buf());
            }
        })?;
        if let Some(entry) = key.and_then(|k| self.replica.as_ref()?.entry(k))
            && Some(entry.hash) != note.disk_hash
            && !key.is_some_and(|k| self.deferred.contains(&k))
        {
            self.protect_external(key, path, folder, &text)?;
        }
        Ok((note, text))
    }

    /// A truncated file can look like a legitimate clear. Keep an exact
    /// local copy of the previous file, including its line endings, before
    /// accepting a large cut. Only a changed file needs its history read.
    fn protect_external(&mut self, key: Option<Key>, path: &Path, folder: &str, text: &str) -> io::Result<()> {
        let (Some(key), Some(r)) = (key, self.replica.as_mut()) else { return Ok(()) };
        let Some(entry) = r.entry(key) else { return Ok(()) };
        if entry.hash == carnet_sync::text_hash(text) { return Ok(()); }
        let (hash, version) = (entry.hash, entry.version.clone());
        let prior = r.text_at(key, &version);
        let result = prior.and_then(|before| {
            if carnet_sync::text_hash(&before) != hash {
                return Err(io::Error::other("The previous version does not match this note's history."));
            }
            self.keep_before_change(folder, path, &before, text, "before external edit")
        });
        match result {
            Ok(saved) => {
                self.external_backup |= saved;
                Ok(())
            }
            Err(e) => {
                self.blocked_edits.insert(path.to_path_buf());
                Err(io::Error::other(format!("Couldn't protect the previous version of {}. {e}", file_name(path))))
            }
        }
    }

    /// Catches up with the folder: a note changed on disk and not here is
    /// reloaded, one deleted there and not edited here goes, and a new
    /// file comes in. Returns whether anything changed. What the app runs
    /// when its window comes back to the front.
    pub fn rescan(&mut self) -> bool {
        let unavailable_before = self.unavailable.clone();
        let folders_before = self.folders.clone();
        self.unavailable.clear();
        self.blocked_edits.clear();
        // Discover incomplete subtrees before deciding whether a known
        // file vanished. A failed directory enumeration is not deletion.
        let mut files = self.note_files(false).unwrap_or_default();
        files.extend(self.recover_drafts());
        let paths_before = self.note_paths();
        // Notes whose files went: one may be back under another name,
        // changed on the way (a rename and an edit from another machine).
        let mut vanished: Vec<(Key, String)> = Vec::new();
        let mut stale: HashSet<u64> = HashSet::new();
        let before = self.notes.len();
        self.notes.retain(|note| {
            let Some(path) = note.path.as_deref().filter(|_| !note.dirty) else { return true };
            if self.incomplete.iter().any(|p| path.starts_with(p)) { return true; }
            match stamp(path) {
                None => {
                    // A folder may itself be offloaded. Failure to stat
                    // it is not evidence that its notes were deleted.
                    if path.try_exists().unwrap_or(true) || crate::disk::has_cloud_placeholder(path) {
                        self.unavailable.push(path.to_path_buf());
                        return true;
                    }
                    if let Some(key) = note.key {
                        vanished.push((key, note.markdown()));
                    }
                    false
                }
                Some(s) => {
                    if Some(s) != note.disk || unavailable_before.contains(&path.to_path_buf()) {
                        stale.insert(note.id);
                    }
                    true
                }
            }
        });
        let mut changed = self.notes.len() != before;
        // The keys notes have, collected once: a folder of 10,000 notes
        // looked at again is not 10,000 times 10,000.
        let mut taken: HashSet<Key> = self.notes.iter().filter_map(|n| n.key).collect();
        for i in 0..self.notes.len() {
            let (note, Some(path)) = (&self.notes[i], self.notes[i].path.as_deref()) else { continue };
            if !stale.contains(&note.id) {
                continue;
            }
            let (path, folder) = (path.to_path_buf(), note.folder.clone());
            match self.read_external(&path, &folder, Some(i)) {
                Ok((fresh, text)) => {
                    self.notes[i] = fresh;
                    self.bring_back(&self.notes[i].folder, &text);
                    self.track_in(i, &text, Origin::OtherApp, &mut taken);
                    changed = true;
                }
                Err(_) => self.unavailable.push(path),
            }
        }
        let pins = self.read_pins();
        {
            // Each note's file looked up by its path, as a file system that
            // ignores case sees it, not compared with every other one's.
            let mut known: HashSet<String> = self.notes.iter().filter_map(|n| n.path.as_deref()).map(path_key).collect();
            for (path, folder) in files {
                if !known.insert(path_key(&path)) || self.skipped.contains(&file_name(&path)) {
                    continue;
                }
                match self.read_external(&path, &folder, None) {
                    Ok((mut note, text)) => {
                        note.pinned = pins.contains(&pin_key(&folder, &path));
                        note.folder = folder;
                        self.notes.push(note);
                        let i = self.notes.len() - 1;
                        if self.known_in(i, &text, &taken).is_none() {
                            self.notes[i].key = take_similar(&mut vanished, &text);
                        }
                        self.bring_back(&self.notes[i].folder, &text);
                        self.track_in(i, &text, Origin::OtherApp, &mut taken);
                        changed = true;
                    }
                    Err(_) => self.unavailable.push(path),
                }
            }
        }
        self.unavailable.sort();
        self.unavailable.dedup();
        changed |= self.retry_remote();
        changed |= self.repair_note_links(&paths_before).unwrap_or(false);
        self.remember_catalog();
        changed || self.folders != folders_before || self.unavailable != unavailable_before
    }

    /// Reloads note `i` from disk when it changed there and has no edits
    /// here. True when it did.
    pub fn refresh(&mut self, i: usize) -> bool {
        self.try_refresh(i).unwrap_or(false)
    }

    /// Opening a cached note can tolerate a read error. Restoring over
    /// the file needs to know that its current contents were readable.
    fn try_refresh(&mut self, i: usize) -> io::Result<bool> {
        let note = &self.notes[i];
        let Some(path) = note.path.clone() else { return Ok(false) };
        if note.dirty {
            return Ok(false);
        }
        if crate::disk::needs_download(&path) {
            return Err(io::Error::other("This note isn't downloaded yet."));
        }
        if let Some(now) = stamp(&path)
            && Some(now) == note.disk && matches!(note.changed_text(&path), Ok(None))
        {
            return Ok(false);
        }
        let (fresh, text) = self.read_external(&path, &note.folder.clone(), Some(i)).inspect_err(|_| {
            if self.blocked_edits.contains(&path) && !self.unavailable.contains(&path) {
                self.unavailable.push(path.clone());
            }
        })?;
        self.notes[i] = fresh;
        self.track(i, &text, Origin::OtherApp);
        Ok(true)
    }

    /// Writes note `i` if it has edits, to the file it already has. With
    /// `rename`, a note whose title was edited here also moves to the file
    /// its title names — the app passes it once the title is no longer
    /// being typed, so a file is not renamed letter by letter.
    pub fn save(&mut self, i: usize, rename: bool) -> io::Result<Saved> {
        let id = self.notes[i].id;
        let result = self.save_to_disk(i, rename);
        if result.is_err() && self.notes[i].dirty {
            // The vault can be full or offline while app data is still
            // writable. Don't wait for a clean shutdown to use it.
            let _ = self.keep_crash_copy(i);
        } else {
            self.retire_draft(id);
        }
        result
    }

    fn save_to_disk(&mut self, i: usize, rename: bool) -> io::Result<Saved> {
        let note = &self.notes[i];
        let move_it = rename && note.needs_rename();
        if !note.dirty && !move_it {
            return Ok(Saved::Clean);
        }
        let current = note.path.clone();
        let paths_before = move_it.then(|| self.note_paths());
        if self.incomplete.iter().any(|p| self.folder_dir(&note.folder).starts_with(p))
            || note.path.as_ref().is_some_and(|p| crate::disk::needs_download(p))
        {
            return Err(io::Error::other("This file or folder isn't available. Download it before saving."));
        }
        // Changed on disk since we read it: merge, or keep both.
        if let Some(p) = &current
            && let Some(theirs) = note.changed_text(p)?
        {
            return self.merge_disk(i, p, &theirs);
        }
        let target = match &current {
            Some(p) if !move_it => p.clone(),
            _ => {
                let folder = note.folder.clone();
                fs::create_dir_all(self.folder_dir(&folder))?;
                self.free_path(&slug(note.display_title()), current.as_deref(), &folder)?
            }
        };
        let text = note.markdown();
        let publish = if current.as_ref() == Some(&target) { rename_retrying } else { publish_new };
        write_made(&target, &text, Some(note.created), publish)?;
        if let Some(old) = &current
            && *old != target
        {
            let _ = fs::remove_file(old);
            mark_own(old);
        }
        let disk = stamp(&target);
        let note = &mut self.notes[i];
        note.path = Some(target);
        note.dirty = false;
        note.disk = disk;
        note.disk_hash = Some(carnet_sync::text_hash(&text));
        let pinned = note.pinned;
        self.track(i, &text, Origin::Save);
        self.pins_after_move(pinned);
        if let Some(before) = paths_before { self.repair_note_links(&before)?; }
        Ok(Saved::Written)
    }

    /// Note `i` has edits, and its file at `path` changed on disk since it
    /// was read: the two become changes from the version the file last
    /// held, merged, and written; the note reloads with both. Without a
    /// version to merge from (no replica, or a file it never saw), both
    /// are kept as before.
    fn merge_disk(&mut self, i: usize, path: &Path, theirs: &str) -> io::Result<Saved> {
        let ours = self.notes[i].markdown();
        self.protect_external(self.notes[i].key, path, &self.notes[i].folder.clone(), theirs)?;
        let (Some(key), Some(replica)) = (self.notes[i].key, self.replica.as_mut()) else {
            return self.keep_both(i);
        };
        // A full disk can prompt many retries. Leave the live replica
        // at its old version until the merged file is in place.
        let mut edits = vec![(ours.as_str(), Origin::Save)];
        if theirs != ours { edits.push((theirs, Origin::OtherApp)); }
        let Ok(Some(staged)) = replica.prepare_merge(key, &edits) else { return self.keep_both(i) };
        write_atomic(path, &staged.text())?;
        staged.commit(replica)?;
        let (fresh, text) = self.notes[i].reread(path)?;
        self.notes[i] = fresh;
        self.track(i, &text, Origin::Save);
        Ok(Saved::Merged)
    }

    /// Every version of note `i`, newest first. Empty without a replica,
    /// or for a note not yet written or read with one.
    pub fn history(&mut self, i: usize) -> Vec<Revision> {
        match (self.notes[i].key, self.replica.as_mut()) {
            (Some(key), Some(r)) => r.history(key),
            _ => Vec::new(),
        }
    }

    /// When note `i`'s history starts: its first version, `None` without
    /// one.
    pub fn first_version(&mut self, i: usize) -> Option<SystemTime> {
        let first = self.history(i).last()?.time;
        Some(epoch_time(first.max(0) as u64).unwrap_or(UNIX_EPOCH))
    }

    /// Note `i`'s text as it was at `version`.
    pub fn text_at(&mut self, i: usize, version: &Version) -> Option<String> {
        let (key, r) = (self.notes[i].key?, self.replica.as_mut()?);
        r.text_at(key, version).ok()
    }

    /// Note `i` becomes what it was at `version`: written to its file
    /// (which keeps its name), reread, and a version of its own, so the
    /// restore can be restored away. Its edits must be saved first; one
    /// made in another app since it was read is taken in first, and stays
    /// in the history.
    pub fn restore_version(&mut self, i: usize, version: &Version) -> io::Result<()> {
        if self.notes[i].dirty {
            return Err(io::Error::other("it has changes that are not saved yet"));
        }
        self.try_refresh(i)?;
        let (Some(key), Some(path)) = (self.notes[i].key, self.notes[i].path.clone()) else {
            return Err(io::Error::other("it has no history yet"));
        };
        let Some(r) = self.replica.as_mut() else {
            return Err(io::Error::other("its history could not be opened"));
        };
        let staged = r.prepare_restore(key, version)?;
        write_atomic(&path, &staged.text())?;
        staged.commit(r)?;
        let (fresh, text) = self.notes[i].reread(&path)?;
        self.notes[i] = fresh;
        self.track(i, &text, Origin::Restore);
        Ok(())
    }

    /// The key the replica has for note `i`'s file holding `text`: by its
    /// path, or by its text at a path gone, and not one of `taken`.
    fn known_in(&self, i: usize, text: &str, taken: &HashSet<Key>) -> Option<Key> {
        let rel = self.notes[i].rel_path()?;
        self.replica
            .as_ref()?
            .key_for(&rel, text, |k| taken.contains(&k), |p| self.dir.join(p).exists())
    }

    /// The file of note `i` holds `text` now, written here or read from
    /// disk: the replica learns it, and the note learns its key.
    fn track(&mut self, i: usize, text: &str, origin: Origin) {
        // A picture of Carnet's it shows that the sweep took: back.
        self.bring_back(&self.notes[i].folder, text);
        let mut taken = self.notes.iter().filter_map(|n| n.key).collect();
        self.track_in(i, text, origin, &mut taken);
        self.remember_catalog();
    }

    /// [`track`](Self::track), with the keys notes already have kept by the
    /// caller: opening 10,000 notes collects them once, not each time.
    fn track_in(&mut self, i: usize, text: &str, origin: Origin, taken: &mut HashSet<Key>) {
        let Some(rel) = self.notes[i].rel_path() else { return };
        let dir = &self.dir;
        let Some(replica) = self.replica.as_mut() else { return };
        let key = match self.notes[i].key {
            Some(k) => k,
            None => replica
                .key_for(&rel, text, |k| taken.contains(&k), |p| dir.join(p).exists())
                .unwrap_or_else(Key::random),
        };
        taken.insert(key);
        self.notes[i].key = Some(key);
        // Replaying an incoming change must compare the local file to
        // its previous version, not record it over the incoming doc first.
        if self.deferred.contains(&key) { return; }
        // A replica that cannot write is behind, not wrong: the files are
        // the truth, and it catches up from them when it next opens.
        let _ = replica.record(key, &rel, text, origin);
        if !self.changed.contains(&key) {
            self.changed.push(key);
        }
    }

    /// Where each note lives here, and the folders: the notes in the list
    /// (their folder, their file's name, pinned), and the ones in the
    /// trash, by where they came from. What the vault doc is kept in step
    /// with (docs/SYNC.md §4).
    ///
    /// A name is the one a note wants, as `vault` has it: a file numbered
    /// here to make room for another of that name ("Plan 2" for "Plan") has
    /// the name it wants, not a new one, or two devices would number each
    /// other's notes without end.
    pub fn layout(&self, vault: &Layout) -> Layout {
        let mut out = Layout::default();
        for n in &self.notes {
            if let (Some(key), Some(path)) = (n.key, n.path.as_deref()) {
                // A save can precede the folder watcher's removal event.
                if !vault.notes.contains_key(&key) && !path.is_file() { continue; }
                let stem = stem_of(path);
                let titled = slug(n.display_title());
                let name = match vault.notes.get(&key) {
                    Some(v) if numbered_as(path, &v.name) => v.name.clone(),
                    // Saved here under a number because another file had the
                    // name its title asks for: it wants that name.
                    _ if numbered_as(path, &titled) => titled,
                    _ => stem,
                };
                out.notes.insert(key, Place { folder: n.folder.clone(), name, pinned: n.pinned, trashed: false });
            }
        }
        if let Some(r) = &self.replica {
            let origins = self.origins();
            for key in r.keys() {
                if out.notes.contains_key(&key) {
                    continue;
                }
                let Some(rest) = r.entry(key).and_then(|e| trashed_file(&self.dir, &e.path)) else {
                    continue;
                };
                let (top, inner) = match rest.split_once('/') {
                    Some((t, i)) => (t.to_string(), Some(i.to_string())),
                    None => (rest.to_string(), None),
                };
                let (from_folder, from_name, was_pinned) = origins.get(&top).map(|(f, n, _, p)| (f.clone(), n.clone(), *p)).unwrap_or_default();
                let place = match inner {
                    // A note trashed alone: back where it was, as it was named.
                    None => {
                        let name = if from_name.is_empty() { top.clone() } else { from_name };
                        Place { folder: from_folder, name: name.strip_suffix(".md").unwrap_or(&name).to_string(), pinned: was_pinned, trashed: true }
                    }
                    // In a folder trashed whole: back inside that folder.
                    Some(inner) => {
                        let leaf = if from_name.is_empty() { top.clone() } else { from_name };
                        let base = if from_folder.is_empty() { leaf } else { format!("{from_folder}/{leaf}") };
                        let (sub, file) = inner.rsplit_once('/').map_or(("", inner.as_str()), |(s, f)| (s, f));
                        let folder = if sub.is_empty() { base } else { format!("{base}/{sub}") };
                        Place { folder, name: file.strip_suffix(".md").unwrap_or(file).to_string(), pinned: false, trashed: true }
                    }
                };
                out.notes.insert(key, place);
            }
        }
        // Each name as the vault may hold it: one another system would
        // read as more than a name goes as one it reads as one.
        for p in out.notes.values_mut() {
            p.folder = plain_folder(&p.folder);
            p.name = plain(&p.name);
        }
        out.folders = self.folders.iter().map(|f| plain_folder(f)).collect();
        out
    }

    /// The vault doc changed (another device's changes came in): kept, and
    /// applied to the files at the next [`reconcile`](Self::reconcile).
    pub fn vault_changed(&mut self) -> io::Result<()> {
        if let Some(r) = &self.replica {
            r.persist_vault()?;
        }
        Ok(())
    }

    /// The vault says `path` holds the file `id` (files.rs). True if
    /// that changed; then it is kept, and sent. The file it held before,
    /// if nothing else holds it now, the server may drop.
    pub fn set_file(&mut self, path: &str, id: &str) -> bool {
        let Some(r) = self.replica.as_ref() else { return false };
        let (changed, unused) = r.vault().put_file(path, id);
        if !changed {
            return false;
        }
        let _ = r.persist_vault();
        self.vault_changed = true;
        self.forgotten.files.extend(unused);
        true
    }

    /// An invite this account made, kept in the vault (docs/SYNC.md §6):
    /// its code, for every device of the account to show again. Kept on
    /// disk at once, and sent.
    pub fn keep_invite(&mut self, code: &InviteCode, made: u64) -> bool {
        self.vault_write(|v| v.keep_invite(code, made))
    }

    /// The invite whose hash is `hash` taken back: its code forgotten.
    pub fn forget_invite(&mut self, hash: &[u8; 32]) -> bool {
        self.vault_write(|v| v.forget_invite(hash))
    }

    /// Every invite's code forgotten (a device removed had them all):
    /// their hashes, to take back on the server.
    pub fn forget_all_invites(&mut self) -> Vec<[u8; 32]> {
        let mut taken = Vec::new();
        self.vault_write(|v| {
            taken = v.forget_all_invites();
            !taken.is_empty()
        });
        taken
    }

    /// The server listed `waiting` as the invites still waiting: the codes
    /// of the others forgotten, when the list says which (used, taken
    /// back), and every one run out, whatever it says.
    pub fn forget_invites_but(&mut self, waiting: &[[u8; 32]], now: u64) -> bool {
        self.vault_write(|v| v.forget_invites_but(waiting, now))
    }

    /// The code of an invite this account made, by its hash, as shown.
    pub fn invite_code(&self, hash: &[u8; 32]) -> Option<String> {
        self.replica.as_ref()?.vault().invite_code(hash).map(|c| c.text())
    }

    fn vault_write(&mut self, write: impl FnOnce(&carnet_sync::NoteDoc) -> bool) -> bool {
        let Some(r) = self.replica.as_ref() else { return false };
        if !write(r.vault()) {
            return false;
        }
        let _ = r.persist_vault();
        self.vault_changed = true;
        true
    }

    /// What sync has to tell the server of things gone, since last asked.
    pub fn take_forgotten(&mut self) -> Forgotten {
        std::mem::take(&mut self.forgotten)
    }

    /// The files the notes show or link to, as paths from the notes folder: every
    /// note's, those in the trash too (put back, they show them again).
    pub fn files_in_use(&self) -> BTreeSet<String> {
        // Unknown contents may name any attachment. Keep them all until
        // the notes are readable, rather than interpreting failure as
        // an empty note and sweeping or deleting somebody's files.
        let all = || self.attachments().into_iter().map(|(rel, _)| rel).collect();
        if !self.unavailable.is_empty() || !self.incomplete.is_empty() || !self.skipped.is_empty() {
            return all();
        }
        let mut used = BTreeSet::new();
        for n in &self.notes {
            used.extend(doc::file_paths(&n.folder, &n.markdown(), &self.files));
        }
        for (_, rel, folder) in self.in_trash() {
            let text = match fs::read_to_string(self.dir.join(&rel)) {
                Ok(text) => text,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return all(),
            };
            used.extend(doc::file_paths(&folder, &text, &self.files));
        }
        used
    }

    /// The titles of the notes in a folder in the trash.
    pub fn trashed_titles(&self, t: &Trashed) -> Vec<String> {
        let mut found = Found::default();
        let _ = walk(&t.path, "", 1, &mut found);
        let mut titles: Vec<String> = found.files.iter().filter_map(|(p, _)| Note::load(p).ok()).map(|n| n.display_title().to_string()).collect();
        titles.sort_by_key(|t| t.to_lowercase());
        titles
    }

    /// The files the notes with these keys show or link to now.
    pub fn shown_by(&self, keys: &[Key]) -> BTreeSet<String> {
        self.notes
            .iter()
            .filter(|n| n.key.is_some_and(|k| keys.contains(&k)))
            .flat_map(|n| doc::file_paths(&n.folder, &n.markdown(), &self.files))
            .collect()
    }

    /// The key the replica has for the file at `rel`.
    fn key_at(&self, rel: &str) -> Option<Key> {
        let r = self.replica.as_ref()?;
        r.keys().into_iter().find(|k| r.entry(*k).is_some_and(|e| e.path == rel))
    }

    fn attachment_snapshot<'a>(&self, notes: impl Iterator<Item = &'a Note>) -> HashMap<String, u64> {
        let mut snapshot = HashMap::new();
        // Bound synchronous work when moving a big album to Deleted.
        let mut remaining = 16 * 1024 * 1024;
        for note in notes {
            for rel in doc::file_paths(&note.folder, &note.markdown(), &self.files) {
                if snapshot.contains_key(&rel) { continue; }
                if let Some(hash) = self.attachment_fingerprint(&rel, &mut remaining) {
                    snapshot.insert(rel, hash);
                }
            }
        }
        snapshot
    }

    fn attachment_fingerprint(&self, rel: &str, remaining: &mut u64) -> Option<u64> {
        if !is_owned(rel) { return None; }
        let path = self.inside(self.dir.join(rel)).ok()?;
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || crate::disk::needs_download(&path) { return None; }
        *remaining = remaining.checked_sub(meta.len())?;
        deletion_fingerprint(&path, meta.len())
    }

    /// Deletes `t` (a note, or a folder of them) from the trash forever,
    /// on every device: its file, its history, its place in the vault
    /// (marked gone), and its room on the server, through sync. The
    /// files still shown when trashed go too if unchanged and unused.
    /// A historical path alone cannot identify today's file.
    pub fn delete_forever(&mut self, t: &Trashed) -> io::Result<()> {
        let files: Vec<PathBuf> = if t.is_folder {
            let mut found = Found::default();
            walk(&t.path, "", 1, &mut found)?;
            found.files.into_iter().map(|(p, _)| p).collect()
        } else {
            vec![t.path.clone()]
        };
        let mut keys = Vec::new();
        let mut shown = BTreeSet::new();
        for path in &files {
            let rel = path.strip_prefix(&self.dir).ok().map(|r| r.to_string_lossy().replace('\\', "/"));
            let key = rel.and_then(|rel| self.key_at(&rel));
            // Where it came from: what its pictures' paths are from.
            let folder = key.and_then(|k| self.replica.as_ref()?.vault().place(k)).map(|p| p.folder).unwrap_or_else(|| {
                let inner = path.parent().and_then(|p| p.strip_prefix(&t.path).ok()).map(|p| p.to_string_lossy().replace('\\', "/"));
                match (t.is_folder, inner) {
                    (true, Some(inner)) => [t.folder.as_str(), t.name.as_str(), inner.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("/"),
                    _ => t.folder.clone(),
                }
            });
            shown.extend(doc::file_paths(&folder, &fs::read_to_string(path).unwrap_or_default(), &self.files));
            if let Some(key) = key {
                keys.push(key);
            }
        }
        if t.is_folder {
            fs::remove_dir_all(&t.path)?;
        } else {
            fs::remove_file(&t.path)?;
        }
        self.note_origin(&t.path, None);
        for key in &keys {
            self.changed.retain(|k| k != key);
            if let Some(r) = self.replica.as_mut() {
                r.forget(*key)?;
                r.vault().set_gone(*key);
            }
        }
        self.forgotten.keys.extend(keys);
        if let Some(snapshot) = self.trashed_attachments.remove(&t.path) {
            let mut remaining = 16 * 1024 * 1024;
            shown.retain(|p| snapshot.get(p).is_some_and(|&hash| self.attachment_fingerprint(p, &mut remaining) == Some(hash)));
            self.drop_files(&shown);
        }
        if let Some(r) = &self.replica {
            r.persist_vault()?;
            self.vault_changed = true;
        }
        Ok(())
    }

    /// An attachment can go only when neither current nor restorable
    /// notes refer to it. Check actual revisions: a compressed snapshot
    /// need not contain literal filenames, and links can be escaped.
    /// None means part of the library could not be read. Call only for
    /// actual deletion candidates, never on a routine scan of every file.
    pub(crate) fn unused_attachments(&mut self, paths: &BTreeSet<String>) -> Option<BTreeSet<String>> {
        if paths.is_empty() { return Some(BTreeSet::new()); }
        if !self.unavailable.is_empty() || !self.incomplete.is_empty() || !self.skipped.is_empty() { return None; }
        let used: HashSet<_> = self.files_in_use().iter().map(|p| p.to_lowercase()).collect();
        let mut left: HashMap<_, Vec<_>> = HashMap::new();
        for path in paths {
            let low = path.to_lowercase();
            if is_owned(path) && !used.contains(&low) { left.entry(low).or_default().push(path.clone()); }
        }
        if left.is_empty() { return Some(BTreeSet::new()); }

        // An older or manually restored trash may contain notes not in
        // the replica. We might not know their original folder.
        let trash = self.dir.join(TRASH);
        if trash.try_exists().ok()? {
            let mut incomplete = Vec::new();
            for f in files_under_checked(&trash, 0, &mut incomplete) {
                if f.extension().is_some_and(|x| x.eq_ignore_ascii_case("md")) {
                    let text = decode_src(&fs::read_to_string(&f).ok()?).to_lowercase();
                    left.retain(|p, _| !text.contains(p.rsplit('/').next().unwrap_or(p)));
                }
            }
            if !incomplete.is_empty() { return None; }
        }

        let r = self.replica.as_mut()?;
        for key in r.keys() {
            if left.is_empty() { break; }
            let folder = r.vault().place(key).map(|p| p.folder).unwrap_or_default();
            let history = r.history(key);
            if history.is_empty() {
                if !r.checked_text(key).ok()?.is_empty() || r.entry(key)?.hash != carnet_sync::text_hash("") { return None; }
                continue;
            }
            for rev in &history {
                let text = if history.len() == 1 { r.checked_text(key).ok()? } else { r.text_at(key, &rev.version).ok()? };
                if !text.contains("](") && !text.contains("[[") { continue; }
                for p in doc::file_paths(&folder, &text, &self.files) {
                    left.remove(&p.to_lowercase());
                }
                // The note may have changed folders. A prior relative
                // path to top-level attachments still protects the file.
                for target in link_targets(&text).into_iter().chain(wiki_targets(&text)) {
                    let path = decode_src(&text[target]).replace('\\', "/").to_lowercase();
                    left.remove(path.trim_start_matches("../"));
                }
                if left.is_empty() { break; }
            }
        }
        Some(left.into_values().flatten().collect())
    }

    /// Of the files at `paths`, Carnet's (in the attachments folder)
    /// that no note shows now, nor any version of one: their files gone,
    /// and dropped in the vault. The user's own are never touched.
    fn drop_files(&mut self, paths: &BTreeSet<String>) {
        let Some(unused) = self.unused_attachments(paths) else { return };
        for p in &unused {
            if let Some(r) = &self.replica
                && r.vault().files().contains_key(p)
            {
                let (_, unused) = r.vault().drop_file(p);
                self.forgotten.files.extend(unused);
            }
            if let Ok(file) = self.inside(self.dir.join(p)) {
                let _ = fs::remove_file(&file);
                mark_own(&file);
            }
        }
    }

    /// Notes another device deleted forever, gone here too: from the
    /// trash, or from the list if they were there unchanged since. One put
    /// back or moved here meanwhile is kept, as a new note of its own; one
    /// with edits not yet saved waits. `(changed, waiting)`.
    fn forget_gone(&mut self, known: &Layout) -> io::Result<(bool, bool)> {
        let Some(r) = self.replica.as_ref() else { return Ok((false, false)) };
        // Only those still here are looked for in the list: the vault
        // keeps every note ever deleted forever.
        let here: HashSet<Key> = self.notes.iter().filter_map(|n| n.key).collect();
        let gone: Vec<Key> = r.vault().gone().into_iter().filter(|k| here.contains(k) || r.entry(*k).is_some()).collect();
        let (mut changed, mut waiting) = (false, false);
        for key in gone {
            if let Some(i) = self.notes.iter().position(|n| n.key == Some(key)) {
                let n = &self.notes[i];
                if n.dirty {
                    waiting = true;
                    continue;
                }
                let untouched = known.notes.get(&key).is_some_and(|b| !b.trashed && b.folder == n.folder && b.pinned == n.pinned && n.path.as_deref().is_some_and(|p| stem_of(p) == b.name || numbered_as(p, &b.name)));
                // A folder-watch event may still be waiting. Compare
                // the bytes before letting the remote deletion win.
                let mut edited = None;
                if let Some(path) = &n.path {
                    if crate::disk::needs_download(path) {
                        waiting = true;
                        continue;
                    }
                    if n.changed_text(path)?.is_some() {
                        edited = Some(n.reread(path)?);
                    }
                }
                let remove = untouched && edited.is_none();
                if remove && let Some(path) = n.path.clone() {
                    remove_if_present(&self.inside(path)?)?;
                }
                if let Some(r) = self.replica.as_mut() {
                    r.forget(key)?;
                }
                if remove {
                    let pinned = self.notes.remove(i).pinned;
                    self.pins_after_move(pinned);
                } else {
                    // Its own note from now on.
                    let text = if let Some((fresh, text)) = edited {
                        self.notes[i] = fresh;
                        text
                    } else {
                        self.notes[i].markdown()
                    };
                    self.notes[i].key = None;
                    self.track(i, &text, Origin::Save);
                }
                changed = true;
            } else if let Some(entry) = self.replica.as_ref().and_then(|r| r.entry(key)) {
                let path = self.inside(self.dir.join(&entry.path))?;
                if crate::disk::needs_download(&path) {
                    waiting = true;
                    continue;
                }
                // This path may now hold a replacement or a file edited
                // while in Deleted. Leave those bytes and their origin.
                let unchanged = match fs::read_to_string(&path) {
                    Ok(text) => carnet_sync::text_hash(&text) == entry.hash,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => true,
                    Err(e) => return Err(e),
                };
                if unchanged {
                    remove_if_present(&path)?;
                    if entry.path.starts_with(".trash/") && entry.path.matches('/').count() == 1 {
                        self.note_origin(&path, None);
                    }
                }
                if let Some(r) = self.replica.as_mut() {
                    r.forget(key)?;
                }
                changed = true;
            } else {
                continue;
            }
            self.changed.retain(|k| *k != key);
            self.forgotten.keys.push(key);
        }
        Ok((changed, waiting))
    }

    /// The replica's folder, where sync keeps what it knows beside it.
    pub fn replica_dir(&self) -> Option<PathBuf> {
        self.replica.as_ref().map(|r| r.dir().to_path_buf())
    }

    pub fn sync_docs(&mut self) -> Option<FolderDocs<'_>> {
        Some(FolderDocs { dir: &self.dir, notes: &self.notes, replica: self.replica.as_mut()? })
    }

    /// Whether the vault doc took changes made here since last asked: what
    /// sync sends.
    pub fn take_vault_changed(&mut self) -> bool {
        std::mem::take(&mut self.vault_changed)
    }

    /// The files and the vault doc brought in step (docs/SYNC.md §4), by
    /// what each changed since the vault was last applied here:
    /// - a note moved, renamed, pinned, trashed or put back here, or a
    ///   folder made or gone, is written to the vault (with `send`: not
    ///   before this device has the account's vault, or a note's place
    ///   here would overwrite its place there);
    /// - one changed on another device is done to the files here;
    /// - both: this device's wins here, and the vault's merge settles it
    ///   between devices.
    ///
    /// A note with edits not yet saved waits, and with it the vault's
    /// version as applied. Returns whether anything changed here.
    pub fn reconcile(&mut self, send: bool) -> io::Result<bool> {
        // Keep incoming changes in the replica until local files can be
        // read and compared; never infer a layout from a partial scan.
        if !self.unavailable.is_empty() { return Ok(false); }
        let Some(vault) = self.vault_layout() else { return Ok(false) };
        let r = self.replica.as_ref().expect("checked");
        // As last applied: most often the vault as it is, not read twice.
        let known = if self.vault_read.as_ref().is_some_and(|(v, _)| v == r.applied()) { vault.clone() } else { Arc::new(r.vault().layout_at(r.applied())) };
        // Deleted forever elsewhere: first, so it isn't put back.
        let (mut changed, mut waiting) = self.forget_gone(&known)?;
        let local = self.layout(&vault);
        let mut wrote = false;

        // Folders made elsewhere, before the notes that go in them.
        for f in vault.folders.difference(&known.folders) {
            if !local.folders.contains(f) && !self.folders.iter().any(|g| same_stem(g, f)) {
                fs::create_dir_all(self.inside(self.folder_dir(f))?)?;
                self.folders.push(f.clone());
                changed = true;
            }
        }
        self.folders.sort_by_key(|f| f.to_lowercase());

        let keys: BTreeSet<Key> = vault.notes.keys().chain(local.notes.keys()).copied().collect();
        for key in keys {
            let (here, there, before) = (local.notes.get(&key), vault.notes.get(&key), known.notes.get(&key));
            if there.is_some() {
                self.from_remote.remove(&key);
            }
            if here == there {
                continue;
            }
            let merged = match (here, there) {
                // New here (or the vault lost it): all of it is this
                // device's to say.
                (Some(h), None) => h.clone(),
                // Not here: as the vault has it.
                (None, Some(t)) => t.clone(),
                // Both: field by field, the ones changed here since the
                // vault was last applied from here, the rest from the
                // vault. Never applied here (new to this device): the
                // vault's, all of it.
                (Some(h), Some(t)) => {
                    let base = before.unwrap_or(h);
                    Place {
                        folder: if h.folder != base.folder { h.folder.clone() } else { t.folder.clone() },
                        name: if h.name != base.name { h.name.clone() } else { t.name.clone() },
                        pinned: if h.pinned != base.pinned { h.pinned } else { t.pinned },
                        trashed: if h.trashed != base.trashed { h.trashed } else { t.trashed },
                    }
                }
                (None, None) => continue,
            };
            // What changed here goes to the vault (only the fields that
            // differ from it are written).
            if here.is_some() && Some(&merged) != there && send && !self.from_remote.contains(&key) {
                wrote |= self.replica.as_ref().is_some_and(|r| r.vault().set_place(key, &merged));
            }
            // What changed elsewhere is done here.
            if Some(&merged) != here {
                match self.apply_place(key, &merged)? {
                    Some(c) => changed |= c,
                    None => waiting = true,
                }
            }
        }

        // Folders gone elsewhere: removed here if nothing is in them.
        for f in known.folders.difference(&vault.folders) {
            if self.folders.iter().any(|g| g == f) && self.folder_is_empty(f) && self.delete_folder(f).is_ok() {
                changed = true;
            }
        }
        // Folders made or gone here, as the vault may hold them.
        if send {
            let here: BTreeSet<String> = self.folders.iter().map(|f| plain_folder(f)).collect();
            let r = self.replica.as_ref().expect("checked");
            for f in here.difference(&known.folders) {
                wrote |= r.vault().set_folder(f, true);
            }
            for f in known.folders.difference(&here) {
                if vault.folders.contains(f) {
                    wrote |= r.vault().set_folder(f, false);
                }
            }
        }

        changed |= self.settle_names()?;
        let r = self.replica.as_mut().expect("checked");
        if wrote {
            r.persist_vault()?;
            self.vault_changed = true;
        }
        if !waiting && r.applied() != &r.vault().version() {
            r.set_applied()?;
        }
        Ok(changed)
    }

    /// The vault's layout, read again only when the vault has changed
    /// since: what sync compares the files with every second is not
    /// 10,000 notes' places read anew each time.
    fn vault_layout(&mut self) -> Option<Arc<Layout>> {
        let vault = self.replica.as_ref()?.vault();
        let now = vault.version();
        match &self.vault_read {
            Some((v, layout)) if *v == now => Some(layout.clone()),
            _ => {
                let layout = Arc::new(vault.layout());
                self.vault_read = Some((now, layout.clone()));
                Some(layout)
            }
        }
    }

    /// Notes that want one name in one folder get it the same way on every
    /// device (docs/SYNC.md §4): by their keys, the first `name.md`, the
    /// next `name 2.md`, and so on. A file is renamed only into a free
    /// place. Two notes in each other's places (a swap) can't both wait:
    /// one steps aside to a spare number, and the other moves in.
    fn settle_names(&mut self) -> io::Result<bool> {
        let before = self.note_paths();
        let mut changed = false;
        for _ in 0..4 {
            if !self.settle_names_once()? {
                break;
            }
            changed = true;
        }
        if changed { self.repair_note_links(&before)?; }
        Ok(changed)
    }

    fn settle_names_once(&mut self) -> io::Result<bool> {
        let Some(vault) = self.vault_layout() else { return Ok(false) };
        let mut groups: HashMap<(String, String), Vec<Key>> = HashMap::new();
        for (key, p) in vault.notes.iter().filter(|(_, p)| !p.trashed) {
            groups.entry((p.folder.to_lowercase(), p.name.to_lowercase())).or_default().push(*key);
        }
        // A number never lands on a name another note wants outright.
        let plain: HashSet<(String, String)> = groups.keys().cloned().collect();
        let mut changed = false;
        // Where each note is in the list, looked up once: renames here
        // leave every note where it is in it.
        let at: HashMap<Key, usize> = self.notes.iter().enumerate().filter_map(|(i, n)| Some((n.key?, i))).collect();
        for ((folder, name), keys) in groups.iter_mut() {
            keys.sort();
            let mut numbers = (2..).filter(|m| !plain.contains(&(folder.clone(), format!("{name} {m}"))));
            let wants: Vec<Option<usize>> = (0..keys.len()).map(|k| if k == 0 { None } else { numbers.next() }).collect();
            for (k, key) in keys.iter().enumerate() {
                let Some(&i) = at.get(key) else { continue };
                let (Some(path), place) = (self.notes[i].path.clone(), &vault.notes[key]) else { continue };
                if self.notes[i].dirty || self.notes[i].folder != place.folder {
                    continue;
                }
                let want = match wants[k] {
                    None => place.name.clone(),
                    Some(m) => format!("{} {m}", place.name),
                };
                if stem_of(&path) == want {
                    continue;
                }
                let dir = self.folder_dir(&place.folder);
                let held = |me: &Self, to: &Path| {
                    (to.exists() && !same_path(to, &path))
                        || me.notes.iter().any(|n| n.path.as_deref().is_some_and(|q| same_path(q, to) && !same_path(q, &path)))
                };
                let mut to = dir.join(format!("{want}.md"));
                if held(self, &to) {
                    // Held by another of this name, itself out of place: step
                    // aside, past every number this name needs.
                    let other = self.notes.iter().find(|n| n.path.as_deref().is_some_and(|q| same_path(q, &to))).and_then(|n| n.key);
                    if !other.is_some_and(|o| keys.contains(&o)) {
                        continue;
                    }
                    let mut n = wants.iter().flatten().max().copied().unwrap_or(1) + 1;
                    loop {
                        to = dir.join(format!("{} {n}.md", place.name));
                        if !held(self, &to) {
                            break;
                        }
                        n += 1;
                    }
                    let past = wants.iter().flatten().max().copied().unwrap_or(1);
                    if stem_of(&path).rsplit_once(' ').and_then(|(_, n)| n.parse::<usize>().ok()).is_some_and(|m| m > past) {
                        continue;
                    }
                }
                let to = self.inside(to)?;
                publish_new(&path, &to)?;
                self.notes[i].renamed_to(to);
                if let (Some(rel), Some(r)) = (self.notes[i].rel_path(), self.replica.as_mut()) {
                    let _ = r.moved(*key, &rel);
                }
                changed = true;
            }
        }
        if changed {
            self.save_pins()?;
        }
        Ok(changed)
    }

    /// A note new here that another device has in the trash: its file goes
    /// straight to the trash, saying where it came from.
    fn arrive_trashed(&mut self, key: Key, place: &Place, text: &str) -> io::Result<()> {
        let bin = self.dir.join(TRASH);
        fs::create_dir_all(&bin)?;
        let mut to = bin.join(format!("{}.md", place.name));
        let mut n = 2;
        while occupied(&to)? {
            to = bin.join(format!("{} {n}.md", place.name));
            n += 1;
        }
        let to = self.inside(to)?;
        write_new_note(&to, text)?;
        self.note_origin(&to, Some((&place.folder, &format!("{}.md", place.name), place.pinned)));
        if let Some(r) = self.replica.as_mut() {
            let _ = r.record(key, &format!("{TRASH}/{}", file_name(&to)), text, Origin::OtherApp);
        }
        Ok(())
    }

    /// Note `key` put where the vault says, as another device left it.
    /// `Some(changed)`, or `None` to wait (it has edits not yet saved).
    fn apply_place(&mut self, key: Key, place: &Place) -> io::Result<Option<bool>> {
        if let Some(i) = self.notes.iter().position(|n| n.key == Some(key)) {
            if self.notes[i].dirty {
                return Ok(None);
            }
            if place.trashed {
                self.trash(i)?;
                return Ok(Some(true));
            }
            let mut changed = false;
            // Its text as it is: written for where it lives (a note that
            // came before its place), or rewritten by the device that
            // moved it, its edit on its way.
            if self.notes[i].folder != place.folder {
                self.place_note(i, &place.folder)?;
                changed = true;
            }
            // Renamed elsewhere (a file numbered here to make room is
            // already as it wants: the numbers are settled after).
            if let Some(path) = self.notes[i].path.clone()
                && stem_of(&path) != place.name
                && !numbered_as(&path, &place.name)
            {
                let to = self.inside(self.free_path(&place.name, Some(&path), &place.folder)?)?;
                if !same_path(&to, &path) {
                    publish_new(&path, &to)?;
                    self.notes[i].renamed_to(to);
                    if let (Some(rel), Some(r)) = (self.notes[i].rel_path(), self.replica.as_mut()) {
                        let _ = r.moved(key, &rel);
                    }
                    changed = true;
                }
            }
            if self.notes[i].pinned != place.pinned {
                self.notes[i].pinned = place.pinned;
                changed = true;
            }
            if changed {
                self.save_pins()?;
            }
            return Ok(Some(changed));
        }
        // In the trash here.
        let trashed_at = self.replica.as_ref().and_then(|r| r.entry(key)).map(|e| e.path.clone()).filter(|p| p.starts_with(&format!("{TRASH}/")));
        if let Some(rel) = trashed_at {
            let from = self.inside(self.dir.join(&rel))?;
            // Put back elsewhere: put back here.
            if !place.trashed && from.exists() {
                let i = self.restore(&from, &format!("{}.md", place.name), &place.folder)?;
                if self.notes[i].pinned != place.pinned {
                    self.notes[i].pinned = place.pinned;
                    self.save_pins()?;
                }
                return Ok(Some(true));
            }
            // Still in the trash, but come from somewhere else as the vault
            // has it (moved or renamed elsewhere before it was trashed):
            // where it goes back to, here too. One trashed alone is
            // re-recorded; one inside a folder trashed whole steps out of
            // it, to be a note in the trash of its own.
            if place.trashed && from.exists() {
                let from = if rel[TRASH.len() + 1..].contains('/') {
                    let bin = self.dir.join(TRASH);
                    let mut to = bin.join(format!("{}.md", place.name));
                    let mut n = 2;
                    while occupied(&to)? {
                        to = bin.join(format!("{} {n}.md", place.name));
                        n += 1;
                    }
                    let to = self.inside(to)?;
                    publish_new(&from, &to)?;
                    if let Some(r) = self.replica.as_mut() {
                        let _ = r.moved(key, &format!("{TRASH}/{}", file_name(&to)));
                    }
                    to
                } else {
                    from
                };
                self.note_origin(&from, Some((&place.folder, &format!("{}.md", place.name), place.pinned)));
                return Ok(Some(true));
            }
        }
        // Not here yet: its text, when it comes, is put by its place.
        Ok(Some(false))
    }

    /// The notes whose files took a new text here since last asked: what
    /// sync sends.
    pub fn take_changed(&mut self) -> Vec<Key> {
        let mut changed = std::mem::take(&mut self.changed);
        // A file can leave after a save but before sync drains the queue.
        if !changed.is_empty() && let Some(docs) = self.sync_docs() {
            let present = docs.file_filter();
            changed.retain(|key| present(*key));
        }
        changed
    }

    /// A replica copy of an unavailable note. The caller must wait for sync
    /// to catch up before presenting it as the connected server's copy.
    pub fn recovery_key(&self, path: &Path) -> Option<Key> {
        if !self.is_unavailable(path) { return None; }
        let rel = path.strip_prefix(&self.dir).ok()?;
        if rel.starts_with(TRASH) { return None; }
        let rel = rel.components().map(|c| c.as_os_str().to_str()).collect::<Option<Vec<_>>>()?.join("/");
        self.replica.as_ref()?.key_at_path(&rel)
    }

    pub fn recovery_copy(&mut self, path: &Path) -> Option<(String, i64)> {
        let key = self.recovery_key(path)?;
        let replica = self.replica.as_mut()?;
        let text = replica.checked_text(key).ok()?;
        if text.is_empty() { return None; }
        Some((text, replica.modified(key)))
    }

    /// Never replace the cloud placeholder: its unread edits may differ.
    /// Keep the copy beside it so relative attachment links still resolve.
    pub fn recover_synced_copy(&mut self, path: &Path) -> io::Result<usize> {
        let (text, _) = self.recovery_copy(path).ok_or_else(|| io::Error::other("No synced copy is available"))?;
        let folder = path.parent().and_then(|p| p.strip_prefix(&self.dir).ok())
            .and_then(Path::to_str).ok_or_else(|| io::Error::other("Unknown note folder"))?.replace('\\', "/");
        if self.is_unavailable(&self.folder_dir(&folder)) {
            return Err(io::Error::other("Download the containing folder first so the recovered copy can be saved"));
        }
        let (title, doc) = doc::from_markdown(&text);
        let title = format!("{} (recovered)", title.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or("Note"));
        let mut copy = Note::new(&title, doc);
        copy.folder = folder;
        let i = self.notes.len();
        self.notes.push(copy);
        // This is a generated copy, rolled back entirely on failure.
        if let Err(e) = self.save_to_disk(i, true) {
            self.notes.remove(i);
            return Err(e);
        }
        Ok(i)
    }

    /// Another device's changes to the note `key` came in (sync took them
    /// into its doc): its file follows. A note with no edits here is
    /// rewritten and reloaded; one with edits has them written beside
    /// the other device's, both kept; a note new here gets a file where
    /// the vault says it lives, or, before the vault has said, one named
    /// for its title at the top of the notes folder, moved there as it is
    /// once it does.
    pub fn remote_changed(&mut self, key: Key) -> io::Result<Remote> {
        let Some(replica) = self.replica.as_mut() else { return Ok(Remote::Same) };
        replica.persist(key)?;
        let retry = !self.deferred.insert(key);
        self.keep_deferred()?;
        if !self.unavailable.is_empty() {
            return Err(io::Error::other("Waiting for the notes folder to be downloaded and accessible"));
        }
        // Tracking the successfully applied text must advance the replica's
        // file version. Keep the on-disk retry until the write succeeds.
        self.deferred.remove(&key);
        let result = self.apply_remote(key, retry);
        if result.is_ok() {
            self.keep_deferred()?;
        } else {
            self.deferred.insert(key);
        }
        result
    }

    fn apply_remote(&mut self, key: Key, retry: bool) -> io::Result<Remote> {
        let Some(replica) = self.replica.as_mut() else { return Ok(Remote::Same) };
        if retry && let Some(rel) = replica.entry(key).map(|e| e.path.clone()) {
            let path = self.dir.join(&rel);
            if within(&self.dir, &path) && replica.recover_merge(key, &rel, || read_markdown(&path))?
                && !self.changed.contains(&key)
            {
                self.changed.push(key);
            }
        }
        let text = replica.checked_text(key)?;
        if text.contains('\0') {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "The incoming note contains binary data."));
        }
        let Some(i) = self.notes.iter().position(|n| n.key == Some(key)) else {
            // A file can move to Deleted before the next folder scan.
            // Its unseen edits must still merge, and a remote clearing
            // must reach this file too or restoring it revives old text.
            if let Some(entry) = replica.entry(key).filter(|e| e.path.starts_with(&format!("{TRASH}/"))) {
                let rel = entry.path.clone();
                let path = self.dir.join(&rel);
                if within(&self.dir, &path) && path.try_exists()? {
                    let before = read_markdown(&path)?;
                    let outside = before != text && entry.hash != carnet_sync::text_hash(&before);
                    let folder = replica.vault().place(key).map(|p| p.folder).unwrap_or_default();
                    let staged = if outside {
                        self.protect_external(Some(key), &path, &folder, &before)?;
                        self.replica.as_mut().unwrap().prepare_merge(key, &[(&before, Origin::OtherApp)])?
                    } else {
                        None
                    };
                    let merged = staged.as_ref().map_or(text, |m| m.text());
                    let write = || if before == merged { Ok(()) } else { write_atomic(&path, &merged) };
                    self.keep_before_sync(&folder, &path, &before, &merged)?;
                    if let Some(r) = self.replica.as_mut() {
                        if let Some(m) = staged { m.publish(r, write)?; } else { write()?; }
                        r.record(key, &rel, &merged, Origin::OtherApp)?;
                    }
                    if outside && !self.changed.contains(&key) {
                        self.changed.push(key);
                    }
                    return Ok(Remote::Same);
                }
            }
            if text.is_empty() {
                return Ok(Remote::Same);
            }
            // Where the vault says it goes; without a word from it yet, at
            // the top, named for its title, until it does.
            let place = replica.vault().place(key);
            if let Some(p) = place.as_ref().filter(|p| p.trashed) {
                return self.arrive_trashed(key, p, &text).map(|_| Remote::Same);
            }
            let (folder, stem) = match &place {
                Some(p) => (p.folder.clone(), p.name.clone()),
                None => {
                    let (title, _) = doc::from_markdown(&text);
                    (String::new(), slug(title.as_deref().filter(|t| !t.trim().is_empty()).unwrap_or("Untitled")))
                }
            };
            if place.is_none() {
                self.from_remote.insert(key);
            }
            fs::create_dir_all(self.inside(self.folder_dir(&folder))?)?;
            if !folder.is_empty() && !self.folders.contains(&folder) {
                self.folders.push(folder.clone());
                self.folders.sort_by_key(|f| f.to_lowercase());
            }
            let path = self.inside(self.free_path(&stem, None, &folder)?)?;
            write_new_note(&path, &text)?;
            self.edited_when(key, &path);
            let (mut note, text) = Note::load_text(&path)?;
            note.key = Some(key);
            note.folder = folder;
            note.pinned = place.as_ref().is_some_and(|p| p.pinned);
            self.notes.push(note);
            let i = self.notes.len() - 1;
            self.track(i, &text, Origin::OtherApp);
            if self.notes[i].pinned {
                self.save_pins()?;
            }
            return Ok(Remote::Created(i));
        };
        let Some(path) = self.notes[i].path.clone() else { return Ok(Remote::Same) };
        let before = match read_markdown(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        // A failed history index write can leave a note with its key
        // but no merge base. Neither local writer can safely be replaced.
        let outside = before.as_ref().is_some_and(|file| file != &text
            && replica.entry(key).is_none_or(|e| e.hash != carnet_sync::text_hash(file)));
        // A pending folder scan may still list a removed file. An empty
        // incoming note has nothing to put there or to merge on its own.
        if before.is_none() && text.is_empty() && !self.notes[i].dirty {
            return Ok(Remote::Same);
        }
        let matches_file = before.as_ref() == Some(&text);
        let before = before.unwrap_or_default();
        let editor = self.notes[i].dirty.then(|| self.notes[i].markdown());
        if editor.is_some() || outside {
            // Both local writers started at the same file version. Wait
            // for the backup and file write before committing their edits.
            let mut edits = Vec::new();
            if outside {
                self.protect_external(Some(key), &path, &self.notes[i].folder.clone(), &before)?;
            }
            if outside && editor.as_ref() != Some(&before) {
                edits.push((before.as_str(), Origin::OtherApp));
            }
            if let Some(words) = &editor {
                edits.push((words.as_str(), Origin::Save));
            }
            let staged = self.replica.as_mut().unwrap().prepare_merge(key, &edits)?
                .ok_or_else(|| io::Error::other("The previous version is missing. Keep a copy of your edits before retrying sync."))?;
            let merged = staged.text();
            for (words, _) in edits {
                self.keep_before_sync(&self.notes[i].folder, &path, words, &merged)?;
            }
            // Once Markdown is published, reload the editor even if
            // installing its history fails. Retrying the original dirty
            // text against a recovered merge would undo the remote edit.
            let mut reload = None;
            let history = staged.publish(self.replica.as_mut().unwrap(), || {
                write_atomic(&path, &merged)?;
                reload = Some(self.notes[i].reread(&path));
                Ok(())
            });
            let written = reload.transpose()?.map(|(fresh, text)| {
                self.reloaded(i, fresh);
                text
            });
            history?;
            self.retire_draft(self.notes[i].id);
            let rel = self.notes[i].rel_path().expect("note has a path");
            self.replica.as_mut().unwrap().record(key, &rel, &merged, Origin::Save)?;
            self.track(i, written.as_deref().unwrap_or(&merged), if editor.is_some() { Origin::Save } else { Origin::OtherApp });
            return Ok(if editor.is_some() { Remote::Merged(i) } else { Remote::Updated(i) });
        }
        if matches_file {
            // A crash can interrupt us between writing Markdown and
            // recording its version. Leaving the old base would replay
            // these same edits again on the next incoming change.
            let rel = self.notes[i].rel_path().expect("note has a path");
            replica.record(key, &rel, &text, Origin::OtherApp)?;
            if self.notes[i].disk_hash == Some(carnet_sync::text_hash(&text)) {
                return Ok(Remote::Same);
            }
        } else {
            self.keep_before_sync(&self.notes[i].folder, &path, &before, &text)?;
            write_atomic(&path, &text)?;
            self.edited_when(key, &path);
        }
        let (fresh, written) = self.notes[i].reread(&path)?;
        self.reloaded(i, fresh);
        self.track(i, &written, Origin::OtherApp);
        Ok(Remote::Updated(i))
    }

    /// A note written as another device left it: its file's modified time
    /// is when it was last edited there, as its history says, not when it
    /// came — what the list and the page say of it, and sort it by. (Never
    /// later than now: another device's clock may be ahead.)
    fn edited_when(&mut self, key: Key, path: &Path) {
        let Some(secs) = self.replica.as_mut().map(|r| r.modified(key)).filter(|s| *s > 0) else { return };
        let Some(t) = epoch_time(secs as u64) else { return };
        let t = t.min(SystemTime::now());
        if let Ok(f) = fs::File::options().write(true).open(path)
            && f.set_modified(t).is_ok()
        {
            // As the app left it: no other app's change to the watch.
            drop(f);
            mark_own(path);
        }
    }

    /// Note `i` reloaded as `fresh` with another device's change: what it
    /// was kept in [`before_remote`](Self::before_remote).
    fn reloaded(&mut self, i: usize, fresh: Note) {
        let was = std::mem::replace(&mut self.notes[i], fresh);
        self.before_remote.entry(was.id).or_insert(was.doc);
    }

    /// A change from another device that empties a note, or takes more
    /// than half of it, is applied: it's a real edit, and every copy must
    /// end the same. But the text from just before goes to the trash as
    /// `… (before sync).md`, and shows in Deleted (docs/SYNC.md §9).
    fn keep_before_sync(&self, folder: &str, path: &Path, before: &str, after: &str) -> io::Result<()> {
        self.keep_before_change(folder, path, before, after, "before sync").map(|_| ())
    }

    fn keep_before_change(&self, folder: &str, path: &Path, before: &str, after: &str, label: &str) -> io::Result<bool> {
        let (was, now) = (before.trim().chars().count(), after.trim().chars().count());
        if was == 0 || now * 2 >= was {
            return Ok(false);
        }
        let bin = self.inside(self.dir.join(TRASH))?;
        fs::create_dir_all(&bin)?;
        let stem = format!("{} ({label})", slug(&stem_of(path)));
        let mut to = bin.join(format!("{stem}.md"));
        let mut n = 2;
        while occupied(&to)? {
            // A failed merge may be retried before the next edit.
            if self.origins().get(&file_name(&to)).is_some_and(|(f, name, _, _)| f == folder && name == &file_name(path))
                && fs::symlink_metadata(&to)?.is_file() && fs::read(&to)? == before.as_bytes() {
                return Ok(false);
            }
            to = bin.join(format!("{stem} {n}.md"));
            n += 1;
        }
        write_staged(&to, spare_stage(&to), publish_new, |file, _| file.write_all(before.as_bytes()))?;
        if fs::read(&to)? != before.as_bytes() {
            return Err(io::Error::other("Couldn't verify the recovery copy in Deleted."));
        }
        self.note_origin(&to, Some((folder, &file_name(path), false)));
        Ok(true)
    }

    fn keep_both(&mut self, i: usize) -> io::Result<Saved> {
        let note = &self.notes[i];
        let (id, pinned) = (note.id, note.pinned);
        let path = note.path.clone().unwrap_or_default();
        let folder = note.folder.clone();
        let copy = self.free_path(&format!("{} (conflict)", stem_of(&path)), None, &folder)?;
        write_new_note(&copy, &note.markdown())?;
        let mut mine = Note::load(&copy)?;
        mine.pinned = false;
        mine.folder = folder.clone();
        match Note::load(&path) {
            Ok(mut fresh) => {
                fresh.pinned = pinned;
                // The same note, reread: it keeps its place.
                fresh.id = id;
                fresh.folder = folder;
                self.notes[i] = fresh;
                self.notes.push(mine);
                Ok(Saved::Conflict(self.notes.len() - 1))
            }
            // Gone from disk: ours is the only copy left, in the new file,
            // and it takes the note's place — no other note's index moves.
            Err(_) => {
                mine.id = id;
                self.notes[i] = mine;
                Ok(Saved::Conflict(i))
            }
        }
    }

    /// Writes every note with edits, except new ones nobody wrote in.
    pub fn save_all(&mut self) -> io::Result<()> {
        let mut first_err = None;
        for i in 0..self.notes.len() {
            if self.notes[i].path.is_none() && self.notes[i].is_blank() {
                continue;
            }
            if let Err(e) = self.save(i, true) {
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    fn retire_draft(&mut self, id: u64) {
        if let Some(copy) = self.crash_copies.remove(&id) {
            let _ = fs::remove_file(copy.path);
        }
    }

    /// Write a new record before retiring the prior one. A second
    /// failure (even another full volume) preserves the last good copy.
    fn keep_crash_copy(&mut self, i: usize) -> io::Result<PathBuf> {
        let note = &self.notes[i];
        if let Some(copy) = self.crash_copies.get(&note.id)
            && copy.rev == note.rev && copy.path.is_file()
        {
            return Ok(copy.path.clone());
        }
        let drafts = self.replica_dir().ok_or(io::ErrorKind::NotFound)?.join("unsaved");
        fs::create_dir_all(&drafts)?;
        let path = drafts.join(format!("{}.json", Key::random()));
        let stem = format!("{} (unsaved)", slug(note.display_title()));
        let record = serde_json::json!({"folder": note.folder, "stem": stem, "text": note.markdown()});
        let mut file = fs::File::create_new(&path)?;
        let mut write = || -> io::Result<()> {
            file.try_lock()?;
            serde_json::to_writer(&mut file, &record)?;
            file.sync_all()
        };
        if let Err(error) = write() {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        let copy = CrashCopy { rev: note.rev, path: path.clone(), _lock: file };
        if let Some(old) = self.crash_copies.insert(note.id, copy) {
            let _ = fs::remove_file(old.path);
        }
        Ok(path)
    }

    /// The last resort on close when app data couldn't take a copy:
    /// try a separate file beside the notes.
    pub fn rescue(&mut self, i: usize) -> io::Result<PathBuf> {
        if let Ok(path) = self.keep_crash_copy(i) { return Ok(path); }
        let note = &self.notes[i];
        let stem = format!("{} (unsaved)", slug(note.display_title()));
        let path = self.free_path(&stem, None, &note.folder)?;
        write_new_note(&path, &note.markdown())?;
        self.retire_draft(note.id);
        Ok(path)
    }

    /// A crash can leave an autosave between writing and renaming it.
    /// A separate copy preserves any newer edits to the original file.
    fn recover_save(&self, path: &Path, folder: &str) -> Option<PathBuf> {
        let name = path.file_name()?.to_str()?;
        let (checksum, stem) = name.strip_prefix(SAVE_PREFIX)?.strip_suffix(".md.tmp")?.split_once('-')?;
        if !carnet_core::name::is_plain_name(stem) || crate::disk::needs_download(path) {
            return None;
        }
        let mut file = fs::File::options().read(true).write(true).open(path).ok()?;
        file.try_lock().ok()?; // Another window may still be saving.
        let mut text = String::new();
        io::Read::read_to_string(&mut file, &mut text).ok()?;
        if checksum != format!("{:016x}", carnet_sync::text_hash(&text)) {
            return None; // Incomplete write. Leave the fragment alone.
        }
        let to = self.free_path(&format!("{stem} (recovered)"), None, folder).ok()?;
        // No replacement even if another process took the name, and no
        // second copy of the bytes needed on a nearly full disk.
        publish_new(path, &to).ok()?;
        Some(to)
    }

    /// A whole offloaded directory cannot take the usual rescue copy.
    /// Bring drafts kept in app data back as separate notes once it can.
    fn recover_drafts(&self) -> Vec<(PathBuf, String)> {
        let mut recovered = Vec::new();
        if !self.unavailable.is_empty() { return recovered; }
        let Some(data) = self.replica_dir() else { return recovered };
        let Ok(entries) = fs::read_dir(data.join("unsaved")) else { return recovered };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") { continue; }
            let Ok(file) = fs::File::options().read(true).write(true).open(&path) else { continue };
            if file.try_lock().is_err() { continue; }
            let Ok(record) = serde_json::from_reader::<_, serde_json::Value>(io::BufReader::new(&file)) else { continue };
            let (Some(folder), Some(stem), Some(text)) = (record["folder"].as_str(), record["stem"].as_str(), record["text"].as_str()) else { continue };
            let Ok(dir) = self.inside(self.folder_dir(folder)) else { continue };
            if fs::create_dir_all(dir).is_err() { continue; }
            let Ok(to) = self.free_path(&slug(stem), None, folder) else { continue };
            if write_new_note(&to, text).is_ok() {
                recovered.push((to, folder.to_string()));
                let _ = fs::remove_file(path);
            }
        }
        recovered
    }

    /// Moves note `i`'s file to `.trash/`, then forgets the note. A failed
    /// move forgets nothing. Returns where the file went.
    pub fn trash(&mut self, i: usize) -> io::Result<Option<PathBuf>> {
        if self.notes[i].path.as_ref().is_some_and(|p| self.is_unavailable(p)) {
            return Err(io::Error::other("Download this note before moving it to Deleted"));
        }
        let mut gone = None;
        if let Some(path) = self.notes[i].path.clone()
            && path.exists()
        {
            let bin = self.dir.join(TRASH);
            fs::create_dir_all(&bin)?;
            let mut to = bin.join(file_name(&path));
            let mut n = 2;
            while occupied(&to)? {
                to = bin.join(format!("{} {n}.md", stem_of(&path)));
                n += 1;
            }
            publish_new(&path, &to)?;
            let photos = self.attachment_snapshot(std::iter::once(&self.notes[i]));
            self.trashed_attachments.insert(to.clone(), photos);
            // Pinned, it comes back pinned.
            self.note_origin(&to, Some((&self.notes[i].folder, &file_name(&path), self.notes[i].pinned)));
            // Kept in the replica at its place in the trash: not a note
            // gone that a new file might be.
            if let (Some(key), Some(r)) = (self.notes[i].key, self.replica.as_mut()) {
                let _ = r.moved(key, &format!("{TRASH}/{}", file_name(&to)));
            }
            gone = Some(to);
        }
        let pinned = self.notes.remove(i).pinned;
        self.pins_after_move(pinned);
        Ok(gone)
    }

    /// Joining an account that has notes already: this device's welcome
    /// note, if nobody has touched it and no other note holds anything
    /// (a new note not yet written in doesn't count), goes, since
    /// the account's own comes with the rest and a second device would
    /// otherwise have two. It simply goes: its file, not to the trash
    /// (nobody wrote in it, so Deleted has nothing to give back), and out
    /// of the replica, so it is never sent. True if it went.
    pub fn drop_welcome(&mut self) -> io::Result<bool> {
        // As this Carnet makes it, or as one before it did.
        let fresh = [welcome().markdown(), welcome_until_0_1_3().markdown()];
        let welcome = |n: &Note| n.folder.is_empty() && fresh.iter().any(|f| untouched_welcome(n, f));
        let Some(i) = self.notes.iter().position(welcome) else { return Ok(false) };
        if self.notes.iter().enumerate().any(|(j, n)| j != i && !(n.is_blank() && n.path.is_none())) {
            return Ok(false);
        }
        let key = self.notes[i].key;
        if let Some(path) = self.notes[i].path.clone() {
            match fs::remove_file(self.inside(path)?) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        let pinned = self.notes.remove(i).pinned;
        if pinned {
            self.save_pins()?;
        }
        if let Some(key) = key {
            self.changed.retain(|k| *k != key);
            if let Some(r) = self.replica.as_mut() {
                r.forget(key)?;
            }
        }
        Ok(true)
    }

    /// Joined an account and caught up with it, this device's welcome
    /// note dropped on the way in ([`drop_welcome`](Store::drop_welcome)):
    /// put back if the account has none of its own (nor one in Deleted,
    /// which was let go on purpose), to sync as any note does, so the
    /// account has one. True if it was put back.
    pub fn welcome_unless_the_account_has_one(&mut self) -> io::Result<bool> {
        if !self.unavailable.is_empty() { return Ok(false); }
        let title = welcome().title;
        let has = self.notes.iter().any(|n| n.title == title) || self.trashed().iter().any(|t| !t.is_folder && t.title == title);
        if has {
            return Ok(false);
        }
        self.notes.push(welcome());
        self.save(self.notes.len() - 1, true)?;
        Ok(true)
    }

    /// The welcome note asked for again (Settings, or Help on a Mac): the
    /// one nobody has touched, wherever it is, if there is one, rather
    /// than a second the same beside it; otherwise a fresh one at the top
    /// level, saved and kept to send as any new note is, under the first
    /// free name ("Welcome to Carnet 2" beside one written in). Untouched,
    /// it is still the welcome [`drop_welcome`](Store::drop_welcome) lets
    /// go of on joining an account with nothing else here. A failed save
    /// leaves nothing behind. Its index.
    pub fn add_welcome(&mut self) -> io::Result<usize> {
        let fresh = welcome().markdown();
        if let Some(i) = self.notes.iter().position(|n| untouched_welcome(n, &fresh)) {
            return Ok(i);
        }
        self.notes.push(welcome());
        let i = self.notes.len() - 1;
        if let Err(e) = self.save_to_disk(i, true) {
            self.notes.pop();
            return Err(e);
        }
        Ok(i)
    }

    /// Brings a trashed file back as a note under its old name (or the
    /// first free one), in the folder it was in. Returns its index.
    pub fn restore(&mut self, from: &Path, name: &str, folder: &str) -> io::Result<usize> {
        // Read before moving anything. A failed read must leave both
        // the deleted file and its original location available to retry.
        let (mut note, text) = Note::load_text(from)?;
        if let Some(rel) = from.strip_prefix(&self.dir).ok().and_then(Path::to_str) {
            note.key = self.replica.as_ref().and_then(|r| r.key_at_path(&rel.replace('\\', "/")))
                .filter(|key| !self.notes.iter().any(|n| n.key == Some(*key)));
        }
        self.protect_external(note.key, from, folder, &text)?;
        let stem = name.strip_suffix(".md").unwrap_or(name);
        fs::create_dir_all(self.inside(self.folder_dir(folder))?)?;
        let to = self.inside(self.free_path(stem, None, folder)?)?;
        publish_new(from, &to)?;
        let pinned = self.origins().get(&file_name(from)).is_some_and(|o| o.3);
        self.trashed_attachments.remove(from);
        self.note_origin(from, None);
        if !folder.is_empty() && !self.folders.iter().any(|f| f == folder) {
            // Its folder went too and is back now, empty but for it.
            self.folders.push(folder.to_string());
            self.folders.sort_by_key(|f| f.to_lowercase());
        }
        note.renamed_to(to);
        note.folder = folder.to_string();
        note.pinned = pinned;
        self.notes.push(note);
        // Prefer its trash key even if it was edited while in Deleted.
        self.track(self.notes.len() - 1, &text, Origin::OtherApp);
        self.pins_after_move(pinned);
        Ok(self.notes.len() - 1)
    }

    /// The note whose file is at `path`, if one is.
    pub fn note_of_file(&self, path: &Path) -> Option<usize> {
        self.notes.iter().position(|n| n.path.as_deref().is_some_and(|p| same_path(p, path)))
    }

    /// Brings in a Markdown file from elsewhere (one dropped on the
    /// window) as a note in `folder`: copied, never moved, under its own
    /// name made plain, or the first one free there, as a `.md`. The
    /// pictures and documents it links to by a path from beside it come
    /// along into the attachments folder, as a paste's do, and its links
    /// follow them; one not there, on the web, or in the notes folder
    /// already (linked to where it is), stays as written. A file that
    /// isn't UTF-8, or is too big to be a note ([`IMPORT_MOST`]), is left
    /// where it is, and said why. Returns the note's index.
    pub fn import_note(&mut self, folder: &str, from: &Path) -> io::Result<usize> {
        let meta = fs::metadata(from)?;
        if !meta.is_file() {
            return Err(io::Error::other("it isn't a file"));
        }
        if meta.len() > IMPORT_MOST {
            return Err(io::Error::other("it's too big to be a note"));
        }
        let text = fs::read_to_string(from).map_err(|e| {
            if e.kind() == io::ErrorKind::InvalidData {
                io::Error::new(e.kind(), "it isn't text Carnet can read (not UTF-8)")
            } else { e }
        })?;
        if text.contains('\0') {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the file contains binary data"));
        }
        let to_dir = self.inside(self.folder_dir(folder))?;
        let text = self.bring_linked(&text, from.parent().unwrap_or(Path::new("")), &to_dir);
        fs::create_dir_all(&to_dir)?;
        let to = self.inside(self.free_path(&plain(&stem_of(from)), None, folder)?)?;
        // Born when the file was, so it sorts by Created as it was made.
        write_made(&to, &text, meta.created().or_else(|_| meta.modified()).ok(), publish_new)?;
        if !folder.is_empty() && !self.folders.iter().any(|f| f == folder) {
            self.folders.push(folder.to_string());
            self.folders.sort_by_key(|f| f.to_lowercase());
        }
        let (mut note, written) = Note::load_text(&to)?;
        note.folder = folder.to_string();
        self.notes.push(note);
        self.track(self.notes.len() - 1, &written, Origin::Import);
        Ok(self.notes.len() - 1)
    }

    /// `text`, a note's from the folder `from`, with the files its links
    /// and Obsidian embeds name by a path from there — files of any kind,
    /// but no other note — copied into the attachments folder (a link to
    /// one that could run asks before it opens, as any does), and the
    /// links rewritten to find them from
    /// `to` (an embed by its path from the notes folder). The same file
    /// named twice is copied once.
    fn bring_linked(&mut self, text: &str, from: &Path, to: &Path) -> String {
        let mut copied: HashMap<String, PathBuf> = HashMap::new();
        // Where a target leads, if to a file worth bringing: brought (or
        // where it is, when the notes folder has it already). A link to
        // another note stays one: that note comes in on its own, or not.
        let mut bring = |t: &str| -> Option<PathBuf> {
            let p = from.join(decode_src(t));
            if !is_relative(t) || on_network(&p) || !p.is_file() || is_markdown(&p) {
                return None;
            }
            if within(&self.dir, &p) {
                return Some(p);
            }
            let k = path_key(&p);
            if let Some(done) = copied.get(&k) {
                return Some(done.clone());
            }
            let done = self.copy_in_file(&p).ok()?;
            copied.insert(k, done.clone());
            Some(done)
        };
        let (links, wikis) = attachment_targets(text);
        let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
        for r in links {
            if let Some(p) = bring(&text[r.clone()]) {
                edits.push((r, encode_src(&relative(to, &p))));
            }
        }
        for r in wikis {
            if let Some(p) = bring(&text[r.clone()])
                && let Some(k) = p.strip_prefix(&self.dir).ok().map(|p| p.to_string_lossy().replace('\\', "/"))
                && !k.contains(['[', ']', '|', '#'])
            {
                edits.push((r, k));
            }
        }
        if !copied.is_empty() {
            self.index_files();
        }
        if edits.is_empty() {
            return text.to_string();
        }
        edits.sort_by_key(|(r, _)| r.start);
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for (r, new) in edits {
            if r.start < last {
                continue;
            }
            out.push_str(&text[last..r.start]);
            out.push_str(&new);
            last = r.end;
        }
        out.push_str(&text[last..]);
        out
    }

    /// Where the things in the trash came from, by their names there: the
    /// folder, the name, when it went, and whether it was pinned (a fifth
    /// column an older trash lacks: not).
    fn origins(&self) -> HashMap<String, (String, String, u64, bool)> {
        self.read_origins().unwrap_or_default()
    }

    fn read_origins(&self) -> io::Result<HashMap<String, (String, String, u64, bool)>> {
        let path = self.dir.join(TRASH).join(ORIGINS);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !crate::disk::has_cloud_placeholder(&path) => String::new(),
            Err(e) => return Err(e),
        };
        Ok(text
            .lines()
            .filter_map(|l| {
                let mut f = l.split('\t');
                let (gone, folder, name, when) = (f.next()?, f.next()?, f.next()?, f.next()?);
                let pinned = f.next() == Some("pinned");
                Some((gone.to_string(), (folder.to_string(), name.to_string(), when.parse().ok()?, pinned)))
            })
            .collect())
    }

    /// Says where `gone` (a path in the trash) came from, or forgets it
    /// once it is back. Kept as well as it can be: a trash that cannot
    /// say where a thing came from puts it back at the top level.
    fn note_origin(&self, gone: &Path, from: Option<(&str, &str, bool)>) {
        let key = file_name(gone);
        // A cloud-only index is not an empty index. Keep it intact if
        // it cannot be read, rather than erasing other notes' origins.
        let Ok(mut all) = self.read_origins() else { return };
        match from {
            Some((folder, name, pinned)) => {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
                // After whatever went in this same millisecond, so the
                // trash still lists the later first: a note deleted and
                // its folder straight after came out either way round.
                // Not past a clock set back, which would date it ahead.
                let latest = all.values().map(|o| o.2).max().unwrap_or(0);
                let now = if latest >= now && latest - now < 1000 { latest + 1 } else { now };
                all.insert(key, (folder.to_string(), name.to_string(), now, pinned));
            }
            None => {
                all.remove(&key);
            }
        }
        let mut lines: Vec<String> = all
            .into_iter()
            .filter(|(k, (f, n, _, _))| ![k, f, n].iter().any(|s| s.contains(['\t', '\n'])))
            .map(|(k, (f, n, w, pinned))| format!("{k}\t{f}\t{n}\t{w}{}", if pinned { "\tpinned" } else { "" }))
            .collect();
        lines.sort();
        let _ = write_atomic(&self.dir.join(TRASH).join(ORIGINS), &lines.join("\n"));
    }

    /// Everything in the trash, the latest gone first.
    pub fn trashed(&self) -> Vec<Trashed> {
        let bin = self.dir.join(TRASH);
        let origins = self.origins();
        let Ok(entries) = fs::read_dir(&bin) else { return Vec::new() };
        let mut out = Vec::new();
        for e in entries.flatten() {
            let path = crate::disk::cloud_original(&e.path()).unwrap_or_else(|| e.path());
            let key = file_name(&path);
            if key.starts_with('.') {
                continue;
            }
            let is_folder = path.is_dir();
            // The pictures the sweep took (store_owned.rs): not a folder
            // of notes, and put back by hand if ever.
            if is_folder && key.eq_ignore_ascii_case(ATTACHMENTS) {
                continue;
            }
            if !is_folder && path.extension().is_none_or(|x| !x.eq_ignore_ascii_case("md")) {
                continue;
            }
            let (folder, name, when) = match origins.get(&key) {
                Some((f, n, w, _)) => (f.clone(), n.clone(), UNIX_EPOCH.checked_add(Duration::from_millis(*w)).unwrap_or(UNIX_EPOCH)),
                None => (String::new(), key.clone(), e.metadata().and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH)),
            };
            let (title, snippet) = if is_folder {
                let mut found = Found::default();
                let _ = walk(&path, "", 0, &mut found);
                let n = found.files.len();
                (name.clone(), format!("Folder · {n} {}", if n == 1 { "note" } else { "notes" }))
            } else {
                match Note::load(&path) {
                    Ok(note) => (note.display_title().to_string(), note.doc.snippet()),
                    Err(e) if crate::disk::is_offloaded(&e) || crate::disk::has_cloud_placeholder(&path) => (stem_of(Path::new(&name)), "Not downloaded · Open to download".to_string()),
                    Err(_) => continue,
                }
            };
            out.push(Trashed { path, folder, name, title, snippet, is_folder, when });
        }
        out.sort_by_key(|t| std::cmp::Reverse(t.when));
        out
    }

    /// Puts one thing from the trash back where it came from — a folder
    /// under the first name free there. A note comes back as a note;
    /// returns its index.
    pub fn restore_trashed(&mut self, t: &Trashed) -> io::Result<Option<usize>> {
        if !t.is_folder {
            return self.restore(&t.path, &t.name, &t.folder).map(Some);
        }
        let join = |name: &str| if t.folder.is_empty() { name.to_string() } else { format!("{}/{name}", t.folder) };
        let mut to = join(&t.name);
        let mut n = 2;
        while self.folder_dir(&to).exists() {
            to = join(&format!("{} {n}", t.name));
            n += 1;
        }
        self.restore_folder(&t.path, &to)?;
        Ok(None)
    }

    /// The move is already on disk. Reporting it as failed would lose
    /// its Undo and leave the editor pointing at a removed note.
    fn pins_after_move(&mut self, pinned: bool) {
        if pinned || self.pins_unsaved {
            let _ = self.save_pins();
        }
    }

    pub fn save_pins(&mut self) -> io::Result<()> {
        let result = self.write_pins();
        self.pins_unsaved = result.is_err();
        result
    }

    fn write_pins(&self) -> io::Result<()> {
        // Do not replace a temporarily unavailable pin list with only
        // the subset of notes this device could read.
        let path = self.dir.join(PINS);
        let previous = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !crate::disk::has_cloud_placeholder(&path) => String::new(),
            Err(e) => return Err(e),
        };
        let mut names: BTreeSet<String> = self
            .notes
            .iter()
            .filter(|n| n.pinned)
            .filter_map(|n| n.path.as_deref().map(|p| pin_key(&n.folder, p)))
            .collect();
        let unavailable: HashSet<String> = self.unavailable.iter().filter_map(|p| p.strip_prefix(&self.dir).ok()).map(|p| p.to_string_lossy().replace('\\', "/").to_lowercase()).collect();
        names.extend(previous.lines().map(str::trim).filter(|p| unavailable.contains(&p.to_lowercase())).map(str::to_string));
        write_atomic(&self.dir.join(PINS), &names.into_iter().collect::<Vec<_>>().join("\n"))
    }

    /// `name.md`, or `name 2.md`, ... in `folder` — the first not taken by
    /// another file.
    fn free_path(&self, stem: &str, mine: Option<&Path>, folder: &str) -> io::Result<PathBuf> {
        let dir = self.folder_dir(folder);
        let mut n = 1;
        loop {
            let name = if n == 1 {
                format!("{stem}.md")
            } else {
                format!("{stem} {n}.md")
            };
            let p = dir.join(&name);
            let taken_by_other = |q: &Path| mine.is_none_or(|m| !same_path(m, q));
            let used_in_memory = self.notes.iter().any(|note| {
                note.path
                    .as_deref()
                    .is_some_and(|q| same_path(q, &p) && taken_by_other(q))
            });
            let occupied = occupied(&p)?;
            if !used_in_memory && (!occupied || !taken_by_other(&p)) {
                return Ok(p);
            }
            n += 1;
        }
    }
}

/// A file's modified time and length, `None` when it is not there.
fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let m = fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string()
}

pub fn stem_of(p: &Path) -> String {
    p.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string()
}

/// File names compare the way the file systems people use do: without
/// case, in every script (`Äpfel` and `äpfel` are one file on NTFS/APFS).
fn same_stem(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The folder pictures pasted or dropped into notes are kept in, at the
/// top of the notes folder.
pub const ATTACHMENTS: &str = "attachments";

/// A `src` that is a path relative to the note.
fn is_relative(src: &str) -> bool {
    !(src.contains("://") || src.starts_with("data:") || Path::new(src).is_absolute())
}

/// `%20` and friends back to their characters, as a link written by
/// another editor may have them.
pub fn decode_src(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        // Two hex digits after the `%`, checked as bytes first: slicing
        // the string at a byte inside a character would panic.
        let hex = |x: u8| (x as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| src.to_string())
}

#[cfg(test)]
#[test]
fn percent_escapes_decode_and_odd_ones_stay() {
    assert_eq!(decode_src("My%20Pictures/a.png"), "My Pictures/a.png");
    assert_eq!(decode_src("a%😀.png"), "a%😀.png", "no panic inside a character");
    assert_eq!(decode_src("100%"), "100%");
    assert_eq!(decode_src("%e2%82%ac"), "€");
}

/// What [`Store::gather_pictures`] did.
#[derive(Debug, Default, PartialEq)]
pub struct Gathered {
    /// Files moved into the attachments folder, and how many of them are
    /// pictures.
    pub files: usize,
    pub pictures: usize,
    /// The notes whose links follow them there, by id.
    pub notes: Vec<u64>,
}

/// A path's parts, `..` and `.` worked out as written: never past its
/// root (`/..` is `/`), as the system works them out.
fn path_parts(p: &Path) -> Vec<String> {
    use std::path::Component;
    let mut v: Vec<String> = Vec::new();
    let mut root = 0;
    for c in p.components() {
        match c {
            Component::ParentDir => {
                if v.len() > root {
                    v.pop();
                }
            }
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir => {
                v.push(c.as_os_str().to_string_lossy().into_owned());
                root = v.len();
            }
            c => v.push(c.as_os_str().to_string_lossy().into_owned()),
        }
    }
    v
}

/// Whether `p` is the folder `dir` or in it, `..` worked out as written:
/// [`key_under`]'s question, `dir` itself counted.
fn within(dir: &Path, p: &Path) -> bool {
    let (d, q) = (path_parts(dir), path_parts(p));
    q.len() >= d.len() && d.iter().zip(&q).all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// A name as the vault may hold it (docs/SYNC.md §4): as it is, if it's
/// one name on every system ([`is_plain_name`](carnet_core::name::is_plain_name));
/// else made so as a title is ([`slug`]). A file a Mac lets be named
/// `a:b` is `a-b` to the other devices, which would read `a:b` as a
/// drive, and then here too, renamed so as a note renamed elsewhere is.
fn plain(name: &str) -> String {
    if carnet_core::name::is_plain_name(name) { name.to_string() } else { slug(name) }
}

/// A folder as the vault may hold it: each of its parts [`plain`].
fn plain_folder(folder: &str) -> String {
    if folder.is_empty() {
        return String::new();
    }
    folder.split('/').map(plain).collect::<Vec<_>>().join("/")
}

/// Whether a picture's `src` is a web address (or the picture itself, as
/// `data:`): not a file.
pub fn is_web(src: &str) -> bool {
    src.starts_with("http://") || src.starts_with("https://") || src.starts_with("data:")
}

/// Whether a path a note's text names is on another computer: a share
/// (`\\host\share\…`, `//host/…`, and `\\?\…`, `\\.\…` with them), or a
/// folder the system mounts from the network once looked in (`/net/…`,
/// `/Network/…`). Never looked at: on Windows, looking alone hands that
/// computer the user's login, and the window waits on it.
pub fn on_network(p: &Path) -> bool {
    let s = p.to_string_lossy();
    let b = s.as_bytes();
    if b.len() >= 2 && matches!(b[0], b'/' | b'\\') && matches!(b[1], b'/' | b'\\') {
        return true;
    }
    let parts = path_parts(p);
    parts.len() >= 2 && matches!(parts[0].as_str(), "/" | "\\") && ["net", "Network"].iter().any(|n| parts[1].eq_ignore_ascii_case(n))
}

/// A path under the notes folder `dir` as a key: its parts from there,
/// joined with `/`, lowercased (one file, as a file system that ignores
/// case sees it). `None` for one outside it.
fn key_under(dir: &Path, p: &Path) -> Option<String> {
    let (d, q) = (path_parts(dir), path_parts(p));
    if q.len() <= d.len() || !d.iter().zip(&q).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
        return None;
    }
    Some(q[d.len()..].join("/").to_lowercase())
}

/// The files in `dir` and under it, at most a few folders deep; hidden
/// ones (`.DS_Store`) and the ones being written left out.
fn files_under(dir: &Path, depth: usize) -> Vec<PathBuf> {
    files_under_checked(dir, depth, &mut Vec::new())
}

fn files_under_checked(dir: &Path, depth: usize, incomplete: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => { incomplete.push(dir.to_path_buf()); return Vec::new(); }
    };
    let mut out = Vec::new();
    for entry in entries {
        let e = match entry {
            Ok(e) => e,
            Err(_) => { incomplete.push(dir.to_path_buf()); continue; }
        };
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(path) = crate::disk::cloud_original(&e.path()) {
            incomplete.push(path.clone());
            out.push(path);
            continue;
        }
        if name.starts_with('.') || name.ends_with(".tmp-carnet") {
            continue;
        }
        match e.file_type() {
            Ok(t) if t.is_dir() => {
                if depth < 4 {
                    out.extend(files_under_checked(&e.path(), depth + 1, incomplete));
                }
            }
            Ok(t) if t.is_file() => out.push(e.path()),
            Err(_) => incomplete.push(e.path()),
            _ => {}
        }
    }
    out
}

/// Removes `dir` and the folders in it, as far as they are empty; one with
/// anything in it stays, and so does `dir` then. The Finder's `.DS_Store`
/// (how it showed the folder) is not anything: it goes with its folder.
fn remove_empty_dirs(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                remove_empty_dirs(&e.path());
            }
        }
    }
    let only_finder = fs::read_dir(dir).is_ok_and(|es| es.flatten().all(|e| e.file_name() == ".DS_Store"));
    if only_finder {
        let _ = fs::remove_file(dir.join(".DS_Store"));
    }
    let _ = fs::remove_dir(dir);
}

/// Import and attachment gathering must agree on which references are
/// real links. Positions are in the original Markdown, in bytes.
fn attachment_targets(text: &str) -> (Vec<std::ops::Range<usize>>, Vec<std::ops::Range<usize>>) {
    let (mut links, mut wikis) = (Vec::new(), Vec::new());
    carnet_core::navigation::visit_link_text(text, |offset, part| {
        let absolute = |r: std::ops::Range<usize>| offset + r.start..offset + r.end;
        links.extend(link_targets(part).into_iter().map(absolute));
        wikis.extend(wiki_targets(part).into_iter().map(absolute));
    });
    (links, wikis)
}

/// Where each link's and picture's target is in Markdown text: `](…)`,
/// `](<…>)`, and an HTML `src="…"`. The byte ranges of the targets alone,
/// in order.
fn link_targets(md: &str) -> Vec<std::ops::Range<usize>> {
    let b = md.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(at) = md[i..].find("](") {
        let start = i + at + 2;
        if b.get(start) == Some(&b'<') {
            let Some(len) = md[start + 1..].find(['>', '\n']) else { break };
            let end = start + 1 + len;
            if b[end] == b'>' && len > 0 {
                out.push(start + 1..end);
            }
            i = end;
            continue;
        }
        // Up to the `)` that closes it, parentheses inside kept in pairs.
        let mut depth = 0;
        let mut end = start;
        while end < b.len() {
            match b[end] {
                b'(' => depth += 1,
                b')' if depth == 0 => break,
                b')' => depth -= 1,
                b'\n' => break,
                _ => {}
            }
            end += 1;
        }
        if b.get(end) == Some(&b')') {
            // A title after it: `(src "title")`.
            let t = &md[start..end];
            let t = t.find(" \"").or_else(|| t.find(" '")).map_or(t, |s| &t[..s]).trim_end();
            if !t.is_empty() {
                out.push(start..start + t.len());
            }
        }
        i = end.max(start);
    }
    for q in ["src=\"", "src='"] {
        let close = q.as_bytes()[4] as char;
        let mut i = 0;
        while let Some(at) = md[i..].find(q) {
            let start = i + at + q.len();
            let Some(len) = md[start..].find([close, '\n', '>']) else { break };
            if md[start + len..].starts_with(close) && len > 0 {
                out.push(start..start + len);
            }
            i = start + len;
        }
    }
    out.sort_by_key(|r| r.start);
    out
}

/// Where each Obsidian link's and embed's target is: `[[target]]`,
/// `![[target|300]]`, on one line. The byte ranges of the targets alone,
/// spaces around them left out, in order.
fn wiki_targets(md: &str) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(at) = md[i..].find("[[") {
        let start = i + at + 2;
        let Some(len) = md[start..].find(['|', ']', '[', '\n']) else { break };
        let end = start + len;
        let line = &md[end..md[end..].find('\n').map_or(md.len(), |n| end + n)];
        if (line.starts_with('|') && line.contains("]]")) || line.starts_with("]]") {
            let t = &md[start..end];
            let lead = t.len() - t.trim_start().len();
            if !t.trim().is_empty() {
                out.push(start + lead..start + lead + t.trim().len());
            }
        }
        i = end;
    }
    out
}

/// A path as a link's target: a space, a parenthesis or an angle bracket
/// written as its `%` escape, so the link reads the same with or without
/// `<…>` around it.
fn encode_src(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            ' ' => out.push_str("%20"),
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '"' => out.push_str("%22"),
            '\'' => out.push_str("%27"),
            c => out.push(c),
        }
    }
    out
}

/// The path from directory `from` to `to`, `/`-separated, worked out from
/// the paths as written (both under the notes folder).
fn relative(from: &Path, to: &Path) -> String {
    let (a, b) = (path_parts(from), path_parts(to));
    let common = a
        .iter()
        .zip(&b)
        .take_while(|(x, y)| x.eq_ignore_ascii_case(y))
        .count();
    let mut out: Vec<String> = vec!["..".to_string(); a.len() - common];
    out.extend(b[common..].iter().cloned());
    out.join("/")
}

/// A dangling symlink or offloaded file still owns its name.
fn occupied(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(crate::disk::has_cloud_placeholder(path)),
        Err(e) => Err(e),
    }
}

/// `stem.ext`, or `stem-2.ext`, ... — the first name not taken in `dir`.
/// With no `ext`, `stem`, `stem-2`, ...
fn free_file(dir: &Path, stem: &str, ext: &str) -> io::Result<PathBuf> {
    let dot = if ext.is_empty() { "" } else { "." };
    let mut n = 1;
    loop {
        let name = if n == 1 {
            format!("{stem}{dot}{ext}")
        } else {
            format!("{stem}-{n}{dot}{ext}")
        };
        let p = dir.join(name);
        if !occupied(&p)? {
            return Ok(p);
        }
        n += 1;
    }
}

/// Now, as `2026-10-07-140322` (UTC): a name that sorts by time.
fn timestamp() -> String {
    wall_clock(jiff::Timestamp::now(), &jiff::tz::TimeZone::system())
}

/// `at` as the clock in `tz` says it, "2026-10-13-143626": a pasted
/// picture's name says when it was pasted as the clock on the wall did,
/// not as Greenwich's.
fn wall_clock(at: jiff::Timestamp, tz: &jiff::tz::TimeZone) -> String {
    at.to_zoned(tz.clone()).strftime("%Y-%m-%d-%H%M%S").to_string()
}

/// A new attachment. Mark downloads on the very file that will be
/// published, even if an earlier interrupted save took the usual name.
pub(crate) fn write_attachment(path: &Path, bytes: &[u8], mark: impl FnOnce(&Path)) -> io::Result<()> {
    write_staged(path, spare_stage(path), publish_new, |f, tmp| {
        f.write_all(bytes)?;
        mark(tmp);
        Ok(())
    })
}

/// A new name can be taken at any point during a save or restore.
/// Never fall back to a check followed by a replacing rename.
fn publish_new(from: &Path, to: &Path) -> io::Result<()> {
    rename_with_retry(from, to, |from, to| {
        match crate::disk::rename_new(from, to) {
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                fs::hard_link(from, to)?;
                fs::remove_file(from)
            }
            result => result,
        }
    })
}

/// Copy only into our staging file. A concurrent import may have claimed
/// the final name while we were still copying a large attachment.
fn copy_new(from: &Path, to: &Path) -> io::Result<()> {
    write_staged(to, spare_stage(to), publish_new, |_, tmp| {
        fs::copy(from, tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut mode = fs::metadata(tmp)?.permissions();
            if mode.mode() & 0o111 != 0 {
                mode.set_mode(mode.mode() & !0o111);
                fs::set_permissions(tmp, mode)?;
            }
        }
        Ok(())
    })
}

/// The files the app wrote, renamed or removed itself, each as it left
/// it (its modified time and length, or gone): what the folder's watch
/// (watch.rs) leaves out, so a save, or a note come from another device,
/// is not taken for another app's change. Keyed as [`same_path`] keys.
static OWN: std::sync::Mutex<Option<Stamps>> = std::sync::Mutex::new(None);

/// Files by their [`path_key`], each as it was left: [`stamp`]ed.
type Stamps = HashMap<String, Option<(SystemTime, u64)>>;

/// The file at `path` is as the app left it: written, renamed, removed.
pub(crate) fn mark_own(path: &Path) {
    let mut own = OWN.lock().unwrap_or_else(|e| e.into_inner());
    let own = own.get_or_insert_with(HashMap::new);
    // Never more than a big folder's worth: the oldest are no use.
    if own.len() > 100_000 {
        own.clear();
    }
    own.insert(path_key(path), stamp(path));
}

/// Whether the file at `path` is still as the app left it: a change the
/// system says it had is the app's own.
pub fn is_own(path: &Path) -> bool {
    let own = OWN.lock().unwrap_or_else(|e| e.into_inner());
    own.as_ref().and_then(|o| o.get(&path_key(path))).is_some_and(|s| *s == stamp(path))
}

/// One file, as a file system that ignores case sees it.
fn same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

/// A path as [`same_path`] compares it: what a set of paths is keyed by.
fn path_key(p: &Path) -> String {
    let key = p.to_string_lossy().to_lowercase();
    // Windows takes `/` as `\`, and says `\`: a picture sync wrote at
    // `attachments/x.png` is the one the system names `attachments\x.png`.
    if cfg!(windows) { key.replace('/', "\\") } else { key }
}

/// How `.pinned` names a note: its path under the notes folder.
fn pin_key(folder: &str, path: &Path) -> String {
    let name = file_name(path);
    if folder.is_empty() {
        name.to_lowercase()
    } else {
        format!("{folder}/{name}").to_lowercase()
    }
}

/// What a walk of the notes folder found.
#[derive(Default)]
struct Found {
    interrupted: Vec<(PathBuf, String)>,
    incomplete: Vec<PathBuf>,
    /// Every note file, with the folder it is in.
    files: Vec<(PathBuf, String)>,
    /// The folders that are folders of notes.
    folders: Vec<String>,
    /// Folders of pictures other than the attachments folder: an export's
    /// `Attachments`, at any depth.
    pictures: Vec<String>,
    /// Every other file, by its path from where the walk began.
    others: Vec<String>,
}

/// Collects the notes and the folders under `dir`, at most eight deep.
/// A folder with no note in or under it, but other files (pictures, a
/// PDF), is not a folder of notes: an export's `Attachments`, an editor's
/// `images`. One named for the attachments folder is never one, at any
/// depth, unless notes are in it. Returns whether `dir` has notes in or
/// under it, and whether it has other files.
fn walk(dir: &Path, rel: &str, depth: usize, found: &mut Found) -> io::Result<(bool, bool)> {
    let entries = fs::read_dir(dir)?;
    let (mut notes, mut other) = (false, false);
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let name = file_name(&path);
        if let Some(original) = crate::disk::cloud_original(&path) {
            if is_markdown(&original) { found.files.push((original, rel.to_string())); notes = true; }
            else { found.incomplete.push(original); }
            continue;
        }
        if name.starts_with('.') {
            if name.starts_with(SAVE_PREFIX) && name.ends_with(".md.tmp")
                && entry.file_type().is_ok_and(|t| t.is_file())
            {
                found.interrupted.push((path, rel.to_string()));
            }
            continue;
        }
        // The type the folder's listing gives, with no look at the file
        // itself (10,000 of them add up): a link's, where it leads.
        let is_dir = match entry.file_type() {
            Ok(t) if !t.is_symlink() => t.is_dir(),
            _ => match fs::metadata(&path) {
                Ok(m) => m.is_dir(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(_) => { found.incomplete.push(path); continue; }
            },
        };
        if is_dir {
            let pictures = name.eq_ignore_ascii_case(ATTACHMENTS);
            // Pictures, not notes: the attachments folder; and one that
            // differs from it in case only, where case counts, is an
            // export's, its pictures to be gathered.
            if depth == 0 && pictures {
                for f in files_under_checked(&path, 0, &mut found.incomplete) {
                    if let Ok(r) = f.strip_prefix(dir) {
                        found.others.push(r.to_string_lossy().replace('\\', "/"));
                    }
                }
                if name != ATTACHMENTS && !same_dir(&path, &dir.join(ATTACHMENTS)) {
                    found.pictures.push(name);
                }
                other = true;
                continue;
            }
            if depth >= 8 {
                continue;
            }
            let sub = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let at = found.folders.len();
            found.folders.push(sub.clone());
            let (has_notes, has_other) = match walk(&path, &sub, depth + 1, found) {
                Ok(v) => v,
                Err(_) => {
                    found.incomplete.push(path);
                    continue;
                }
            };
            if !has_notes && (has_other || pictures) {
                // Not a folder of notes, and nor is anything in it.
                found.folders.truncate(at);
                if pictures {
                    found.pictures.push(sub);
                }
            }
            notes |= has_notes;
            other |= has_other;
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            found.files.push((path, rel.to_string()));
            notes = true;
        } else {
            found.others.push(if rel.is_empty() { name } else { format!("{rel}/{name}") });
            other = true;
        }
    }
    Ok((notes, other))
}

/// Whether two paths are one folder: where the file system ignores case,
/// `Attachments` is `attachments`.
fn same_dir(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(a), fs::metadata(b)) {
            (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        same_path(a, b)
    }
}

/// `Title 3.md` is still the file for "Title": a collision suffix is not a
/// rename.
fn numbered_as(p: &Path, wanted: &str) -> bool {
    let stem = stem_of(p);
    stem.rsplit_once(' ').is_some_and(|(base, n)| {
        same_stem(base, wanted) && n.parse::<u32>().is_ok_and(|n| n >= 2)
    })
}

/// A file name for a title (in carnet-core, so the web viewer names a
/// note as the desktop does).
pub use carnet_core::name::slug;

/// A rename that rides out the moment another program (a sync client, an
/// indexer, a virus scanner) holds the file open, as Windows makes it fail.
fn rename_retrying(from: &Path, to: &Path) -> io::Result<()> {
    rename_with_retry(from, to, |from, to| fs::rename(from, to))
}

fn rename_with_retry(from: &Path, to: &Path, rename: impl Fn(&Path, &Path) -> io::Result<()>) -> io::Result<()> {
    let mut tries = 0;
    loop {
        match rename(from, to) {
            Ok(()) => {
                mark_own(from);
                mark_own(to);
                return Ok(());
            }
            Err(e) if tries < 6 && !matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists | io::ErrorKind::Unsupported) => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(40 * tries));
            }
            Err(e) => return Err(e),
        }
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => mark_own(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    write_made(path, text, None, rename_retrying)
}

/// A free name is only a suggestion. Someone else may save a note
/// there while an import, recovery or sync is writing its staged copy.
fn write_new_note(path: &Path, text: &str) -> io::Result<()> {
    write_made(path, text, None, publish_new)
}

const SAVE_PREFIX: &str = ".carnet-save-";

/// [`write_atomic`], the file born at `made` (by default when the one it
/// replaces was) where the system lets that be set: a save is a new file
/// taking the old one's place, which would be born anew at every save.
fn write_made(path: &Path, text: &str, made: Option<SystemTime>, publish: fn(&Path, &Path) -> io::Result<()>) -> io::Result<()> {
    // Never publish a note that the next open would have to quarantine.
    if is_markdown(path) && text.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Remove the binary data before saving this note."));
    }
    // Only local notes and imports are recoverable. The generic writer
    // also handles metadata and replica material that must stay private.
    let recoverable = made.is_some() && is_markdown(path);
    let tmp = if recoverable {
        let hash = carnet_sync::text_hash(text);
        let stem = slug(&stem_of(path).chars().take(48).collect::<String>());
        path.with_file_name(format!("{SAVE_PREFIX}{hash:016x}-{stem}.md.tmp"))
    } else {
        path.with_extension("md.tmp")
    };
    let made = made.or_else(|| fs::metadata(path).and_then(|m| m.created()).ok());
    write_staged(path, tmp, publish, |f, _| {
        if recoverable {
            // On volumes without advisory locks, recovery skips the file.
            if let Err(fs::TryLockError::WouldBlock) = f.try_lock() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
        }
        f.write_all(text.as_bytes())?;
        if let Some(t) = made.filter(|t| *t > UNIX_EPOCH) {
            keep_created(f, t);
        }
        Ok(())
    })
}

fn spare_stage(path: &Path) -> PathBuf {
    path.with_file_name(format!(".{}-{}.tmp-carnet", std::process::id(), doc::new_id()))
}

fn write_staged(
    path: &Path,
    mut tmp: PathBuf,
    publish: fn(&Path, &Path) -> io::Result<()>,
    write: impl FnOnce(&mut fs::File, &Path) -> io::Result<()>,
) -> io::Result<()> {
    // Never truncate a previous crash's only copy or another writer's file.
    let mut f = match fs::File::create_new(&tmp) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tmp.is_file() => {
            tmp = spare_stage(path);
            fs::File::create_new(&tmp)?
        }
        result => result?,
    };
    let result = (|| {
        write(&mut f, &tmp)?;
        // On disk before it takes the old file's place: a power cut leaves
        // the old version or the new one, never an empty file.
        f.sync_all()?;
        publish(&tmp, path)
    })();
    result.inspect_err(|_| {
        // This attempt owns its staging file. Release its space even
        // when write_all or sync_all failed before reaching the rename.
        let _ = fs::remove_file(&tmp);
    })
}

/// Sets a file's birth time, where the system has one that can be set.
fn keep_created(f: &fs::File, t: SystemTime) {
    #[cfg(target_os = "macos")]
    use std::os::macos::fs::FileTimesExt;
    #[cfg(windows)]
    use std::os::windows::fs::FileTimesExt;
    #[cfg(any(target_os = "macos", windows))]
    let _ = f.set_times(fs::FileTimes::new().set_created(t));
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = (f, t);
}

/// `secs` since 1970 as a time, when it is one a day can be said of: past
/// the year 9999 (a server's mistake, or a server's harm) it is none,
/// where adding it to 1970 would overflow and stop the app.
pub fn epoch_time(secs: u64) -> Option<SystemTime> {
    const LAST: u64 = 253_402_300_799;
    (secs <= LAST).then(|| UNIX_EPOCH + Duration::from_secs(secs))
}

/// Whether a file a note links to could run a program as it opens: one
/// of the kinds that run, install or lead elsewhere
/// ([`doc::could_run`]), or, on a Mac or Linux, one the system would run
/// for its mode (a script with no kind, marked as a program). Its link
/// asks before it opens; any other opens in its own app.
pub fn could_run(path: &Path) -> bool {
    doc::could_run(&file_name(path)) || runs_by_mode(path)
}

#[cfg(unix)]
fn runs_by_mode(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runs_by_mode(_: &Path) -> bool {
    false
}

/// Opens a file in the notes folder in the system's own app for it. One
/// with no kind (a `README`) has none: on a Mac it opens in the text
/// editor (`open -t`), where `open` alone would find no app, or run it
/// in Terminal were it a program; Windows asks which app (it runs nothing
/// by a name without a kind); Linux's opener reads what's in it, and
/// opens text as text.
#[cfg(test)]
pub fn open_file(path: &Path) -> io::Result<()> {
    open_url(&path.to_string_lossy())
}

/// Opens a file in the notes folder in the system's own app for it.
#[cfg(not(test))]
pub fn open_file(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if path.extension().is_none() {
        std::process::Command::new("open").arg("-t").arg(path).spawn()?;
        return Ok(());
    }
    open_url(&path.to_string_lossy())
}

/// A file system's error in plain words: what went wrong, without the
/// system's number for it.
pub fn plain_error(e: &io::Error) -> String {
    if crate::disk::is_offloaded(e) {
        return "it isn't downloaded; download it in Finder and try again".to_string();
    }
    match e.kind() {
        io::ErrorKind::NotFound => "it isn't there any more".to_string(),
        io::ErrorKind::PermissionDenied => "Carnet isn't allowed to change it".to_string(),
        io::ErrorKind::DirectoryNotEmpty => "there are still files in it".to_string(),
        io::ErrorKind::AlreadyExists => "something of that name is there already".to_string(),
        io::ErrorKind::StorageFull => "the disk is full".to_string(),
        io::ErrorKind::ReadOnlyFilesystem => "the disk can't be written to".to_string(),
        _ => {
            let s = e.to_string();
            match s.find(" (os error") {
                Some(at) => s[..at].to_string(),
                None => s,
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// What a test had the system open, in order: nothing is opened.
    pub static OPENED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Opens a web or mail address in the system's own app for it.
#[cfg(test)]
pub fn open_url(url: &str) -> io::Result<()> {
    OPENED.with_borrow_mut(|o| o.push(url.to_string()));
    Ok(())
}

/// Opens a web or mail address, or a file, in the system's own app for
/// it: kui's `open_external`, the platform's own opener with no shell
/// between.
#[cfg(not(test))]
pub fn open_url(url: &str) -> io::Result<()> {
    kui_native::open_external(url).map_err(io::Error::other)
}

/// Opens the OS file manager on `path`: a file selected in its folder, or a
/// folder itself (kui's `show_in_folder`). Linux file managers have no
/// common "select this file", so there it opens the folder.
#[cfg(not(test))]
pub fn reveal(path: &Path) -> io::Result<()> {
    kui_native::show_in_folder(&path.to_string_lossy()).map_err(io::Error::other)
}

#[cfg(test)]
thread_local! {
    /// What a test had the file manager show, in order: nothing is shown.
    pub static REVEALED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Shows `path` in its folder: in a test, kept in [`REVEALED`].
#[cfg(test)]
pub fn reveal(path: &Path) -> io::Result<()> {
    REVEALED.with_borrow_mut(|r| r.push(path.to_path_buf()));
    Ok(())
}

/// `p` written whole, as this system writes a path: its own separators
/// (a note's link joined to its folder keeps the link's `/`), and each
/// `.` and `..` read, so it names the file from the top of its disk
/// (`C:\Users\me\Documents\Carnet\attachments\plan.pdf`).
pub fn native_path(p: &Path) -> PathBuf {
    path_parts(p).iter().collect()
}

/// `n` is the welcome note as [`welcome`] makes it (`fresh`, its
/// Markdown), saved, and nobody has written in it since.
fn untouched_welcome(n: &Note, fresh: &str) -> bool {
    !n.dirty && n.path.is_some() && n.markdown() == fresh
}

/// The welcome note (carnet-core's, the web's too), its shortcuts as this
/// platform writes them (⌘B on a Mac).
fn welcome() -> Note {
    use carnet_core::welcome;
    Note::new(welcome::TITLE, welcome::doc(|s| crate::keys::label(crate::keys::welcome_spec(s))))
}

/// The welcome note as Carnet 0.1.3 and before made it: one untouched is
/// still this device's own to let go as it joins an account.
fn welcome_until_0_1_3() -> Note {
    use crate::keys;
    let k = keys::label;
    let item = |style, indent, done, text: &str| {
        Block::new(Kind::Item {
            style,
            indent,
            done,
            num: 0,
            text: text.into(),
        })
    };
    let cells = |rows: &[&[&str]]| {
        Table::from_cells(
            rows.iter()
                .map(|r| r.iter().map(|c| c.to_string()).collect())
                .collect(),
        )
    };
    let doc = Doc::new(vec![
            Block::text(
                "Carnet is a plain notes app: every note is a Markdown file in your Documents folder. \
                 It does two things properly: lists and tables.",
            ),
            Block::new(Kind::Heading {
                level: 2,
                text: "Type to make blocks".into(),
            }),
            item(ListStyle::Todo, 0, true, "Start a line with \"- \" for a bullet, \"1. \" for numbers, \"[] \" for a checklist"),
            item(ListStyle::Todo, 0, false, "\"# \" makes a heading, \"---\" a divider, \"/table\" and Enter a table"),
            item(ListStyle::Todo, 0, false, "Enter continues a list; Enter on an empty item steps out of it"),
            item(ListStyle::Todo, 1, false, "Tab indents an item, Shift+Tab brings it back"),
            Block::new(Kind::Heading {
                level: 2,
                text: "Tables that stay put".into(),
            }),
            Block::new(Kind::Table(cells(&[
                &["Key", "In a cell"],
                &["Tab / Shift+Tab", "next / previous cell"],
                &["Enter", "cell below; a new row at the end"],
                &["Enter in an empty last row", "leave the table"],
                &["Toolbar", "add or remove rows and columns, sort by the column you're in"],
            ]))),
            Block::text("Columns keep their width while you type, so the grid never jumps."),
            Block::new(Kind::Divider),
            // The shortcuts as this platform writes them (⌘B on a Mac).
            Block::text(format!(
                "The arrows walk from block to block and through tables; {} and {} go to the \
                 top and the bottom. Shift+arrows, or a drag, select across blocks; Esc selects \
                 the block you are in. {} copies Markdown, and {} undoes anything.",
                k(keys::TOP),
                k(keys::BOTTOM),
                k("mod+c"),
                k(keys::UNDO)
            )),
            Block::text(format!(
                "Type / on an empty line for every kind of block. Select some words and press {} \
                 for bold, {} for italic, {} to highlight, {} for a link; the toolbar colours \
                 them. The page shows them styled, and the file keeps them as Markdown, so it \
                 reads the same anywhere.",
                k(keys::BOLD),
                k(keys::ITALIC),
                k(keys::HIGHLIGHT),
                k(keys::LINK)
            )),
            Block::text(format!(
                "Paste a screenshot with {}, or drop a picture on the page: it is kept in the \
                 attachments folder beside your notes. {} opens the settings: colours, fonts, \
                 text size, density, where your notes live, and every shortcut.",
                k(keys::PASTE),
                k(keys::SETTINGS)
            )),
            Block::text(format!(
                "Drag a note onto a folder to move it there, or right-click it. {} makes a note, \
                 {} a folder, and {} searches.",
                k(keys::NEW_NOTE),
                k(keys::NEW_FOLDER),
                k(keys::SEARCH)
            )),
        ]);
    Note::new("Welcome to Carnet", doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integrity_external_truncation_keeps_exact_previous_file_before_sync() {
        for open in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("notes");
            fs::create_dir_all(dir.join("Work")).unwrap();
            let path = dir.join("Work/Trip.md");
            let original = "\u{feff}# Trip\r\n\r\n[Receipt](../attachments/train.pdf)\r\n";
            fs::write(&path, original).unwrap();
            let mut s = Store::open(dir.clone()).unwrap();
            let key = s.notes[0].key.unwrap();
            s.take_changed();
            fs::write(&path, "").unwrap();
            if open {
                assert!(s.rescan());
            } else {
                drop(s);
                s = Store::open(dir.clone()).unwrap();
            }
            assert_eq!(s.take_changed(), [key], "an intentional clear is still a valid external edit");
            assert_eq!(s.replica.as_mut().unwrap().text(key), "");
            assert_eq!(s.notes.len(), 1);
            assert_eq!(s.trashed().len(), 1);
            let t = s.trashed().pop().unwrap();
            assert_eq!(t.folder, "Work");
            assert_eq!(fs::read_to_string(&t.path).unwrap(), original);
            assert_eq!(fs::read_to_string(&path).unwrap(), "");
            drop(s);
            assert_eq!(Store::open(dir).unwrap().trashed().len(), 1);
        }
    }

    #[test]
    fn integrity_failed_local_recovery_copy_holds_back_external_cut_until_retry() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("Trip.md");
        let original = "# Trip\n\nA very important set of notes.\n";
        fs::write(&path, original).unwrap();
        let mut s = Store::open(dir.clone()).unwrap();
        let key = s.notes[0].key.unwrap();
        s.take_changed();
        fs::write(dir.join(TRASH), "blocked").unwrap();
        fs::write(&path, "# Trip").unwrap();
        assert!(!s.refresh(0));
        s.rescan();
        assert_eq!(s.replica.as_mut().unwrap().text(key), original);
        assert!(s.take_changed().is_empty());
        assert_eq!(s.notes[0].markdown(), original);
        fs::remove_file(dir.join(TRASH)).unwrap();
        assert!(s.rescan());
        assert_eq!(s.take_changed(), [key]);
        assert_eq!(s.replica.as_mut().unwrap().text(key), "# Trip");
        assert_eq!(s.trashed().len(), 1);
    }

    #[test]
    fn integrity_local_binary_text_cannot_replace_a_readable_note() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("Trip.md");
        let original = "# Trip\n\nHealthy note.\n";
        fs::write(&path, original).unwrap();
        let mut s = Store::open(dir).unwrap();
        s.take_changed();
        s.notes[0].doc.push(Block::text("pasted\0data"));
        s.notes[0].touch();
        assert!(s.save(0, false).is_err());
        assert!(s.notes[0].dirty);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(s.take_changed().is_empty());
    }

    #[test]
    fn integrity_binary_replacement_can_share_a_timestamp_and_length() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("Trip.md");
        let original = "# Trip\n\nKeep these words.\n";
        fs::write(&path, original).unwrap();
        let mut s = Store::open(dir).unwrap();
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        s.take_changed();
        fs::write(&path, vec![0; original.len()]).unwrap();
        fs::File::options().write(true).open(&path).unwrap().set_modified(before).unwrap();
        assert!(!s.refresh(0));
        assert!(s.blocked_edits.contains(&path) && s.is_unavailable(&path));
        assert!(s.take_changed().is_empty());
        fs::write(&path, "# Trip\n\nNew plans.\n").unwrap();
        s.rescan();
        assert!(!s.is_unavailable(&path));
        assert!(s.notes[0].markdown().contains("New plans."));
    }

    #[test]
    fn integrity_unseen_truncation_during_sync_is_protected_and_retried_once() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("Trip.md");
        let original = "# Trip\n\nLeave at six. Bring a map.\n";
        fs::write(&path, original).unwrap();
        let mut s = Store::open(dir.clone()).unwrap();
        let key = s.notes[0].key.unwrap();
        s.take_changed();
        s.replica.as_mut().unwrap().doc(&key.to_string()).record(&format!("{original}\nBuy tickets.\n"), Origin::Save);
        fs::write(&path, "").unwrap();
        let blocked = path.with_extension("md.tmp");
        fs::create_dir(&blocked).unwrap();
        assert!(s.remote_changed(key).is_err());
        assert!(s.take_changed().is_empty());
        assert!(s.deferred.contains(&key));
        fs::remove_dir(&blocked).unwrap();
        s.remote_changed(key).unwrap();
        assert_eq!(s.trashed().len(), 1);
        assert_eq!(fs::read_to_string(&s.trashed()[0].path).unwrap(), original);
        assert!(fs::read_to_string(&path).unwrap().contains("Buy tickets."));
    }

    #[test]
    fn integrity_binary_replacement_cannot_join_a_note_or_overwrite_a_dirty_edit() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("Trip.md");
        let original = "# Trip\n\nKeep these words.\n";
        fs::write(&path, original).unwrap();
        let mut s = Store::open(dir.clone()).unwrap();
        let key = s.notes[0].key.unwrap();
        s.take_changed();
        fs::write(&path, [0; 8192]).unwrap();
        s.rescan();
        assert_eq!(s.replica.as_mut().unwrap().text(key), original);
        assert!(s.take_changed().is_empty());
        assert!(s.is_unavailable(&path));
        s.notes[0].doc.push(Block::text("new edit"));
        s.notes[0].touch();
        assert!(s.save(0, true).is_err());
        assert!(s.notes[0].dirty);
        assert_eq!(fs::read(&path).unwrap(), vec![0; 8192]);
        fs::write(&path, original).unwrap();
        s.save(0, true).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("new edit"));
    }

    #[test]
    fn interrupted_save_on_full_disk_frees_only_its_own_partial_write() {
        let dir = temp_dir("interrupted-full");
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("Trip.md");
        let tmp = target.with_extension("md.tmp");
        fs::write(&target, "Original").unwrap();
        fs::write(&tmp, "Previous interrupted save").unwrap();
        let failure = write_staged(&target, tmp.clone(), rename_retrying, |file, _| {
            file.write_all(b"Partial")?;
            Err(io::ErrorKind::StorageFull.into())
        });
        assert_eq!(failure.unwrap_err().kind(), io::ErrorKind::StorageFull);
        assert_eq!(fs::read_to_string(&target).unwrap(), "Original");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        write_atomic(&target, "Retried").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "Retried");
        assert_eq!(fs::read_to_string(&tmp).unwrap(), "Previous interrupted save");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_save_recovers_only_complete_idle_notes_once() {
        let dir = temp_dir("interrupted-save");
        let folder = dir.join("Work");
        fs::create_dir_all(&folder).unwrap();
        let stage = |name: &str, text: &str| {
            folder.join(format!(".carnet-save-{:016x}-{name}.md.tmp", carnet_sync::text_hash(text)))
        };
        let draft = "# Trip\n\nNew words";
        let pending = stage("Trip", draft);
        let partial = stage("Partial", "Never finished");
        let active = stage("Active", "Still writing");
        fs::write(folder.join("Trip.md"), "Original").unwrap();
        fs::write(folder.join("Trip (recovered).md"), "Other recovery").unwrap();
        fs::write(&pending, draft).unwrap();
        fs::write(&partial, "Never").unwrap();
        fs::write(&active, "Still writing").unwrap();
        let writer = fs::File::options().write(true).open(&active).unwrap();
        writer.try_lock().unwrap();
        for _ in 0..2 {
            let store = Store::open_with(dir.clone(), None).unwrap();
            assert_eq!(store.notes.len(), 3);
            assert_eq!(fs::read_to_string(folder.join("Trip.md")).unwrap(), "Original");
            assert_eq!(fs::read_to_string(folder.join("Trip (recovered).md")).unwrap(), "Other recovery");
            assert_eq!(fs::read_to_string(folder.join("Trip (recovered) 2.md")).unwrap(), draft);
            assert!(partial.exists() && active.exists() && !pending.exists());
        }
        drop(writer);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dangling_links_reserve_note_and_attachment_names() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_with(dir.path().to_owned(), None).unwrap();
        let files = dir.path().join(ATTACHMENTS);
        fs::create_dir_all(&files).unwrap();
        for link in [dir.path().join("Trip.md"), files.join("Trip.pdf")] {
            std::os::unix::fs::symlink("missing", link).unwrap();
        }
        assert_eq!(store.free_path("Trip", None, "").unwrap(), dir.path().join("Trip 2.md"));
        let from = dir.path().join("Trip.pdf");
        fs::write(&from, "itinerary").unwrap();
        assert_eq!(store.copy_in_file(&from).unwrap(), files.join("Trip-2.pdf"));
        assert!(!files.join("missing").exists());
        assert!(files.join("Trip.pdf").is_symlink());
    }

    #[test]
    fn competing_move_and_attachment_copy_preserve_both_files() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("Résumé.pdf");
        let target = dir.path().join("Travel.pdf");
        fs::write(&source, "first").unwrap();
        fs::write(&target, "second").unwrap();
        for operation in [copy_new, publish_new] {
            assert_eq!(operation(&source, &target).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read_to_string(&source).unwrap(), "first");
            assert_eq!(fs::read_to_string(&target).unwrap(), "second");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn recovery_cannot_overwrite_another_writers_new_note() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_with(dir.path().to_owned(), None).unwrap();
        let target = store.free_path("Trip (unsaved)", None, "").unwrap();
        fs::write(&target, "From a second window").unwrap();
        assert_eq!(write_new_note(&target, "Draft").unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&target).unwrap(), "From a second window");
    }

    #[test]
    fn interrupted_save_never_truncates_an_existing_sidecar() {
        let dir = temp_dir("interrupted-legacy");
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("Trip.md");
        let sidecar = target.with_extension("md.tmp");
        fs::write(&sidecar, "Unpublished words").unwrap();
        write_made(&target, "A later edit", Some(SystemTime::now()), publish_new).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "A later edit");
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), "Unpublished words");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_autosave_survives_a_crash_before_teardown() {
        let dir = temp_dir("autosave-crash");
        let mut store = Store::open(dir.clone()).unwrap();
        let original = store.notes[0].path.clone().unwrap();
        let before = fs::read_to_string(&original).unwrap();
        store.incomplete.push(dir.clone());
        for line in ["First line", "More before the crash"] {
            store.notes[0].doc.push(Block::text(line));
            store.notes[0].touch();
            assert!(store.save(0, false).is_err());
        }
        assert!(store.recover_drafts().is_empty(), "a live editor still owns its draft");
        drop(store); // No save_all or rescue on a crash.
        let store = Store::open(dir.clone()).unwrap();
        assert_eq!(fs::read_to_string(&original).unwrap(), before);
        assert_eq!(store.notes.len(), 2);
        assert!(store.notes.iter().any(|n| n.markdown().contains("More before the crash")));
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(dir.with_extension("replica")).unwrap();
    }

    #[test]
    fn a_successful_retry_retires_the_crash_copy() {
        let dir = temp_dir("autosave-retry");
        let mut store = Store::open(dir.clone()).unwrap();
        store.notes[0].doc.push(Block::text("Only once"));
        store.notes[0].touch();
        store.incomplete.push(dir.clone());
        assert!(store.save(0, false).is_err());
        store.incomplete.clear();
        store.save(0, false).unwrap();
        drop(store);
        let store = Store::open(dir.clone()).unwrap();
        assert_eq!(store.notes.len(), 1);
        assert!(store.notes[0].markdown().contains("Only once"));
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(dir.with_extension("replica")).unwrap();
    }

    #[test]
    fn unavailable_vault_keeps_unsaved_edits_outside_documents_until_recovery() {
        let dir = temp_dir("cloud-unsaved");
        let mut store = Store::open(dir.clone()).unwrap();
        let original = store.notes[0].path.clone().unwrap();
        let before = fs::read_to_string(&original).unwrap();
        store.notes[0].doc.push(Block::text("Unsaved during offloading"));
        store.notes[0].touch();
        let moved = dir.with_extension("away");
        fs::rename(&dir, &moved).unwrap();
        store.rescan();
        assert!(store.save_all().is_err());
        let rescue = store.rescue(0).unwrap();
        assert!(rescue.starts_with(dir.with_extension("replica")));
        drop(store);
        let mut store = Store::open(dir.clone()).unwrap();
        assert!(rescue.exists(), "kept while the vault is still unavailable");
        fs::rename(&moved, &dir).unwrap();
        assert!(store.rescan());
        assert_eq!(fs::read_to_string(original).unwrap(), before);
        assert!(store.notes.iter().any(|n| n.markdown().contains("Unsaved during offloading")));
        assert!(!rescue.exists());
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(dir.with_extension("replica")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn synced_recovery_keeps_the_unread_original_and_uses_a_separate_identity() {
        let dir = temp_dir("synced-recovery");
        let folder = dir.join("Nested");
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("Cloud.md");
        fs::write(&path, "# Cloud\n\nSynced text\n\n![Photo](attachments/photo.png)\n").unwrap();
        let mut store = Store::open(dir.clone()).unwrap();
        let key = store.notes[0].key.unwrap();
        // An unreadable placeholder stands in for a file with unseen edits.
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(folder.join("not-local"), &path).unwrap();
        store.rescan();
        // Incoming sync can advance the replica while writing the original
        // waits for iCloud. Recovery must use that new text, not the last file.
        store.replica.as_mut().unwrap().absorb_as(key, "# Cloud\n\nSynced text updated remotely\n\n![Photo](attachments/photo.png)\n", Origin::OtherApp).unwrap();
        assert!(store.remote_changed(key).is_err());
        let expected = store.replica.as_mut().unwrap().text(key);
        let modified = store.replica.as_mut().unwrap().modified(key);
        assert_eq!(store.recovery_copy(&path), Some((expected, modified)));
        let i = store.recover_synced_copy(&path).unwrap();
        assert_eq!(store.notes[i].title, "Cloud (recovered)");
        assert_eq!(store.notes[i].folder, "Nested");
        assert_ne!(store.notes[i].key, Some(key));
        assert!(store.notes[i].markdown().contains("Synced text updated remotely"));
        assert!(store.notes[i].markdown().contains("attachments/photo.png"));
        assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
        let first = store.notes[i].path.clone().unwrap();
        let j = store.recover_synced_copy(&path).unwrap();
        assert_ne!(store.notes[j].path.as_ref(), Some(&first), "repeated recovery must not overwrite an earlier copy");
        assert!(store.recovery_copy(&first).is_none(), "available notes aren't offered recovery");
        let before = store.notes.len();
        store.incomplete.push(folder.clone());
        store.unavailable.push(folder);
        assert!(store.recover_synced_copy(&path).is_err());
        assert_eq!(store.notes.len(), before, "failed recovery adds no phantom note");
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(dir.with_extension("replica")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_catalog_survives_restart_and_clears_after_download() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("cloud-catalog");
        let sub = dir.join("Cloud");
        let file = sub.join("filename.md");
        fs::create_dir_all(&sub).unwrap();
        fs::write(&file, "# Remember this title\n\nContents\n").unwrap();
        let mut store = Store::open(dir.clone()).unwrap();
        assert_eq!(store.notes.len(), 1);
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o0)).unwrap();
        assert!(store.rescan());
        assert_eq!(store.notes.len(), 1, "offloading doesn't delete an open note");
        assert!(store.take_forgotten().is_empty());
        drop(store);
        let reopened = Store::open(dir.clone());
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
        let mut store = reopened.unwrap();
        assert!(store.notes.is_empty());
        assert!(store.unavailable_entries().contains(&(file, "Remember this title".into())));
        assert!(store.rescan());
        assert_eq!(store.notes.len(), 1);
        assert!(store.unavailable_entries().is_empty());
        assert_eq!(store.notes[0].title, "Remember this title");
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(dir.with_extension("replica")).unwrap();
    }

    #[test]
    fn missing_vault_on_upgrade_uses_existing_replica_paths() {
        let dir = temp_dir("cloud-root-upgrade");
        fs::create_dir_all(dir.join("Nested")).unwrap();
        let note = dir.join("Nested/Field notes.md");
        fs::write(&note, "# Notebook\n\nOriginal text\n").unwrap();
        drop(Store::open(dir.clone()).unwrap());
        let replica = dir.with_extension("replica");
        fs::remove_file(replica.join("catalog.json")).unwrap();
        let moved = dir.with_extension("away");
        fs::rename(&dir, &moved).unwrap();
        let mut store = Store::open(dir.clone()).unwrap();
        assert!(!dir.exists());
        assert!(store.notes.is_empty());
        assert!(store.unavailable_entries().contains(&(note, "Field notes".into())));
        fs::rename(&moved, &dir).unwrap();
        assert!(store.rescan());
        assert_eq!(store.notes.len(), 1);
        assert_eq!(store.notes[0].title, "Notebook");
        drop(store);
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(replica).unwrap();
    }

    #[test]
    fn unavailable_known_root_is_not_recreated() {
        let dir = temp_dir("cloud-root");
        let store = Store::open(dir.clone()).unwrap();
        let title = store.notes[0].title.clone();
        drop(store);
        let moved = dir.with_extension("away");
        fs::rename(&dir, &moved).unwrap();
        let mut store = Store::open(dir.clone()).unwrap();
        assert!(!dir.exists(), "opening must not recreate a missing known vault");
        assert!(store.incomplete.contains(&dir));
        assert!(store.unavailable_entries().iter().any(|(_, t)| t == &title));
        fs::rename(&moved, &dir).unwrap();
        assert!(store.rescan());
        assert!(store.unavailable.is_empty());
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(dir.with_extension("replica")).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unavailable_legacy_icloud_files_are_listed_without_reading_metadata() {
        let dir = temp_dir("cloud-legacy");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".Cloud.md.icloud"), [0xff]).unwrap();
        let mut store = Store::open_with(dir.clone(), None).unwrap();
        assert!(store.notes.is_empty());
        assert_eq!(store.unavailable, vec![dir.join("Cloud.md")]);
        fs::remove_file(dir.join(".Cloud.md.icloud")).unwrap();
        fs::write(dir.join("Cloud.md"), "# Downloaded\n").unwrap();
        assert!(store.rescan());
        assert_eq!(store.notes[0].title, "Downloaded");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_empty_remote_update_does_not_recreate_a_missing_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("Trip.md");
        fs::write(&path, "# Trip\n").unwrap();
        let mut s = Store::open(dir).unwrap();
        let key = s.notes[0].key.unwrap();
        fs::remove_file(&path).unwrap();
        s.replica.as_mut().unwrap().doc(&key.to_string()).record("", Origin::Save);
        assert!(matches!(s.remote_changed(key), Ok(Remote::Same)));
        assert!(!path.exists());
    }

    #[test]
    fn a_remote_change_without_a_merge_base_does_not_discard_the_editor() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("Trip.md");
        let original = "# Trip\n\nStart\n";
        fs::write(&path, original).unwrap();
        let mut s = Store::open(dir).unwrap();
        let key = s.notes[0].key.unwrap();
        // A failed index append can leave the key without a file version.
        let r = s.replica.as_mut().unwrap();
        r.forget(key).unwrap();
        r.doc(&key.to_string()).record("# Trip\n\nThe train leaves at six.\n", Origin::Save);
        s.notes[0].doc.push(Block::text("Passport"));
        s.notes[0].touch();
        assert!(s.remote_changed(key).is_err());
        assert!(s.notes[0].dirty && s.notes[0].markdown().contains("Passport"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(s.deferred.contains(&key));
    }

    #[test]
    fn a_successful_remote_merge_retires_the_failed_save_draft() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("Trip.md"), "# Trip\n\nStart\n").unwrap();
        let mut s = Store::open(dir.clone()).unwrap();
        let key = s.notes[0].key.unwrap();
        s.notes[0].doc.push(Block::text("Passport"));
        s.notes[0].touch();
        s.incomplete.push(dir.clone());
        assert!(s.save(0, false).is_err());
        s.incomplete.clear();
        s.replica.as_mut().unwrap().doc(&key.to_string()).record("# Trip\n\nEarlier\n\nStart\n", Origin::Save);
        assert!(matches!(s.remote_changed(key), Ok(Remote::Merged(0))));
        drop(s);
        let s = Store::open(dir).unwrap();
        assert_eq!(s.notes.len(), 1);
        assert!(s.notes[0].markdown().contains("Passport") && s.notes[0].markdown().contains("Earlier"));
    }

    #[test]
    fn interrupted_remote_merge_recovers_the_written_history_once() {
        for (published, newer) in [(false, false), (true, false), (true, true)] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("notes");
            fs::create_dir(&dir).unwrap();
            let path = dir.join("Trip.md");
            fs::write(&path, "# Trip\n\nStart\n").unwrap();
            let mut s = Store::open(dir.clone()).unwrap();
            let key = s.notes[0].key.unwrap();
            let incoming = "# Trip\n\nTrain\n\nStart\n";
            let local = "# Trip\n\nStart\n\nPassport\n";
            fs::write(&path, local).unwrap();
            s.replica.as_mut().unwrap().doc(&key.to_string()).record(incoming, Origin::Save);
            s.unavailable.push(path.clone());
            assert!(s.remote_changed(key).is_err());
            let replica = s.replica.as_mut().unwrap();
            let staged = replica.prepare_merge(key, &[(local, Origin::OtherApp)]).unwrap().unwrap();
            let merged = staged.text();
            let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                staged.publish(replica, || {
                    if published { write_atomic(&path, &merged)?; }
                    panic!("interrupted before committing history")
                })
            }));
            assert!(interrupted.is_err());
            if newer {
                replica.doc(&key.to_string()).record(&incoming.replace("Trip", "Holiday"), Origin::Save);
            }
            let merged = if newer { merged.replace("Trip", "Holiday") } else { merged };
            drop(s);
            let mut s = Store::open(dir.clone()).unwrap();
            assert!(s.deferred.is_empty());
            assert_eq!(fs::read_to_string(&path).unwrap(), merged);
            assert_eq!(s.replica.as_mut().unwrap().text(key), merged);
            let next = format!("{merged}\nTickets\n");
            s.replica.as_mut().unwrap().doc(&key.to_string()).record(&next, Origin::Save);
            s.remote_changed(key).unwrap();
            assert_eq!(fs::read_to_string(path).unwrap(), next);
        }
    }

    #[test]
    fn a_remote_undo_advances_the_merge_base_even_when_the_file_is_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("Trip.md");
        let base = "# Trip\n\nStart\n";
        fs::write(&path, base).unwrap();
        let mut s = Store::open(dir).unwrap();
        let key = s.notes[0].key.unwrap();
        let doc = s.replica.as_mut().unwrap().doc(&key.to_string());
        doc.record("# Trip\n", Origin::Save);
        doc.record(base, Origin::Save);
        let restored = doc.version();
        assert!(matches!(s.remote_changed(key), Ok(Remote::Same)));
        assert_eq!(s.replica.as_ref().unwrap().entry(key).unwrap().version, restored);
        fs::write(&path, "# Trip\n\nDone\n").unwrap();
        s.replica.as_mut().unwrap().doc(&key.to_string()).record("# Train Trip\n\nStart\n", Origin::Save);
        s.remote_changed(key).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "# Train Trip\n\nDone\n");
    }

    #[test]
    fn retry_after_the_remote_file_was_written_advances_the_merge_base() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("Trip.md");
        fs::write(&path, "# Trip\n\nStart\n").unwrap();
        let mut s = Store::open(dir.clone()).unwrap();
        let key = s.notes[0].key.unwrap();
        let received = "# Trip\n\nStart\n\nTickets\n";
        s.replica.as_mut().unwrap().doc(&key.to_string()).record(received, Origin::Save);
        s.unavailable.push(path.clone());
        assert!(s.remote_changed(key).is_err());
        // Interrupted after publishing Markdown but before recording its version.
        fs::write(&path, received).unwrap();
        drop(s);
        let mut s = Store::open(dir).unwrap();
        assert!(s.deferred.is_empty());
        let next = format!("{received}\nPassport\n");
        s.replica.as_mut().unwrap().doc(&key.to_string()).record(&next, Origin::Save);
        s.remote_changed(key).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), next);
    }

    #[test]
    fn unavailable_remote_changes_retry_after_restart_and_merge_local_edits() {
        let dir = temp_dir("cloud-remote");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Note.md");
        fs::write(&file, "# Note\n\nOriginal\n").unwrap();
        let mut store = Store::open(dir.clone()).unwrap();
        let key = store.notes[0].key.unwrap();
        carnet_sync::session::Docs::doc(store.replica.as_mut().unwrap(), &key.to_string())
            .record("# Note\n\nOriginal\n\nRemote addition\n", Origin::Save);
        store.unavailable.push(file.clone());
        assert!(store.remote_changed(key).is_err());
        assert!(!fs::read_to_string(&file).unwrap().contains("Remote addition"));
        drop(store);
        fs::write(&file, "# Note\n\nLocal addition\n\nOriginal\n").unwrap();
        let store = Store::open(dir.clone()).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("Remote addition"), "{text}");
        assert!(text.contains("Local addition"), "{text}");
        assert!(store.deferred.is_empty());
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(dir.with_extension("replica")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_subfolder_is_not_an_empty_vault() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("unavailable-folder");
        let sub = dir.join("Cloud");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("Note.md"), "# Cloud note\n").unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o0)).unwrap();
        let opened = Store::open_with(dir.clone(), None);
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
        let mut s = opened.unwrap();
        assert!(s.notes.is_empty(), "an incomplete listing must not create a welcome note");
        assert!(s.unavailable.contains(&sub), "the unreadable folder must be visible");
        assert!(s.rescan());
        assert!(s.unavailable.is_empty());
        assert_eq!(s.notes[0].title, "Cloud note");
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn temporarily_unreadable_notes_are_retried_instead_of_blacklisted() {
        let dir = temp_dir("unavailable-retry");
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("later.txt");
        let path = dir.join("Cloud.md");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let mut s = Store::open_with(dir.clone(), None).unwrap();
        assert!(s.notes.is_empty());
        assert!(s.skipped.is_empty());
        assert_eq!(s.unavailable, vec![path]);
        assert!(!dir.join("Welcome to Carnet.md").exists());
        fs::write(&target, "# Available now\n\nWords\n").unwrap();
        assert!(s.rescan());
        assert!(s.unavailable.is_empty());
        assert_eq!(s.notes[0].title, "Available now");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unreadable_merge_keeps_the_file_and_unsaved_edit() {
        let dir = temp_dir("unavailable-merge");
        let mut s = Store::open_with(dir.clone(), None).unwrap();
        let path = s.notes[0].path.clone().unwrap();
        s.notes[0].doc.push(Block::text("Unsaved edit"));
        s.notes[0].touch();
        // The same error path as a refused cloud read, without needing
        // a real cloud provider in the normal test suite.
        fs::write(&path, [0xff, 0xfe]).unwrap();
        assert_eq!(s.save(0, false).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(s.notes[0].dirty);
        assert!(s.notes[0].markdown().contains("Unsaved edit"));
        assert_eq!(fs::read(&path).unwrap(), vec![0xff, 0xfe]);
        assert_eq!(s.notes.len(), 1);
        let rescue = s.rescue(0).unwrap();
        assert!(fs::read_to_string(rescue).unwrap().contains("Unsaved edit"));
        let _ = fs::remove_dir_all(dir);
    }

    /// A pasted picture's name is the local time it was pasted at: 11:36
    /// UTC is 14:36 three hours east, and the day turns at local midnight.
    #[test]
    fn a_pasted_pictures_name_is_the_local_time() {
        let at: jiff::Timestamp = "2026-10-13T11:36:26Z".parse().unwrap();
        let east = jiff::tz::TimeZone::fixed(jiff::tz::offset(3));
        assert_eq!(wall_clock(at, &east), "2026-10-13-143626");
        assert_eq!(wall_clock(at, &jiff::tz::TimeZone::UTC), "2026-10-13-113626");
        let late: jiff::Timestamp = "2026-10-13T22:10:00Z".parse().unwrap();
        assert_eq!(wall_clock(late, &east), "2026-10-14-011000");
        // The name made now is this machine's clock's.
        let dir = temp_dir("pasted-local");
        let s = Store::open(dir.clone()).unwrap();
        let src = s.save_attachment("", "png", b"p").unwrap();
        let _ = fs::remove_dir_all(dir);
        let now = jiff::Zoned::now();
        let hour = now.strftime("%Y-%m-%d-%H").to_string();
        let hour_before = now.checked_sub(jiff::Span::new().minutes(1)).unwrap().strftime("%Y-%m-%d-%H").to_string();
        assert!(src.contains(&format!("pasted-{hour}")) || src.contains(&format!("pasted-{hour_before}")), "{src} at {now}");
    }

    #[test]
    fn an_unreadable_pin_list_does_not_interrupt_link_repairs() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        fs::write(dir.join("Index.md"), "[Details](Trip.md)\n").unwrap();
        fs::write(dir.join("Trip.md"), "# Trip\n").unwrap();
        let mut s = Store::open_with(dir.to_owned(), None).unwrap();
        let i = s.notes.iter().position(|n| n.title == "Trip").unwrap();
        s.notes[i].pinned = true;
        fs::write(dir.join(".pinned"), [0xff]).unwrap();
        s.notes[i].title = "Plans".into();
        s.notes[i].renamable = true;
        s.notes[i].touch();
        s.save(i, true).unwrap();
        s.create_folder("", "Work").unwrap();
        s.move_note(i, "Work").unwrap();
        s.rename_folder("Work", "Travel").unwrap();
        assert!(s.pins_unsaved);
        assert_eq!(fs::read_to_string(dir.join("Index.md")).unwrap(), "[Details](Travel/Plans.md)\n");
        assert_eq!(fs::read(dir.join(".pinned")).unwrap(), [0xff]);
        fs::remove_file(dir.join(".pinned")).unwrap();
        s.save_pins().unwrap();
        assert!(!s.pins_unsaved);
        assert!(fs::read_to_string(dir.join(".pinned")).unwrap().contains("travel/plans.md"));
    }

    #[test]
    fn note_links_follow_renames_moves_and_folder_changes() {
        let dir = temp_dir("note-links-moves");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Index.md"), "# Index\n\n[My label](Target.md#decision)\n\n`[example](Target.md)`\n").unwrap();
        fs::write(dir.join("Target.md"), "# Target\n\n## Decision\n").unwrap();
        let mut s = Store::open(dir.clone()).unwrap();
        let target = s.notes.iter().position(|n| n.title == "Target").unwrap();
        s.notes[target].title = "Renamed".into();
        s.notes[target].renamable = true;
        s.notes[target].touch();
        s.save(target, true).unwrap();
        assert!(fs::read_to_string(dir.join("Index.md")).unwrap().contains("[My label](Renamed.md#decision)"));
        assert!(fs::read_to_string(dir.join("Index.md")).unwrap().contains("`[example](Target.md)`"));
        let work = s.create_folder("", "Work").unwrap();
        s.move_note(target, &work).unwrap();
        assert!(fs::read_to_string(dir.join("Index.md")).unwrap().contains("Work/Renamed.md#decision"));
        let index = s.notes.iter().position(|n| n.title == "Index").unwrap();
        s.move_note(index, &work).unwrap();
        assert!(fs::read_to_string(dir.join("Work/Index.md")).unwrap().contains("[My label](Renamed.md#decision)"));
        s.rename_folder("Work", "Projects").unwrap();
        assert!(fs::read_to_string(dir.join("Projects/Index.md")).unwrap().contains("[My label](Renamed.md#decision)"));
        s.move_note(index, "").unwrap();
        assert!(fs::read_to_string(dir.join("Index.md")).unwrap().contains("Projects/Renamed.md#decision"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn note_links_follow_external_renames_while_open_and_closed() {
        let dir = temp_dir("note-links-external");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Index.md"), "# Index\n\n[Target](Target.md#decision)\n").unwrap();
        fs::write(dir.join("Target.md"), "# Target\n\n## Decision\n").unwrap();
        let mut s = Store::open(dir.clone()).unwrap();
        fs::rename(dir.join("Target.md"), dir.join("Elsewhere.md")).unwrap();
        s.rescan();
        assert!(fs::read_to_string(dir.join("Index.md")).unwrap().contains("Elsewhere.md#decision"));
        drop(s);
        fs::rename(dir.join("Elsewhere.md"), dir.join("Again.md")).unwrap();
        let _s = Store::open(dir.clone()).unwrap();
        assert!(fs::read_to_string(dir.join("Index.md")).unwrap().contains("Again.md#decision"));
        let _ = fs::remove_dir_all(dir);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("carnet-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(d.with_extension("replica"));
        d
    }

    /// A file changed by another program: a later time and a new length.
    fn edit_elsewhere(path: &Path, text: &str) {
        std::thread::sleep(Duration::from_millis(20));
        fs::write(path, text).unwrap();
    }

    /// A save is a new file taking the old one's place, and keeps its
    /// birth time: what a note's Created date is read from. A note that
    /// knows an older one (from its history) gives the file that.
    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn a_save_keeps_the_files_birth_time() {
        let dir = temp_dir("birth");
        let mut s = Store::open(dir.clone()).unwrap();
        let path = s.notes[0].path.clone().unwrap();
        let secs = |t: SystemTime| t.duration_since(UNIX_EPOCH).unwrap().as_secs();
        let born = secs(fs::metadata(&path).unwrap().created().unwrap());
        std::thread::sleep(Duration::from_millis(1100));
        s.notes[0].touch();
        s.save(0, false).unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(secs(meta.created().unwrap()), born);
        assert!(secs(meta.modified().unwrap()) > born, "saved");
        let older = UNIX_EPOCH + Duration::from_secs(born - 86_400);
        s.notes[0].created = older;
        s.notes[0].touch();
        s.save(0, false).unwrap();
        assert_eq!(secs(fs::metadata(&path).unwrap().created().unwrap()), born - 86_400);
        drop(s);
        assert_eq!(secs(Store::open(dir.clone()).unwrap().notes[0].created), born - 86_400, "and read back");
        let _ = fs::remove_dir_all(dir.with_extension("replica"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A replica a newer Carnet wrote is left alone, and says so; the
    /// notes open from their files as ever, without history.
    #[test]
    fn a_newer_replica_leaves_the_notes_open_without_history() {
        let dir = temp_dir("newer-replica");
        drop(Store::open(dir.clone()).unwrap());
        let replica = dir.with_extension("replica");
        fs::write(replica.join("version"), format!("{}\n", carnet_sync::LAYOUT + 1)).unwrap();
        let s = Store::open(dir.clone()).unwrap();
        assert_eq!(s.notes.len(), 1, "the welcome note, from its file");
        assert!(s.replica.is_none() && s.notes[0].key.is_none());
        assert_eq!(s.replica_refused.as_deref(), Some("These notes' history was written by a newer Carnet. Update Carnet to open it."));
        assert_eq!(s.replica_dir(), None, "nothing else written there either");
        assert_eq!(fs::read_to_string(replica.join("version")).unwrap(), format!("{}\n", carnet_sync::LAYOUT + 1));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&replica);
    }

    /// Its welcome note let go as it joined, a device caught up with the
    /// account puts it back only if the account has none of its own, nor
    /// one in Deleted: so the account has one, never two.
    #[test]
    fn a_welcome_note_comes_back_only_to_an_account_without_one() {
        let dir = temp_dir("welcome-back");
        let mut s = Store::open(dir.clone()).unwrap();
        assert!(s.drop_welcome().unwrap());
        // The account's notes came, none a welcome: it's back, to be sent.
        s.notes.push(Note::new("Plan", Doc::new(vec![Block::text("one")])));
        s.save(0, true).unwrap();
        let _ = s.take_changed();
        assert!(s.welcome_unless_the_account_has_one().unwrap());
        assert!(dir.join("Welcome to Carnet.md").exists());
        let key = s.notes.iter().find(|n| n.title == "Welcome to Carnet").and_then(|n| n.key).expect("kept to send");
        assert!(s.take_changed().contains(&key), "sent");
        // One there already (the account's): none more.
        assert!(!s.welcome_unless_the_account_has_one().unwrap());
        assert_eq!(s.notes.iter().filter(|n| n.title == "Welcome to Carnet").count(), 1);
        // The account's in Deleted: let go on purpose, not brought back.
        let i = s.notes.iter().position(|n| n.title == "Welcome to Carnet").unwrap();
        s.trash(i).unwrap();
        assert!(!s.welcome_unless_the_account_has_one().unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A device joining an account lets its own welcome note, untouched,
    /// go: not to Deleted, and out of what it syncs; touched, or beside
    /// other notes, it stays.
    #[test]
    fn a_joining_device_drops_its_untouched_welcome_only() {
        let dir = temp_dir("drop-welcome");
        let mut s = Store::open(dir.clone()).unwrap();
        let key = s.notes[0].key.expect("a key");
        s.changed.push(key);
        assert!(s.drop_welcome().unwrap());
        assert!(s.notes.is_empty());
        assert!(s.take_changed().is_empty(), "not sent");
        assert!(s.replica.as_ref().unwrap().keys().is_empty(), "nor kept to send later");
        assert!(!dir.join("Welcome to Carnet.md").exists(), "its file gone");
        assert!(!dir.join(".trash/Welcome to Carnet.md").exists(), "and not to the trash");
        assert!(s.trashed().is_empty(), "nothing in Deleted");
        let _ = fs::remove_dir_all(&dir);

        let dir = temp_dir("keep-welcome");
        let mut s = Store::open(dir.clone()).unwrap();
        s.notes[0].doc.push(Block::text("mine now"));
        s.notes[0].touch();
        s.save(0, true).unwrap();
        assert!(!s.drop_welcome().unwrap(), "touched: it stays");
        assert_eq!(s.notes.len(), 1);
        let _ = fs::remove_dir_all(&dir);

        // Beside a new note nobody wrote in, it goes; beside one with
        // anything in it, it stays.
        let dir = temp_dir("welcome-beside");
        let mut s = Store::open(dir.clone()).unwrap();
        s.notes.push(Note::new("Plans", Doc::default()));
        s.save(1, true).unwrap();
        assert!(!s.drop_welcome().unwrap());
        s.trash(1).unwrap();
        s.notes.push(Note::new("", Doc::new(vec![Block::text("")])));
        assert!(s.drop_welcome().unwrap());
        assert_eq!(s.notes.len(), 1, "the new note stays");
        let _ = fs::remove_dir_all(&dir);

        // One an older Carnet made, untouched, goes too.
        let dir = temp_dir("welcome-older");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Welcome to Carnet.md"), welcome_until_0_1_3().markdown()).unwrap();
        let mut s = Store::open(dir.clone()).unwrap();
        assert_ne!(s.notes[0].markdown(), welcome().markdown(), "the older words");
        assert!(s.drop_welcome().unwrap());
        assert!(s.notes.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The welcome note asked for again: the untouched one, not a second
    /// the same; written in, or gone to Deleted, a fresh one at the top
    /// level under the next free name, saved and sent. The one added is
    /// still a welcome a joining device lets go of when nothing else is
    /// here, and the account's own keeps it from being put back twice.
    #[test]
    fn the_welcome_note_comes_again_when_asked_for() {
        let dir = temp_dir("welcome-again");
        let mut s = Store::open(dir.clone()).unwrap();
        assert_eq!(s.add_welcome().unwrap(), 0, "untouched: that one");
        assert_eq!(s.notes.len(), 1);
        // Written in: a fresh one beside it, to be sent.
        s.notes[0].doc.push(Block::text("mine now"));
        s.notes[0].touch();
        s.save(0, true).unwrap();
        let _ = s.take_changed();
        let i = s.add_welcome().unwrap();
        assert_eq!((i, s.notes.len()), (1, 2));
        assert_eq!(s.notes[i].title, "Welcome to Carnet");
        assert!(s.notes[i].folder.is_empty(), "at the top level");
        assert_eq!(s.notes[i].path.as_deref(), Some(dir.join("Welcome to Carnet 2.md").as_path()));
        assert_eq!(fs::read_to_string(dir.join("Welcome to Carnet 2.md")).unwrap(), welcome().markdown());
        let key = s.notes[i].key.expect("kept to send");
        assert!(s.take_changed().contains(&key), "sent");
        // Asked again: the fresh one, untouched, not a third.
        assert_eq!(s.add_welcome().unwrap(), i);
        assert_eq!(s.notes.len(), 2);
        // Beside the one written in, it stays as a device joins; alone,
        // it goes as the first would have.
        assert!(!s.drop_welcome().unwrap());
        s.trash(0).unwrap();
        assert!(s.drop_welcome().unwrap());
        assert!(s.notes.is_empty());
        // Both in Deleted or gone: asked for, a fresh one all the same,
        // under the first name again; and then the account has one.
        let i = s.add_welcome().unwrap();
        assert_eq!(s.notes[i].path.as_deref(), Some(dir.join("Welcome to Carnet.md").as_path()));
        assert!(!s.welcome_unless_the_account_has_one().unwrap());
        assert_eq!(s.notes.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn welcome_on_first_open_then_rename_and_trash() {
        let dir = temp_dir("store");
        let mut s = Store::open(dir.clone()).unwrap();
        assert_eq!(s.notes.len(), 1);
        assert!(dir.join("Welcome to Carnet.md").exists());

        // Retitled here: the file follows once renaming is allowed.
        s.notes[0].title = "Hello: world?".into();
        s.notes[0].renamable = true;
        s.notes[0].touch();
        s.save(0, false).unwrap();
        assert!(dir.join("Welcome to Carnet.md").exists(), "not while typing");
        assert_eq!(s.save(0, true).unwrap(), Saved::Written);
        assert!(dir.join("Hello- world-.md").exists());
        assert!(!dir.join("Welcome to Carnet.md").exists());

        // A second note with the same title gets a suffix, and keeps it.
        s.notes.push(Note::new("Hello: world?", Doc::default()));
        s.save(1, true).unwrap();
        assert!(dir.join("Hello- world- 2.md").exists());
        s.notes[1].touch();
        s.save(1, true).unwrap();
        assert!(dir.join("Hello- world- 2.md").exists());

        // Pins survive a reopen; trash keeps the file.
        s.notes[1].pinned = true;
        s.save_pins().unwrap();
        let gone = s.trash(0).unwrap().unwrap();
        assert_eq!(gone, dir.join(".trash").join("Hello- world-.md"));
        let s = Store::open(dir.clone()).unwrap();
        assert_eq!(s.notes.len(), 1);
        assert!(s.notes[0].pinned);
        assert_eq!(s.notes[0].title, "Hello: world?");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_without_a_heading_stays_as_it_is() {
        let dir = temp_dir("noh1");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("2024-05-01.md"), "Standup notes\r\n\r\n- one\r\n").unwrap();
        let mut s = Store::open(dir.clone()).unwrap();
        assert_eq!(s.notes[0].title, "2024-05-01");
        s.notes[0].doc.block_mut(1).text_mut().unwrap().push_str(" more");
        s.notes[0].touch();
        s.save(0, true).unwrap();
        // Same name, no heading added, CRLF kept.
        let back = fs::read_to_string(dir.join("2024-05-01.md")).unwrap();
        assert_eq!(back, "Standup notes\r\n\r\n- one more\r\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_and_save_keep_an_external_edit_with_the_same_length_and_time() {
        for history in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("Trip.md");
            fs::write(&path, "# Trip\n\nMeet at noon.\n").unwrap();
            let replica = history.then(|| root.path().join(".replica"));
            let mut s = Store::open_with(root.path().to_owned(), replica).unwrap();
            let mut reader = Store::open_with(root.path().to_owned(), None).unwrap();
            s.notes[0].doc.push(Block::text("Bring the map."));
            s.notes[0].touch();

            // A sync client can preserve the timestamp while changing a word.
            let before = fs::metadata(&path).unwrap().modified().unwrap();
            let outside = "# Trip\n\nMeet at dawn.\n";
            fs::write(&path, outside).unwrap();
            fs::File::options().write(true).open(&path).unwrap().set_modified(before).unwrap();
            assert_eq!(stamp(&path), s.notes[0].disk);
            assert!(reader.refresh(0));
            assert_eq!(reader.notes[0].markdown(), outside);

            let saved = s.save(0, true).unwrap();
            let file = fs::read_to_string(&path).unwrap();
            assert!(file.contains("Meet at dawn."), "{file}");
            if history {
                assert_eq!(saved, Saved::Merged);
                assert!(file.contains("Bring the map."));
            } else {
                assert_eq!(file, outside);
                let Saved::Conflict(i) = saved else { panic!("no conflict") };
                let copy = s.notes[i].path.as_ref().unwrap();
                assert!(fs::read_to_string(copy).unwrap().contains("Bring the map."));
            }
        }
    }

    #[test]
    fn failed_disk_merge_leaves_history_untouched_until_retry() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("Trip.md");
        let original = "# Trip\n\nCentral\n";
        fs::write(&path, original).unwrap();
        let mut s = Store::open_with(dir, Some(root.path().join("replica"))).unwrap();
        let key = s.notes[0].key.unwrap();
        let before = s.history(0).len();
        s.notes[0].doc.block_mut(0).text_mut().unwrap().push_str(" station");
        s.notes[0].touch();
        let outside = "# Trip\n\nTo Central\n";
        fs::write(&path, outside).unwrap();
        let blocked = path.with_extension("md.tmp");
        fs::create_dir(&blocked).unwrap();
        for _ in 0..2 {
            assert!(s.save(0, false).is_err());
            assert!(s.notes[0].dirty);
            assert_eq!(fs::read_to_string(&path).unwrap(), outside);
            assert_eq!(s.replica.as_mut().unwrap().text(key), original);
            assert_eq!(s.history(0).len(), before);
        }
        fs::remove_dir(&blocked).unwrap();
        assert_eq!(s.save(0, false).unwrap(), Saved::Merged);
        let merged = "# Trip\n\nTo Central station\n";
        assert_eq!(s.notes[0].markdown(), merged);
        assert_eq!(fs::read_to_string(&path).unwrap(), merged);
        assert_eq!(s.replica.as_mut().unwrap().text(key), merged);
    }

    #[test]
    fn an_edit_made_elsewhere_is_never_overwritten() {
        let dir = temp_dir("conflict");
        let mut s = Store::open(dir.clone()).unwrap();
        let path = s.notes[0].path.clone().unwrap();

        // Not edited here: a refresh picks the other version up.
        edit_elsewhere(&path, "# Welcome to Carnet\n\nChanged in another editor.\n");
        assert!(s.refresh(0));
        assert_eq!(s.notes[0].doc.blocks()[0].text_ref(), Some("Changed in another editor."));

        // Edited in both places: the two are merged, into the file and
        // the note.
        s.notes[0].doc.block_mut(0).text_mut().unwrap().push_str(" And here.");
        s.notes[0].touch();
        edit_elsewhere(&path, "# Welcome to Carnet\n\nChanged in another editor, and again there.\n");
        assert_eq!(s.save(0, true).unwrap(), Saved::Merged);
        let merged = "# Welcome to Carnet\n\nChanged in another editor, and again there. And here.\n";
        assert_eq!(fs::read_to_string(&path).unwrap(), merged);
        assert_eq!(s.notes[0].markdown(), merged);
        assert!(!s.notes[0].dirty);
        assert_eq!(s.notes.len(), 1, "no copy");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Not a pass/fail bound: what the replica adds to opening a big
    /// folder, the first time (every note's doc made) and after.
    /// `cargo test --release opening_many -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn opening_many_notes_cost() {
        let dir = temp_dir("many");
        fs::create_dir_all(&dir).unwrap();
        let body: String = (0..30).map(|i| format!("- [ ] item {i}: something to remember\n")).collect();
        for n in 0..5000 {
            fs::write(dir.join(format!("Note {n}.md")), format!("# Note {n}\n\n{body}")).unwrap();
        }
        let time = |label: &str, replica: bool| {
            let t0 = std::time::Instant::now();
            let s = if replica {
                Store::open(dir.clone()).unwrap()
            } else {
                let mut s = Store { external_backup: false, blocked_edits: HashSet::new(), trashed_attachments: HashMap::new(), crash_copies: HashMap::new(), dir: dir.clone(), notes: Vec::new(), pins_unsaved: false, skipped: Vec::new(), unavailable: Vec::new(), incomplete: Vec::new(), catalog: HashMap::new(), deferred: BTreeSet::new(), folders: Vec::new(), picture_folders: Vec::new(), files: doc::Files::default(), gather_seen: HashSet::new(), replica: None, replica_refused: None, changed: Vec::new(), vault_changed: false, from_remote: HashSet::new(), forgotten: Forgotten::default(), before_remote: HashMap::new(), vault_read: None };
                for (path, _) in s.note_files(false).unwrap() {
                    s.notes.push(Note::load(&path).unwrap());
                }
                s
            };
            println!("{label}: {} notes in {:?}", s.notes.len(), t0.elapsed());
        };
        time("plain files", false);
        time("first open, every doc made", true);
        time("next open", true);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(dir.with_extension("replica"));
    }

    #[test]
    fn recovery_a_blocked_restore_leaves_history_and_the_file_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let mut s = Store::open_with(root.path().join("notes"), Some(root.path().join("replica"))).unwrap();
        let path = s.notes[0].path.clone().unwrap();
        let key = s.notes[0].key.unwrap();
        let first = s.history(0)[0].version.clone();
        s.notes[0].doc = Doc::new(vec![Block::text("Recent work")]);
        s.notes[0].touch();
        s.save(0, false).unwrap();
        let before = fs::read_to_string(&path).unwrap();
        let head = s.history(0)[0].version.clone();
        let block = path.with_extension("md.tmp");
        fs::create_dir(&block).unwrap();
        assert!(s.restore_version(0, &first).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert_eq!(s.replica.as_mut().unwrap().text(key), before);
        assert_eq!(s.history(0)[0].version, head);
        fs::remove_dir(block).unwrap();
        s.restore_version(0, &first).unwrap();
        assert_eq!(s.history(0)[0].origin, Some(Origin::Restore));
        assert_eq!(s.text_at(0, &head).unwrap(), before);
    }

    #[test]
    fn recovery_unreadable_trash_stays_in_deleted_with_its_origin() {
        let root = tempfile::tempdir().unwrap();
        let mut s = Store::open_with(root.path().join("notes"), Some(root.path().join("replica"))).unwrap();
        let path = s.notes[0].path.clone().unwrap();
        let gone = s.trash(0).unwrap().unwrap();
        fs::write(&gone, [0xff, 0xfe]).unwrap();
        assert!(s.restore(&gone, &file_name(&path), "").is_err());
        assert!(!path.exists());
        assert_eq!(fs::read(&gone).unwrap(), [0xff, 0xfe]);
        assert!(s.origins().contains_key(&file_name(&gone)));
    }

    #[test]
    fn recovery_edited_trash_keeps_its_identity_when_a_replacement_took_its_name() {
        let root = tempfile::tempdir().unwrap();
        let mut s = Store::open_with(root.path().join("notes"), Some(root.path().join("replica"))).unwrap();
        let path = s.notes[0].path.clone().unwrap();
        let key = s.notes[0].key;
        let old = s.history(0)[0].version.clone();
        let original = fs::read_to_string(&path).unwrap();
        let gone = s.trash(0).unwrap().unwrap();
        fs::write(&path, "New note").unwrap();
        fs::write(&gone, "An edit while deleted").unwrap();
        s.rescan();
        let back = s.restore(&gone, &file_name(&path), "").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "New note");
        assert_eq!(s.notes[back].key, key);
        assert_eq!(s.text_at(back, &old).unwrap(), original);
    }

    #[test]
    fn recovery_permanent_delete_keeps_a_photo_reusing_a_historical_link() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir_all(dir.join("attachments")).unwrap();
        let photo = dir.join("attachments/owl.jpg");
        fs::write(&photo, b"first").unwrap();
        fs::write(dir.join("Trip.md"), "![](attachments/owl.jpg)").unwrap();
        let mut s = Store::open_with(dir.clone(), Some(root.path().join("replica"))).unwrap();
        fs::write(dir.join("Trip.md"), "Removed the picture").unwrap();
        s.rescan();
        assert!(s.history(0).len() >= 2);
        s.trash(0).unwrap();
        fs::write(&photo, b"other").unwrap();
        let t = s.trashed().pop().unwrap();
        s.delete_forever(&t).unwrap();
        assert_eq!(fs::read(photo).unwrap(), b"other");
    }

    #[test]
    fn recovery_permanent_delete_keeps_a_photo_replaced_after_trashing() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir_all(dir.join("attachments")).unwrap();
        let photo = dir.join("attachments/owl.jpg");
        fs::write(&photo, b"first").unwrap();
        fs::write(dir.join("Trip.md"), "![](attachments/owl.jpg)").unwrap();
        let mut s = Store::open_with(dir, Some(root.path().join("replica"))).unwrap();
        s.trash(0).unwrap();
        let t = s.trashed().pop().unwrap();
        fs::write(&photo, b"other").unwrap();
        s.delete_forever(&t).unwrap();
        assert_eq!(fs::read(photo).unwrap(), b"other");
    }

    #[test]
    fn recovery_duplicate_notes_keep_their_own_history_when_a_folder_is_restored() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        fs::create_dir_all(dir.join("Trip")).unwrap();
        for name in ["A.md", "B.md"] {
            fs::write(dir.join("Trip").join(name), "Identical text").unwrap();
        }
        let mut s = Store::open_with(dir, Some(root.path().join("replica"))).unwrap();
        let ids = |s: &Store| s.notes.iter().map(|n| (n.rel_path().unwrap(), n.key.unwrap())).collect::<HashMap<_, _>>();
        let keys = ids(&s);
        let gone = s.trash_folder("Trip").unwrap();
        s.restore_folder(&gone, "Trip").unwrap();
        assert_eq!(ids(&s), keys);
    }

    #[test]
    fn recovery_a_remote_deletion_cannot_erase_an_unseen_external_edit() {
        let root = tempfile::tempdir().unwrap();
        let mut s = Store::open_with(root.path().join("notes"), Some(root.path().join("replica"))).unwrap();
        let key = s.notes[0].key.unwrap();
        let path = s.notes[0].path.clone().unwrap();
        let known = s.layout(&Layout::default());
        s.replica.as_ref().unwrap().vault().set_gone(key);
        fs::write(&path, "Unsynced outside change").unwrap();
        s.forget_gone(&known).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "Unsynced outside change");
        assert_eq!(s.notes.len(), 1);
        assert_ne!(s.notes[0].key, Some(key));
        assert!(s.notes[0].markdown().contains("Unsynced outside change"));
    }

    #[test]
    fn recovery_a_remote_deletion_preserves_an_edited_file_in_deleted() {
        let root = tempfile::tempdir().unwrap();
        let mut s = Store::open_with(root.path().join("notes"), Some(root.path().join("replica"))).unwrap();
        let key = s.notes[0].key.unwrap();
        let path = s.trash(0).unwrap().unwrap();
        let known = s.layout(&Layout::default());
        s.replica.as_ref().unwrap().vault().set_gone(key);
        fs::write(&path, "This is new").unwrap();
        s.forget_gone(&known).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "This is new");
        assert!(s.origins().contains_key(&file_name(&path)));
        assert!(s.replica.as_ref().unwrap().entry(key).is_none());
    }

    #[test]
    fn recovery_restores_a_closed_vault_with_its_trash_history_and_attachments() {
        fn copy(from: &Path, to: &Path) {
            fs::create_dir(to).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let dest = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy(&entry.path(), &dest);
                } else {
                    fs::copy(entry.path(), dest).unwrap();
                }
            }
        }
        let root = tempfile::tempdir().unwrap();
        let live = root.path().join("live");
        let notes = live.join("notes");
        let replica = live.join("replica");
        let backup = root.path().join("backup");
        let open = || Store::open_with(notes.clone(), Some(replica.clone())).unwrap();
        let first = "# Trip\n\n[Receipt](attachments/receipt.pdf)\n";
        fs::create_dir_all(notes.join("attachments")).unwrap();
        fs::write(notes.join("attachments/receipt.pdf"), [0, 128, 254]).unwrap();
        fs::write(notes.join("Trip.md"), first).unwrap();
        fs::write(notes.join("Other.md"), "Keep me").unwrap();
        let mut s = open();
        let i = s.notes.iter().position(|n| n.title == "Trip").unwrap();
        let key = s.notes[i].key;
        let old = s.history(i)[0].version.clone();
        s.notes[i].doc = Doc::new(vec![Block::text("Edited since")]);
        s.notes[i].touch();
        s.save(i, false).unwrap();
        s.trash(i).unwrap();
        drop(s);
        copy(&live, &backup);

        fs::write(replica.join("vault.loro"), "damaged").unwrap();
        fs::remove_file(notes.join("attachments/receipt.pdf")).unwrap();
        assert!(open().replica_refused.is_some());
        fs::rename(&live, root.path().join("damaged")).unwrap();
        copy(&backup, &live);
        let mut s = open();
        let gone = s.trashed().into_iter().find(|t| t.name == "Trip.md").unwrap();
        let restored = s.restore_trashed(&gone).unwrap().unwrap();
        assert_eq!(s.notes[restored].key, key);
        assert!(s.notes[restored].markdown().contains("Edited since"));
        s.restore_version(restored, &old).unwrap();
        assert_eq!(fs::read_to_string(notes.join("Trip.md")).unwrap(), first);
        assert_eq!(fs::read(notes.join("attachments/receipt.pdf")).unwrap(), [0, 128, 254]);
        assert_eq!(fs::read_to_string(root.path().join("damaged/replica/vault.loro")).unwrap(), "damaged");
    }

    #[test]
    fn recovery_a_corrupt_vault_opens_markdown_without_overwriting_history() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        let replica = root.path().join("replica");
        drop(Store::open_with(dir.clone(), Some(replica.clone())).unwrap());
        let path = replica.join("vault.loro");
        fs::write(&path, b"incomplete vault").unwrap();
        let s = Store::open_with(dir, Some(replica)).unwrap();
        assert_eq!(s.notes.len(), 1);
        assert!(s.replica.is_none());
        assert!(s.replica_refused.as_ref().is_some_and(|why| why.contains("history")));
        assert_eq!(fs::read(path).unwrap(), b"incomplete vault");
    }

    #[test]
    fn restoring_history_never_overwrites_an_unreadable_external_edit() {
        let root = tempfile::tempdir().unwrap();
        let mut s = Store::open_with(root.path().join("notes"), Some(root.path().join("replica"))).unwrap();
        let path = s.notes[0].path.clone().unwrap();
        let history = s.history(0);
        fs::write(&path, [0xff, 1]).unwrap();
        assert!(s.restore_version(0, &history[0].version).is_err());
        assert_eq!(fs::read(&path).unwrap(), [0xff, 1]);
    }

    #[test]
    fn a_version_comes_back_and_the_restore_is_one_too() {
        let dir = temp_dir("restore");
        let mut s = Store::open(dir.clone()).unwrap();
        let path = s.notes[0].path.clone().unwrap();
        let welcome = fs::read_to_string(&path).unwrap();
        s.notes[0].doc = Doc::new(vec![Block::text("Short now.")]);
        s.notes[0].touch();
        s.save(0, false).unwrap();
        let h = s.history(0);
        assert_eq!(h.len(), 2, "the welcome note, then the save");
        assert_eq!(s.text_at(0, &h[1].version).as_deref(), Some(welcome.as_str()));

        s.restore_version(0, &h[1].version).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), welcome);
        assert_eq!(s.notes[0].markdown(), welcome);
        assert_eq!(s.notes[0].path.as_deref(), Some(path.as_path()), "the file keeps its name");
        let h = s.history(0);
        assert_eq!(h[0].origin, Some(Origin::Restore));
        // Edits not saved yet are not restored over.
        s.notes[0].touch();
        assert!(s.restore_version(0, &h[1].version).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// What happens to a notes folder, as the property test drives it.
    #[derive(Clone, Debug)]
    enum Op {
        /// A word typed into a note here, not saved yet.
        Type(proptest::sample::Index),
        Save(proptest::sample::Index),
        /// Another app adds a word to a note's file.
        Elsewhere(proptest::sample::Index),
        /// Another app renames a note's file; the window comes back.
        RenameElsewhere(proptest::sample::Index),
        /// The window comes back to the front.
        Rescan,
        /// Quit and start again.
        Restart,
        /// Quit, the replica gone (deleted, or a new machine), start again.
        LoseReplica,
        /// To the trash and straight back.
        TrashAndBack(proptest::sample::Index),
    }

    fn ops() -> impl proptest::strategy::Strategy<Value = Vec<Op>> {
        use proptest::prelude::*;
        let op = prop_oneof![
            4 => any::<proptest::sample::Index>().prop_map(Op::Type),
            3 => any::<proptest::sample::Index>().prop_map(Op::Save),
            3 => any::<proptest::sample::Index>().prop_map(Op::Elsewhere),
            1 => any::<proptest::sample::Index>().prop_map(Op::RenameElsewhere),
            1 => Just(Op::Rescan),
            1 => Just(Op::Restart),
            1 => Just(Op::LoseReplica),
            1 => any::<proptest::sample::Index>().prop_map(Op::TrashAndBack),
        ];
        proptest::collection::vec(op, 1..24)
    }

    /// Every `.md` file under `dir`, the trash's too, read.
    fn all_text(dir: &Path) -> String {
        let mut out = String::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "md") {
                    out.push_str(&fs::read_to_string(&p).unwrap_or_default());
                }
            }
        }
        out
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(
            std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(48)
        ))]

        /// Whatever happens to the folder — edits here and in another app
        /// at once, renames behind its back, restarts, a lost replica, the
        /// trash — no word anyone typed is ever lost: each is in a note's
        /// file, or in a copy kept beside it. A note saved has its file's
        /// text in the replica, and keeps its key across a rename made
        /// elsewhere and a restart.
        #[test]
        fn no_word_typed_anywhere_is_lost(ops in ops()) {
            use std::sync::atomic::{AtomicU64, Ordering};
            static RUN: AtomicU64 = AtomicU64::new(0);
            let dir = temp_dir(&format!("model-{}", RUN.fetch_add(1, Ordering::Relaxed)));
            let mut s = Store::open(dir.clone()).unwrap();
            for name in ["Shop", "Plan"] {
                s.notes.push(Note::new(name, Doc::new(vec![Block::text(format!("{name} starts here."))])));
                let last = s.notes.len() - 1;
                s.save(last, true).unwrap();
            }
            let mut typed: Vec<String> = Vec::new();
            let mut renames = 0;
            let word = |typed: &mut Vec<String>| {
                let w = format!("w{:04}x", typed.len());
                typed.push(w.clone());
                w
            };
            let pick = |s: &Store, i: &proptest::sample::Index| (!s.notes.is_empty()).then(|| i.index(s.notes.len()));
            for op in ops {
                match op {
                    Op::Type(i) => if let Some(i) = pick(&s, &i) {
                        let w = word(&mut typed);
                        s.notes[i].doc.push(Block::text(w));
                        s.notes[i].touch();
                    },
                    Op::Save(i) => if let Some(i) = pick(&s, &i) {
                        let saved = s.save(i, true).unwrap();
                        if matches!(saved, Saved::Written | Saved::Merged)
                            && let (Some(key), Some(path), Some(r)) = (s.notes[i].key, s.notes[i].path.clone(), s.replica.as_ref())
                        {
                            let file = fs::read_to_string(&path).unwrap();
                            proptest::prop_assert_eq!(r.entry(key).map(|e| e.hash), Some(carnet_sync::text_hash(&file)));
                        }
                    },
                    Op::Elsewhere(i) => if let Some(i) = pick(&s, &i)
                        && let Some(path) = s.notes[i].path.clone()
                        && path.exists()
                    {
                        let w = word(&mut typed);
                        let was = fs::read_to_string(&path).unwrap();
                        fs::write(&path, format!("{}\n\n{w}\n", was.trim_end())).unwrap();
                    },
                    Op::RenameElsewhere(i) => if let Some(i) = pick(&s, &i)
                        && !s.notes[i].dirty
                        && let Some(path) = s.notes[i].path.clone()
                        && path.exists()
                        && s.notes[i].key.is_some()
                    {
                        let key = s.notes[i].key;
                        renames += 1;
                        let to = path.with_file_name(format!("Renamed {renames}.md"));
                        fs::rename(&path, &to).unwrap();
                        s.rescan();
                        let moved = s.notes.iter().find(|n| n.path.as_deref() == Some(to.as_path()));
                        // Its text is its own (every note has its own words),
                        // so the replica knows it by them.
                        proptest::prop_assert_eq!(moved.and_then(|n| n.key), key);
                    },
                    Op::Rescan => { s.rescan(); }
                    Op::Restart | Op::LoseReplica => {
                        s.save_all().unwrap();
                        let keys: Vec<(PathBuf, Option<Key>)> = s.notes.iter().filter_map(|n| Some((n.path.clone()?, n.key))).collect();
                        drop(s);
                        let lose = matches!(op, Op::LoseReplica);
                        if lose {
                            let _ = fs::remove_dir_all(dir.with_extension("replica"));
                        }
                        s = Store::open(dir.clone()).unwrap();
                        if !lose {
                            for (path, key) in keys {
                                let now = s.notes.iter().find(|n| n.path.as_deref() == Some(path.as_path())).and_then(|n| n.key);
                                proptest::prop_assert_eq!(now, key, "{:?}", path);
                            }
                        }
                    }
                    Op::TrashAndBack(i) => if let Some(i) = pick(&s, &i)
                        && !s.notes[i].dirty
                        && let Some(path) = s.notes[i].path.clone()
                        && path.exists()
                    {
                        let (name, folder) = (file_name(&path), s.notes[i].folder.clone());
                        if let Some(gone) = s.trash(i).unwrap() {
                            s.restore(&gone, &name, &folder).unwrap();
                        }
                    },
                }
            }
            s.save_all().unwrap();
            let all = all_text(&dir);
            for w in &typed {
                proptest::prop_assert!(all.contains(w.as_str()), "{w} lost");
            }
            drop(s);
            let _ = fs::remove_dir_all(dir.with_extension("replica"));
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn with_nothing_to_merge_from_both_versions_are_kept() {
        let dir = temp_dir("conflict-plain");
        let mut s = Store::open(dir.clone()).unwrap();
        s.replica = None;
        let path = s.notes[0].path.clone().unwrap();
        s.notes[0].doc.block_mut(0).text_mut().unwrap().push_str(" And here.");
        s.notes[0].touch();
        edit_elsewhere(&path, "# Welcome to Carnet\n\nChanged there again, longer.\n");
        let Saved::Conflict(mine) = s.save(0, true).unwrap() else { panic!("no conflict") };
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# Welcome to Carnet\n\nChanged there again, longer.\n"
        );
        let copy = s.notes[mine].path.clone().unwrap();
        assert!(fs::read_to_string(copy).unwrap().contains("And here."));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_note_keeps_its_key_across_runs_renames_and_the_trash() {
        let dir = temp_dir("keys");
        let s = Store::open(dir.clone()).unwrap();
        let key = s.notes[0].key.expect("the welcome note has a key");
        let path = s.notes[0].path.clone().unwrap();
        // Renamed in another app, while closed.
        drop(s);
        fs::rename(&path, dir.join("Renamed elsewhere.md")).unwrap();
        let mut s = Store::open(dir.clone()).unwrap();
        assert_eq!(s.notes[0].key, Some(key));
        // Moved to a folder here, trashed, put back.
        s.create_folder("", "Archive").unwrap();
        s.move_note(0, "Archive").unwrap();
        let gone = s.trash(0).unwrap().unwrap();
        let back = s.restore(&gone, "Renamed elsewhere.md", "Archive").unwrap();
        assert_eq!(s.notes[back].key, Some(key));
        let replica = s.replica.as_ref().unwrap();
        assert_eq!(replica.entry(key).unwrap().path, "Archive/Renamed elsewhere.md");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rescan_follows_the_folder() {
        let dir = temp_dir("rescan");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::write(dir.join("From elsewhere.md"), "# From elsewhere\n\nhi\n").unwrap();
        assert!(s.rescan());
        assert_eq!(s.notes.len(), 2);
        fs::remove_file(dir.join("From elsewhere.md")).unwrap();
        assert!(s.rescan());
        assert_eq!(s.notes.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 10,000 notes (`CARNET_SCALE` to try another number): put in the
    /// vault, compared with it again as sync does every second, and the
    /// folder looked at again as when the window comes to the front, then
    /// with files new to it. Each takes time as the notes grow, not as
    /// their square: the bounds are many times what it takes, in a debug
    /// build, and far below what the square of 10,000 took.
    #[test]
    fn ten_thousand_notes_stay_quick() {
        let n: usize = std::env::var("CARNET_SCALE").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000);
        let dir = temp_dir("scale");
        fs::create_dir_all(dir.join("Bulk")).unwrap();
        for i in 0..n {
            fs::write(dir.join("Bulk").join(format!("Note {i}.md")), format!("# Note {i}\n\nWords of note {i}.\n")).unwrap();
        }
        let timed = |label: &str, f: &mut dyn FnMut()| {
            let t0 = std::time::Instant::now();
            f();
            let took = t0.elapsed();
            println!("{n} notes, {label}: {took:?}");
            took
        };
        let mut s = None;
        timed("open", &mut || s = Some(Store::open(dir.clone()).unwrap()));
        let mut s = s.unwrap();
        assert_eq!(s.notes.len(), n);
        let first = timed("first reconcile, every place written", &mut || {
            s.reconcile(true).unwrap();
        });
        assert_eq!(s.replica.as_ref().unwrap().vault().layout().notes.len(), n);
        let again = timed("reconcile again, nothing new", &mut || {
            assert!(!s.reconcile(true).unwrap());
        });
        let rescan = timed("rescan, nothing new", &mut || assert!(!s.rescan()));
        for i in 0..40 {
            fs::write(dir.join("Bulk").join(format!("New {i}.md")), format!("# New {i}\n")).unwrap();
        }
        let new = timed("rescan, 40 new", &mut || assert!(s.rescan()));
        assert_eq!(s.notes.len(), n + 40);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(dir.with_extension("replica"));
        if n >= 10_000 {
            let secs = Duration::from_secs;
            assert!(first < secs(20), "first reconcile took {first:?}");
            assert!(again < secs(3), "reconcile took {again:?}");
            assert!(rescan < secs(2) && new < secs(2), "rescan took {rescan:?}, {new:?}");
        }
    }

    #[test]
    fn quitting_does_not_write_blank_notes() {
        let dir = temp_dir("blank");
        let mut s = Store::open(dir.clone()).unwrap();
        s.notes.push(Note::new("", Doc::new(vec![Block::text("")])));
        s.save_all().unwrap();
        let files = fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "md"))
            .count();
        assert_eq!(files, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stems_match_without_case() {
        assert!(same_stem("Äpfel", "äpfel"));
    }

    #[test]
    fn a_folder_renamed_takes_its_subfolders_notes_and_pins() {
        let dir = temp_dir("rename-folder");
        let mut s = Store::open(dir.clone()).unwrap();
        let work = s.create_folder("", "Work").unwrap();
        let plans = s.create_folder(&work, "Plans").unwrap();
        s.create_folder("", "Home").unwrap();
        for (title, folder) in [("Trip", &work), ("Q4", &plans)] {
            s.notes.push(Note::new(title, Doc::new(vec![Block::text("x")])));
            let i = s.notes.len() - 1;
            s.notes[i].folder = folder.clone();
            s.notes[i].pinned = title == "Q4";
            s.notes[i].touch();
            s.save(i, true).unwrap();
        }
        s.save_pins().unwrap();
        assert_eq!(s.rename_folder("Work", "Job: old").unwrap(), "Job- old");
        assert_eq!(s.folders, ["Home", "Job- old", "Job- old/Plans"]);
        assert!(dir.join("Job- old").join("Plans").join("Q4.md").exists());
        assert!(!dir.join("Work").exists());
        let q4 = s.notes.iter().find(|n| n.title == "Q4").unwrap();
        assert_eq!(q4.folder, "Job- old/Plans");
        assert_eq!(q4.path.as_deref(), Some(dir.join("Job- old").join("Plans").join("Q4.md").as_path()));
        // Read again from disk: the same, the pin kept.
        let again = Store::open(dir.clone()).unwrap();
        assert_eq!(again.folders, s.folders);
        assert!(again.notes.iter().find(|n| n.title == "Q4").is_some_and(|n| n.pinned));
        // A subfolder renames in its parent; a taken name is refused; the
        // same name is nothing to do; a change of case is a rename.
        assert_eq!(s.rename_folder("Job- old/Plans", "Ideas").unwrap(), "Job- old/Ideas");
        assert!(s.rename_folder("Home", "Job- old").is_err());
        assert_eq!(s.rename_folder("Home", "Home").unwrap(), "Home");
        assert_eq!(s.rename_folder("Home", "home").unwrap(), "home");
        assert!(s.folders.contains(&"home".to_string()));
        assert!(s.rename_folder("home", "attachments").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_move_stops_when_the_external_edit_cannot_be_read() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Trip.md");
        fs::write(&path, "# Trip\n\nOriginal").unwrap();
        let mut store = Store::open_with(root.path().to_owned(), None).unwrap();
        let folder = store.create_folder("", "Work").unwrap();
        fs::write(&path, [0xff]).unwrap();
        assert!(store.move_note(0, &folder).is_err());
        assert_eq!(store.notes[0].path.as_ref(), Some(&path));
        assert_eq!(fs::read(path).unwrap(), [0xff]);
    }

    #[test]
    fn moving_a_note_keeps_its_files_linked_on_disk_and_in_the_editor() {
        let root = tempfile::tempdir().unwrap();
        let link = "[Plan](attachments/Plan.pdf)";
        fs::write(root.path().join("Trip.md"), format!("# Trip\n\n{link}\n")).unwrap();
        let mut store = Store::open_with(root.path().to_owned(), None).unwrap();
        store.create_folder("", "Work").unwrap();
        for (folder, expected) in [("Work", "[Plan](../attachments/Plan.pdf)"), ("", link)] {
            store.move_note(0, folder).unwrap();
            let note = &store.notes[0];
            assert!(note.markdown().contains(expected), "in {folder:?} got {:?}", note.markdown());
            assert!(fs::read_to_string(note.path.as_ref().unwrap()).unwrap().contains(expected));
        }
    }

    #[test]
    fn the_same_history_is_used_before_creation_and_while_the_folder_is_away() {
        let root = tempfile::tempdir_in(".").unwrap();
        let dir = PathBuf::from(root.path().file_name().unwrap()).join("notes").join("Work");
        let first = replica_location(root.path(), &dir);
        fs::create_dir_all(&dir).unwrap();
        let normal = replica_location(root.path(), &dir);
        assert_eq!(first, normal);
        fs::rename(&dir, root.path().join("away")).unwrap();
        assert_eq!(replica_location(root.path(), &dir), normal);
    }

    #[test]
    fn recovering_a_nested_note_keeps_its_library_folder() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        let sub = dir.join("Work").join("Plans");
        fs::create_dir_all(&sub).unwrap();
        let path = sub.join("Trip.md");
        fs::write(&path, "# Trip\n\nOriginal").unwrap();
        drop(Store::open(dir.clone()).unwrap());
        fs::write(&path, [0xff]).unwrap();
        let mut store = Store::open(dir).unwrap();
        let copy = store.recover_synced_copy(&path).unwrap();
        assert_eq!(store.notes[copy].folder, "Work/Plans");
        assert_eq!(fs::read(&path).unwrap(), [0xff]);
    }

    #[test]
    fn a_move_keeps_an_edit_made_elsewhere_and_attachments_is_not_a_folder() {
        let dir = temp_dir("move-ext");
        let mut s = Store::open(dir.clone()).unwrap();
        s.notes.push(Note::new("Trip", Doc::new(vec![Block::text("old")])));
        let i = s.notes.len() - 1;
        s.notes[i].touch();
        s.save(i, true).unwrap();
        // A sync writes a newer version while Carnet is in front.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(dir.join("Trip.md"), "# Trip\n\nNEW FROM SYNC\n").unwrap();
        let work = s.create_folder("", "Work").unwrap();
        s.move_note(i, &work).unwrap();
        let moved = fs::read_to_string(dir.join("Work").join("Trip.md")).unwrap();
        assert!(moved.contains("NEW FROM SYNC"), "{moved}");
        assert!(s.notes[i].doc.contains("new from sync"), "and in memory");
        assert_eq!(s.notes[i].folder, "Work");
        assert!(s.create_folder("", "Attachments").is_err());
        assert!(s.create_folder("Work", "Attachments").is_err(), "at any depth");
        let _ = fs::remove_dir_all(&dir);
    }

    /// An export from Apple Notes, as its Markdown export lays it out: a
    /// folder of notes with an `Attachments` folder beside them, linked
    /// by `Attachments/…` with spaces as `%20`.
    fn apple_export(dir: &Path) {
        let ex = dir.join("Archive");
        let at = ex.join("Attachments");
        fs::create_dir_all(&at).unwrap();
        for f in ["IMG_0412.jpeg", "Tram ride.jpeg", "Boarding pass.pdf", "New Recording.m4a", "Unlinked.png", "odd.png"] {
            fs::write(at.join(f), format!("bytes of {f}")).unwrap();
        }
        fs::write(at.join(".DS_Store"), "finder").unwrap();
        fs::write(
            ex.join("Trip to Lisbon.md"),
            "# Trip to Lisbon\n\nUp to the castle.\n\n![](Attachments/IMG_0412.jpeg)\n\n![The tram](Attachments/Tram%20ride.jpeg)\n\nTickets: [Boarding pass.pdf](Attachments/Boarding%20pass.pdf)\n",
        )
        .unwrap();
        fs::write(ex.join("Recipes.md"), "# Recipes\n\n- [ ] eggs\n\n<img src=\"Attachments/IMG_0412.jpeg\" width=\"300\">\n").unwrap();
        fs::write(ex.join("Voice memo.md"), "# Voice memo\n\n[New Recording.m4a](<Attachments/New Recording.m4a>)\n").unwrap();
        // Named twice: by a link, and in words, which can't follow.
        fs::write(ex.join("Odd.md"), "# Odd\n\n![](Attachments/odd.png)\n\nIt is Attachments/odd.png.\n").unwrap();
    }

    #[test]
    fn gathering_leaves_files_named_only_in_examples_in_place() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Archive");
        let files = dir.join("Attachments");
        fs::create_dir_all(&files).unwrap();
        for name in ["sample.png", "real.png"] { fs::write(files.join(name), name).unwrap(); }
        let text = "# Guide\n\n```md\n![](Attachments/sample.png)\n```\n\n![](Attachments/real.png)\n";
        let path = dir.join("Guide.md");
        fs::write(&path, text).unwrap();
        let mut s = Store::open_with(root.path().to_owned(), None).unwrap();
        assert_eq!(s.gather_pictures().files, 1);
        assert!(files.join("sample.png").exists());
        assert_eq!(fs::read_to_string(path).unwrap(), text.replace("Attachments/real", "../attachments/real"));
    }

    #[test]
    fn an_exports_attachments_are_pictures_not_a_folder_and_gather_once() {
        let dir = temp_dir("gather");
        let mut s = Store::open(dir.clone()).unwrap();
        // A picture of that name already there: not written over.
        fs::create_dir_all(dir.join(ATTACHMENTS)).unwrap();
        fs::write(dir.join(ATTACHMENTS).join("IMG_0412.jpeg"), "mine").unwrap();
        apple_export(&dir);
        s.rescan();
        assert_eq!(s.folders, ["Archive"], "Attachments is no folder of notes");
        assert_eq!(s.picture_folders, ["Archive/Attachments"]);
        let trip = |s: &Store| s.notes.iter().position(|n| n.title == "Trip to Lisbon").unwrap();
        // Shown from where they are, before anything moves.
        let src = |s: &Store, i: usize| match &s.notes[i].doc.blocks()[1].kind {
            Kind::Image { src, .. } => src.clone(),
            k => panic!("{k:?}"),
        };
        assert!(s.resolve("Archive", &src(&s, trip(&s))).unwrap().exists());

        let g = s.gather_pictures();
        assert_eq!((g.files, g.pictures), (4, 2), "{g:?}");
        assert_eq!(g.notes.len(), 3);
        let pics = dir.join(ATTACHMENTS);
        assert_eq!(fs::read_to_string(pics.join("IMG_0412.jpeg")).unwrap(), "mine", "never written over");
        assert_eq!(fs::read_to_string(pics.join("IMG_0412-2.jpeg")).unwrap(), "bytes of IMG_0412.jpeg");
        assert!(pics.join("Tram-ride.jpeg").exists() && pics.join("Boarding-pass.pdf").exists() && pics.join("New-Recording.m4a").exists());
        let read = |n: &str| fs::read_to_string(dir.join("Archive").join(n)).unwrap();
        assert_eq!(
            read("Trip to Lisbon.md"),
            "# Trip to Lisbon\n\nUp to the castle.\n\n![](../attachments/IMG_0412-2.jpeg)\n\n![The tram](../attachments/Tram-ride.jpeg)\n\nTickets: [Boarding pass.pdf](../attachments/Boarding-pass.pdf)\n"
        );
        assert!(read("Recipes.md").contains("<img src=\"../attachments/IMG_0412-2.jpeg\" width=\"300\">"));
        assert!(read("Voice memo.md").contains("](<../attachments/New-Recording.m4a>)"));
        assert!(s.resolve("Archive", &src(&s, trip(&s))).unwrap().exists(), "the note in memory follows");
        // What no note links to, and what one names in a way that can't
        // follow, stay; so does their folder.
        let ex = dir.join("Archive").join("Attachments");
        assert!(ex.join("Unlinked.png").exists() && ex.join("odd.png").exists());
        assert!(!ex.join("IMG_0412.jpeg").exists() && !ex.join("Tram ride.jpeg").exists());
        assert!(read("Odd.md").contains("![](Attachments/odd.png)"));
        // Once: nothing more to do.
        assert_eq!(s.gather_pictures(), Gathered::default());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A Markdown file from elsewhere (dropped on the window) comes in as a
    /// note: copied, under its own name or the next one free, the pictures
    /// and files beside it that it links to, a script among them,
    /// brought into the attachments folder (once, however often named)
    /// and its links and embeds following them; a web picture and a
    /// missing one stay as written. What isn't UTF-8, or is too big to be a note,
    /// stays out, and nothing of it is left behind.
    #[test]
    fn a_markdown_file_from_elsewhere_comes_in_as_a_note() {
        let (dir, out) = (temp_dir("import"), temp_dir("import-src"));
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(out.join("img")).unwrap();
        fs::write(out.join("img").join("Sea view.png"), "a sea").unwrap();
        fs::write(out.join("leaf.png"), "a leaf").unwrap();
        fs::write(out.join("Plan.pdf"), "%PDF").unwrap();
        fs::write(out.join("run.sh"), "echo").unwrap();
        let text = "# Trip\n\n![The sea](img/Sea%20view.png)\n\nAgain <img src=\"img/Sea view.png\" width=\"200\">\n\n[Plan](<Plan.pdf>), [run](run.sh), ![](https://example.com/x.png), ![](gone.png)\n\n![[leaf.png|300]]\n";
        fs::write(out.join("Trip.md"), text).unwrap();
        let work = s.create_folder("", "Work").unwrap();
        fs::write(dir.join("Work").join("Trip.md"), "# Mine\n").unwrap();
        s.rescan();
        let before = s.notes.len();

        let i = s.import_note(&work, &out.join("Trip.md")).unwrap();
        assert_eq!((s.notes[i].title.as_str(), s.notes[i].folder.as_str()), ("Trip", "Work"));
        assert_eq!(s.notes[i].path.as_deref(), Some(dir.join("Work").join("Trip 2.md").as_path()), "the name taken: the next one");
        assert_eq!(fs::read_to_string(dir.join("Work").join("Trip.md")).unwrap(), "# Mine\n");
        assert_eq!(
            fs::read_to_string(dir.join("Work").join("Trip 2.md")).unwrap(),
            "# Trip\n\n![The sea](../attachments/Sea-view.png)\n\nAgain <img src=\"../attachments/Sea-view.png\" width=\"200\">\n\n[Plan](<../attachments/Plan.pdf>), [run](../attachments/run.sh), ![](https://example.com/x.png), ![](gone.png)\n\n![[attachments/leaf.png|300]]\n"
        );
        let pics = dir.join(ATTACHMENTS);
        assert_eq!(fs::read_to_string(pics.join("Sea-view.png")).unwrap(), "a sea");
        assert!(pics.join("leaf.png").is_file() && pics.join("Plan.pdf").is_file() && pics.join("run.sh").is_file());
        assert!(!pics.join("Sea-view-2.png").exists() && !pics.join("run.png").exists());
        assert_eq!(fs::read_to_string(out.join("Trip.md")).unwrap(), text, "copied, not moved or changed");
        assert!(out.join("img").join("Sea view.png").exists());
        assert!(s.resolve("Work", "../attachments/Sea-view.png").unwrap().is_file());
        assert!(s.notes[i].key.is_some(), "kept in the replica, to sync");

        // `.markdown` too, a `.md` here; no heading, titled by its name.
        fs::write(out.join("Ideas.markdown"), "just words\n").unwrap();
        let j = s.import_note("", &out.join("Ideas.markdown")).unwrap();
        assert_eq!(s.notes[j].title, "Ideas");
        assert!(dir.join("Ideas.md").is_file());
        assert!(is_markdown(Path::new("a.MD")) && is_markdown(Path::new("b.markdown")) && !is_markdown(Path::new("c.txt")));

        // Not UTF-8, or too big: nothing comes in.
        fs::write(out.join("Bad.md"), [0xff, 0xfe, b'x']).unwrap();
        let e = s.import_note("", &out.join("Bad.md")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(plain_error(&e).contains("UTF-8"), "{e}");
        fs::File::create(out.join("Big.md")).unwrap().set_len(IMPORT_MOST + 1).unwrap();
        assert!(plain_error(&s.import_note("", &out.join("Big.md")).unwrap_err()).contains("too big"));
        assert!(s.import_note("", &out.join("Nowhere.md")).is_err());
        assert!(!dir.join("Bad.md").exists() && !dir.join("Big.md").exists());
        assert_eq!(s.notes.len(), before + 2);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn import_leaves_attachment_examples_and_front_matter_alone() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("notes");
        let mut s = Store::open_with(dir.clone(), None).unwrap();
        let source = root.path().join("Guide.md");
        let text = concat!(
            "---\r\nexample: '[[sample.pdf]]'\r\n---\r\n\r\n# Guide 📝\r\n\r\n",
            "Try `![x](sample.pdf)` or ``![[sample.pdf|200]]`` and [open](real.pdf).\r\n\r\n",
            "~~~~md\r\n<img src=\"sample.pdf\">\r\n~~~\r\n[demo](real.pdf)\r\n~~~~\r\n\r\n",
            "```md\r\n![[sample.pdf]]\r\n```\r\n\r\n[[real.pdf|Read]]\r\n",
        );
        fs::write(&source, text).unwrap();
        fs::write(root.path().join("sample.pdf"), "example").unwrap();
        fs::write(root.path().join("real.pdf"), "document").unwrap();

        let i = s.import_note("Work", &source).unwrap();
        let expected = text.replace("[open](real.pdf)", "[open](../attachments/real.pdf)")
            .replace("[[real.pdf|Read]]", "[[attachments/real.pdf|Read]]");
        assert_eq!(fs::read_to_string(s.notes[i].path.as_ref().unwrap()).unwrap(), expected);
        assert_eq!(s.notes[i].markdown(), expected);
        assert_eq!(fs::read_to_string(&source).unwrap(), text);
        assert_eq!(fs::read_to_string(dir.join(ATTACHMENTS).join("real.pdf")).unwrap(), "document");
        assert!(!dir.join(ATTACHMENTS).join("sample.pdf").exists());
    }

    /// An Obsidian vault's embeds, `![[photo.png]]`: the pictures they find
    /// by name join the attachments folder, and the embeds stay embeds,
    /// named by the pictures' new paths. One whose new name another embed
    /// finds a picture by elsewhere stays where it is.
    #[test]
    fn obsidian_embeds_gather_and_stay_embeds() {
        let dir = temp_dir("gather-wiki");
        let mut s = Store::open(dir.clone()).unwrap();
        let (vault, at) = (dir.join("Vault"), dir.join("Vault").join("Attachments"));
        fs::create_dir_all(&at).unwrap();
        fs::create_dir_all(dir.join("Elsewhere")).unwrap();
        for f in ["photo.png", "beach.png", "sun.png"] {
            fs::write(at.join(f), format!("bytes of {f}")).unwrap();
        }
        fs::write(dir.join("Elsewhere").join("sun.png"), "another sun").unwrap();
        let trip = "# Trip\n\n![[photo.png]]\n\n![[Attachments/beach.png|300]]\n\nSee [[photo.png]] too.\n\n![[Attachments/sun.png]]\n";
        fs::write(vault.join("Trip.md"), trip).unwrap();
        // Finds the other sun by its name: the shortest path.
        fs::write(dir.join("Sky.md"), "# Sky\n\n![[sun.png|the sun]]\n").unwrap();
        s.rescan();
        assert_eq!(s.picture_folders, ["Vault/Attachments"]);
        let shown = s.files_in_use();
        assert!(["Vault/Attachments/photo.png", "Vault/Attachments/beach.png", "Elsewhere/sun.png"].iter().all(|p| shown.contains(*p)), "{shown:?}");
        assert_eq!(s.picture_file("Vault", "photo.png", true), Some(at.join("photo.png")));

        let g = s.gather_pictures();
        assert_eq!((g.files, g.pictures, g.notes.len()), (2, 2, 1), "{g:?}");
        let pics = dir.join(ATTACHMENTS);
        assert_eq!(fs::read_to_string(pics.join("photo.png")).unwrap(), "bytes of photo.png");
        assert_eq!(fs::read_to_string(pics.join("beach.png")).unwrap(), "bytes of beach.png");
        assert_eq!(
            fs::read_to_string(vault.join("Trip.md")).unwrap(),
            "# Trip\n\n![[attachments/photo.png]]\n\n![[attachments/beach.png|300]]\n\nSee [[attachments/photo.png]] too.\n\n![[Attachments/sun.png]]\n"
        );
        assert!(at.join("sun.png").exists() && !pics.join("sun.png").exists(), "the sky's sun would be found in its place");
        assert_eq!(fs::read_to_string(dir.join("Sky.md")).unwrap(), "# Sky\n\n![[sun.png|the sun]]\n");
        // Shown from where they are now, by the note in memory too.
        let i = s.notes.iter().position(|n| n.title == "Trip").unwrap();
        let Kind::Image { src, wiki: true, .. } = &s.notes[i].doc.blocks()[0].kind else { panic!() };
        assert_eq!(s.picture_file("Vault", src, true), Some(pics.join("photo.png")));
        assert_eq!(s.picture_file("", "sun.png", true), Some(dir.join("Elsewhere").join("sun.png")));
        assert_eq!(s.gather_pictures(), Gathered::default());

        // Moved to another folder, an embed found beside the note, that
        // would find another picture from there, is named by its path from
        // the notes folder; the others are found as before.
        fs::write(vault.join("here.png"), "here").unwrap();
        fs::create_dir_all(dir.join("Deep")).unwrap();
        fs::write(dir.join("Deep").join("here.png"), "another").unwrap();
        fs::write(vault.join("Beside.md"), "# Beside\n\n![[here.png]]\n\n![[photo.png]]\n").unwrap();
        s.rescan();
        let i = s.notes.iter().position(|n| n.title == "Beside").unwrap();
        s.move_note(i, "").unwrap();
        assert_eq!(fs::read_to_string(dir.join("Beside.md")).unwrap(), "# Beside\n\n![[Vault/here.png]]\n\n![[photo.png]]\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gathering_waits_for_a_notes_edits_and_takes_an_emptied_folder_away() {
        let dir = temp_dir("gather-wait");
        let mut s = Store::open(dir.clone()).unwrap();
        let at = dir.join("Lisbon").join("attachments");
        fs::create_dir_all(&at).unwrap();
        fs::write(at.join("a b.png"), "pic").unwrap();
        fs::write(at.join(".DS_Store"), "finder").unwrap();
        fs::write(dir.join("Lisbon").join("Day.md"), "# Day\n\n![|left|300](attachments/a%20b.png)\n").unwrap();
        s.rescan();
        let i = s.notes.iter().position(|n| n.title == "Day").unwrap();
        s.notes[i].doc.push(Block::text("typing"));
        s.notes[i].touch();
        assert_eq!(s.gather_pictures().files, 0, "edits not saved: it waits");
        assert!(at.join("a b.png").exists());
        s.save(i, false).unwrap();
        assert_eq!(s.gather_pictures().files, 1);
        assert!(!at.exists(), "emptied, gone");
        assert!(dir.join(ATTACHMENTS).join("a-b.png").exists());
        let md = fs::read_to_string(dir.join("Lisbon").join("Day.md")).unwrap();
        assert!(md.contains("![|left|300](../attachments/a-b.png)") && md.contains("typing"), "{md}");
        assert_eq!(s.folders, ["Lisbon"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_of_files_that_arent_notes_is_not_listed_and_goes_to_the_trash_whole() {
        let dir = temp_dir("asset-folders");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join("Scans")).unwrap();
        fs::write(dir.join("Scans").join("receipt.pdf"), "pdf").unwrap();
        fs::create_dir_all(dir.join("Work").join("Attachments")).unwrap();
        fs::write(dir.join("Work").join("Plan.md"), "# Plan\n").unwrap();
        fs::write(dir.join("Work").join("budget.xlsx"), "x").unwrap();
        s.rescan();
        s.create_folder("", "Empty").unwrap();
        assert_eq!(s.folders, ["Empty", "Work"], "a folder of files only, and an empty Attachments, aren't folders of notes");
        // Made here, then a file put in it from the Finder: it can't just
        // be removed, and isn't half-removed trying.
        let f = s.create_folder("", "Trip").unwrap();
        fs::create_dir_all(dir.join("Trip").join("Attachments")).unwrap();
        fs::write(dir.join("Trip").join("Attachments").join("x.png"), "pic").unwrap();
        fs::write(dir.join("Trip").join(".DS_Store"), "finder").unwrap();
        assert!(s.folder_is_empty(&f) && s.folder_has_files(&f));
        let e = s.delete_folder(&f).unwrap_err();
        assert_eq!(plain_error(&e), "the folder has files in it that aren't notes");
        assert!(dir.join("Trip").join("Attachments").join("x.png").exists());
        let gone = s.trash_folder(&f).unwrap();
        assert!(gone.join("Attachments").join("x.png").exists(), "in the trash, whole");
        assert!(!s.folders.contains(&f));
        // Nothing in it but an empty folder of pictures: removed.
        let g = s.create_folder("", "Bare").unwrap();
        fs::create_dir_all(dir.join("Bare").join("Attachments")).unwrap();
        assert!(!s.folder_has_files(&g));
        s.delete_folder(&g).unwrap();
        assert!(!dir.join("Bare").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn link_targets_are_found_as_written() {
        let md = "a ![x](p q.png) [t](<a b.pdf>) [u](x.md \"title\") ![](f(1).png) <img src=\"s.png\"> [](<>)";
        let found: Vec<&str> = link_targets(md).into_iter().map(|r| &md[r]).collect();
        assert_eq!(found, ["p q.png", "a b.pdf", "x.md", "f(1).png", "s.png"]);
        assert_eq!(encode_src("../attachments/a b(1).png"), "../attachments/a%20b%281%29.png");
        assert_eq!(key_under(Path::new("/n"), Path::new("/n/A/../B/./C.png")).as_deref(), Some("b/c.png"));
        assert_eq!(key_under(Path::new("/n"), Path::new("/m/x.png")), None);
    }

    #[test]
    fn a_link_to_a_file_beside_the_notes_opens_it_and_a_program_asks_first() {
        let dir = temp_dir("file-links");
        let s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join("attachments")).unwrap();
        fs::create_dir_all(dir.join("Archive")).unwrap();
        fs::write(dir.join("attachments").join("Boarding pass.pdf"), "pdf").unwrap();
        fs::write(dir.join("attachments").join("run.command"), "#!/bin/sh").unwrap();
        let pdf = s.linked_file("Archive", "../attachments/Boarding%20pass.pdf").expect("found from a folder");
        assert!(!could_run(&pdf));
        assert!(could_run(&s.linked_file("", "attachments/run.command").unwrap()), "asked about first");
        // Whatever its case; and one with no kind, source code, a page,
        // a note, opens without a word.
        for name in ["x.COMMAND", "x.sh", "x.app", "x.terminal", "x.tool", "x.jar", "x.exe", "x.bat", "x.ps1", "x.webloc", "x.fileloc", "x.scpt", "x.pkg", "x.dmg", "x.py"] {
            assert!(could_run(Path::new(name)), "{name}");
        }
        for name in ["x.PDF", "x.png", "x.m4a", "x.mov", "x.md", "README", "main.rs", "x.html", "x.svg", "x.docm", "x.txt"] {
            assert!(!could_run(Path::new(name)), "{name}");
        }
        // On a Mac or Linux, a script with no kind marked as a program.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tool = dir.join("attachments").join("tool");
            fs::write(&tool, "#!/bin/sh").unwrap();
            assert!(!could_run(&tool));
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(could_run(&tool));
        }
        assert_eq!(s.linked_file("", "example.com"), None, "a web address");
        assert_eq!(s.linked_file("", "attachments/gone.pdf"), None);
        let outside = format!("carnet-outside-{}.pdf", std::process::id());
        fs::write(dir.parent().unwrap().join(&outside), "pdf").unwrap();
        assert_eq!(s.linked_file("", &format!("../{outside}")), None, "not outside the notes folder");
        let _ = fs::remove_file(dir.parent().unwrap().join(&outside));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A picture on another computer, as a note's text may name it (a
    /// share, `file://` to one, a folder mounted from the network when
    /// looked in), resolves to nothing: never looked at, shown as not
    /// found. One on this computer, by its full path, still resolves.
    #[test]
    fn a_picture_on_another_computer_is_never_looked_at() {
        let dir = temp_dir("network");
        let s = Store::open(dir.clone()).unwrap();
        for src in [
            r"\\host\share\x.png",
            "//host/share/x.png",
            r"\\?\UNC\host\share\x.png",
            r"\\?\C:\x.png",
            r"\\.\pipe\x",
            r"file://\\host\share\x.png",
            "file:////host/share/x.png",
            "file://///host/share/x.png",
            "%5C%5Chost%5Cshare%5Cx.png",
            "/net/host/share/x.png",
            "/Network/Servers/host/x.png",
            "file:///net/host/x.png",
            // Climbed to from the notes folder: `/net` on a Mac or Linux,
            // and on Windows `C:\net`, a folder like any other.
            #[cfg(unix)]
            "../../../../../../../../../../net/host/x.png",
        ] {
            assert_eq!(s.resolve("", src), None, "{src}");
            assert_eq!(s.picture_file("", src, false), None, "{src}");
        }
        assert!(is_web("https://e.com/x.png") && !is_web(r"\\host\x.png"));
        #[cfg(unix)]
        assert_eq!(s.resolve("", "/Users/me/x.png"), Some(PathBuf::from("/Users/me/x.png")));
        assert_eq!(s.resolve("Home", "x.png"), Some(dir.join("Home").join("x.png")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn errors_in_plain_words() {
        let e = io::Error::from_raw_os_error(if cfg!(windows) { 145 } else if cfg!(target_os = "macos") { 66 } else { 39 });
        assert_eq!(plain_error(&e), "there are still files in it");
        assert_eq!(plain_error(&io::Error::other("the folder still has notes in it")), "the folder still has notes in it");
    }
}
