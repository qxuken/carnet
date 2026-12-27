//! Files between devices (docs/SYNC.md §4): the files in the notes
//! folder's `attachments/`, Carnet's own, each a sealed blob on the server
//! by its id, and the vault doc saying which file is at which path. Any
//! other file a note shows or links to is the user's, and stays on its device
//! (store_owned.rs).
//!
//! A file here and not in the vault is offered; the server says
//! whether it lacks it, and if so it is sent. Only once the server has it
//! does the vault say the path holds it, so a device never asks for a
//! file not there yet. A file in the vault and not here is fetched,
//! opened (it must be the file its id names), and written.
//!
//! A file goes when the last note showing it is deleted forever
//! (`Store::delete_forever`): its path dropped in the vault, and the server
//! told it may drop it. Dropped on another device, its file here goes too,
//! unless a note here shows it: then it's wanted, and offered again, which
//! keeps it on the server.
//!
//! The index beside the replica (`pictures.txt`) caches file ids by
//! path, size and modified time. An unchanged entry is checked again
//! after reopening, one per tick. Cached ids never update the vault.
//!
//! A file's id is made under the account's vault key, and the notes
//! folder (its replica, this index) outlives an account: set up anew, with
//! another server or afresh, its files have other ids there, and none of
//! them is on that server yet. So the index says whose ids it holds, and
//! one made under another key is started again: every file hashed
//! anew, offered, and named in the vault by its new id.
//!
//! A Carnet before this one synced the pictures beside notes too. What it
//! named of those in the vault is let go (dropped there, so the server
//! may drop it); the files stay where they are, the user's.
//!
//! Every file of `attachments/` syncs ([`syncs`]), of any kind: a
//! program, a script or a shortcut a note links to as well as a picture
//! or a PDF. Files but pictures are named in a map of the vault's own
//! (vault.rs), as a Carnet from before them would let them go in the
//! pictures'; one that knew fewer kinds reads the others as not there,
//! and leaves them be. What comes is marked as from elsewhere
//! ([`quarantine`]), as a download is: on macOS the Finder and Gatekeeper
//! ask before opening it, on Windows SmartScreen asks before running it
//! and Office opens it in Protected View. It's written as a plain file,
//! never one a Mac or Linux would run for its mode; and a link to one
//! that could run asks before it opens (`store::could_run`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use carnet_sync::crypto::{BlobId, MAX_BLOB, Random};
use carnet_sync::session::{Event, Session};

use crate::store::{Store, is_owned};

/// Whether a path from the notes folder is one sync puts up or brings
/// down: Carnet's ([`is_owned`]), of any kind, but for one being written
/// (a name the attachments folder's listing leaves out, and would ask
/// for again and again).
pub fn syncs(rel: &str) -> bool {
    is_owned(rel) && !rel.to_ascii_lowercase().ends_with(".tmp-carnet")
}

/// A file come by sync, written at `path`: whole or not at all, and
/// on macOS marked as from elsewhere before it's there to open.
fn write_received(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    crate::store::write_attachment(path, bytes, quarantine)
}

/// Marks a file as come from elsewhere (macOS's `com.apple.quarantine`,
/// as a browser marks a download), so the Finder asks before opening it.
/// Not marked, it's still a file; so a failure is let be.
#[cfg(target_os = "macos")]
pub fn quarantine(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn setxattr(path: *const std::ffi::c_char, name: *const std::ffi::c_char, value: *const std::ffi::c_void, size: usize, position: u32, options: std::ffi::c_int) -> std::ffi::c_int;
    }
    let Ok(p) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return };
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    // Flags (0081: from elsewhere, not yet opened), when, and by whom.
    let value = format!("0081;{secs:08x};Carnet;");
    // SAFETY: both names are NUL-terminated and live through the call;
    // the value is `value.len()` bytes, read only.
    unsafe {
        setxattr(p.as_ptr(), c"com.apple.quarantine".as_ptr(), value.as_ptr().cast(), value.len(), 0, 0);
    }
}

/// On Windows the mark is the Mark of the Web: a `Zone.Identifier`
/// stream beside the file, the Internet's zone, as a browser leaves on a
/// download, so Office opens a document in Protected View and Windows
/// warns before opening what it doubts. Not marked, it's still the file;
/// so a failure is let be (a disk without such streams, FAT).
#[cfg(windows)]
pub fn quarantine(path: &Path) {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    let _ = fs::write(PathBuf::from(stream), "[ZoneTransfer]\r\nZoneId=3\r\n");
}

/// Elsewhere there's no such mark: nothing to do.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn quarantine(_: &Path) {}

/// The index's first line: whose ids it holds ([`FileSync::mark`]).
const UNDER: &str = "under\t";

/// A file asked for and not come is asked again after this; one
/// offered and not answered, offered again.
const RETRY: Duration = Duration::from_secs(30);

/// A file the server held back (the account full, or read only) is
/// offered again after this, though nothing said there's room: room may
/// have been made without a word (files deleted on another device).
/// Said there's room ([`FileSync::retry`]), it's offered at once.
const HELD_AGAIN: Duration = Duration::from_secs(5 * 60);

/// A file whose sending failed is offered again after a wait: this
/// long the first time, twice as long each time after, up to
/// [`PUT_WAIT_MOST`]; back to the first once one goes.
const PUT_WAIT_FIRST: Duration = Duration::from_secs(15);
const PUT_WAIT_MOST: Duration = Duration::from_secs(5 * 60);

/// Why files wait when the server's file storage refuses them.
pub use carnet_sync::session::FILES_TURNED_AWAY as TURNED_AWAY;

/// Whether a failed send (`error`, as the transfer has it: `HTTP` and the
/// status, or other words) won't go however often it's tried: then why,
/// in words. None for a failure that passes (offline, a timeout, the
/// storage busy or down a while).
fn lasting(error: &str) -> Option<&'static str> {
    let code: u16 = error.strip_prefix("HTTP ")?.trim().parse().ok()?;
    ((400..500).contains(&code) && code != 408 && code != 429).then_some(TURNED_AWAY)
}

#[derive(Clone, Debug, PartialEq)]
struct Known {
    size: u64,
    /// Modified, in milliseconds since 1970.
    modified: u64,
    id: BlobId,
    /// The server has it.
    stored: bool,
    /// Only remembered while running. A copied or restored index must
    /// never count as evidence of the current bytes.
    checked: Option<Stamp>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stamp {
    Recent,
    Stable(i64, i64),
}

// MetadataExt::change_time isn't stable on Windows yet. Ask for the
// file's attributes alone, so a check doesn't read the whole attachment.
#[cfg(windows)]
fn change_time(path: &Path) -> Option<(i64, i64)> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FILE_READ_ATTRIBUTES, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let file = fs::File::options().access_mode(FILE_READ_ATTRIBUTES).open(path).ok()?;
    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: the file stays open and the output is a writable FILE_BASIC_INFO
    // with the size and alignment required by FileBasicInfo.
    let ok = unsafe {
        GetFileInformationByHandleEx(file.as_raw_handle(), FileBasicInfo,
            (&raw mut info).cast(), size_of::<FILE_BASIC_INFO>() as u32)
    };
    if ok == 0 || info.ChangeTime <= 0 { return None; }
    // FILETIME counts 100 ns intervals from 1601.
    Some((info.ChangeTime / 10_000_000 - 11_644_473_600, info.ChangeTime % 10_000_000 * 100))
}

// Two writes can land in the same filesystem clock tick, even when
// timestamps are reported in nanoseconds. Check recently written bytes
// again after that tick. On Unix ctime also catches a restored mtime.
fn stamp(_path: &Path, meta: &fs::Metadata) -> Stamp {
    #[cfg(unix)]
    let (secs, nanos) = {
        use std::os::unix::fs::MetadataExt;
        (meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(not(unix))]
    let modified = || {
        let time = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
        (time.as_secs() as i64, i64::from(time.subsec_nanos()))
    };
    #[cfg(windows)]
    let (secs, nanos) = change_time(_path).unwrap_or_else(modified);
    #[cfg(not(any(unix, windows)))]
    let (secs, nanos) = modified();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    if now.abs_diff(secs) <= 1 { Stamp::Recent } else { Stamp::Stable(secs, nanos) }
}

fn missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        && !crate::disk::needs_download(path)
}

#[derive(Default)]
pub struct FileSync {
    index: BTreeMap<String, Known>,
    /// A local replacement can supersede only the id it was based on.
    replacing: HashMap<String, BlobId>,
    /// Keep both copies when the vault and disk disagree unexpectedly.
    conflicts: BTreeSet<String>,
    problem: Option<String>,
    /// Whose ids the index holds: [`FileSync::mark`] of the session they
    /// were made in. `None` in an index from before it was kept.
    under: Option<String>,
    /// Where the index is kept; none in tests that don't keep it.
    file: Option<PathBuf>,
    /// Offered, and when: the server's word awaited.
    offered: HashMap<BlobId, Instant>,
    /// Wanted by the server, and being sent.
    sending: HashSet<BlobId>,
    /// Offered and held back by the server (the account full, or read
    /// only), and when: offered again once there's room.
    held: HashMap<BlobId, Instant>,
    /// Asked for, and when.
    asked: HashMap<BlobId, Instant>,
    /// The vault's files not here, by path, as the last round found
    /// them: on their way, unless given up ([`FileSync::coming`]).
    missing: HashMap<String, BlobId>,
    /// Asked for, and answered with nothing to show: the server hasn't
    /// it, or what came isn't the file its id names. Asked again all
    /// the same, in case; forgotten once it comes.
    gone: HashSet<BlobId>,
    /// A verified local copy returned after a failed download. Re-offer
    /// it to repair an absent server copy, then check the download.
    repairs: HashMap<BlobId, Instant>,
    /// A fetch's failure, as the transfer had it: whether it will last
    /// (a 4xx), until the session says the fetch failed.
    get_failed: HashMap<BlobId, bool>,
    /// Sent and failed: offered again once [`FileSync::put_after`].
    failed: HashSet<BlobId>,
    /// When those are offered again, and how long the wait was.
    put_after: Option<Instant>,
    put_wait: Duration,
    /// Why the files waiting wait, when it won't mend by itself
    /// ([`TURNED_AWAY`]): for Settings to say. Forgotten once one goes, or
    /// at a new login.
    held_why: Option<&'static str>,
    /// Dropped files a note shows again (a version brought back),
    /// asked for by the id they had: the paths each goes back to.
    reviving: HashMap<BlobId, Vec<String>>,
    /// The vault's files that aren't Carnet's let go this run.
    let_go: bool,
    /// Files written here from another device since last asked: the
    /// app shows them.
    pub arrived: bool,
}

pub fn hex(id: &BlobId) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<BlobId> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

fn millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl FileSync {
    /// With its index kept in `dir` (the replica's folder).
    pub fn open(dir: Option<&Path>) -> Self {
        let file = dir.map(|d| d.join("pictures.txt"));
        let mut p = FileSync { file, ..Default::default() };
        if let Some(text) = p.file.as_ref().and_then(|f| fs::read_to_string(f).ok()) {
            for line in text.lines() {
                if let Some(mark) = line.strip_prefix(UNDER) {
                    p.under = Some(mark.to_string());
                    continue;
                }
                let mut f = line.split('\t');
                let (Some(path), Some(size), Some(modified), Some(id), Some(stored)) = (f.next(), f.next(), f.next(), f.next(), f.next()) else {
                    continue;
                };
                let (Ok(size), Ok(modified), Some(id)) = (size.parse(), modified.parse(), unhex(id)) else { continue };
                // The optional last field names the vault entry a pending
                // upload may replace. Recheck both ids before publishing.
                if stored == "0" && let Some(old) = f.next().and_then(unhex) {
                    p.replacing.insert(path.to_string(), old);
                }
                p.index.insert(path.to_string(), Known { size, modified, id, stored: stored == "1", checked: None });
            }
        }
        p
    }

    fn keep(&self) {
        let Some(file) = &self.file else { return };
        // Its first line says whose ids these are; a Carnet from before
        // reads it as a line that isn't a file's, and skips it.
        let under = self.under.iter().map(|m| format!("{UNDER}{m}\n"));
        let text: String = under
            .chain(
                self.index
                    .iter()
                    .filter(|(p, _)| !p.contains(['\t', '\n']))
                    .map(|(p, k)| {
                        let pending = self.replacing.get(p).map_or_else(String::new, |old| format!("\t{}", hex(old)));
                        format!("{p}\t{}\t{}\t{}\t{}{pending}\n", k.size, k.modified, hex(&k.id), u8::from(k.stored))
                    }),
            )
            .collect();
        let tmp = file.with_extension("tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, file);
        }
    }

    /// The files in the attachments folder: their paths from the notes
    /// folder (`/` between parts), with their size and modified time.
    fn scan(store: &Store) -> Vec<(String, PathBuf, fs::Metadata)> {
        store
            .attachments()
            .into_iter()
            .filter_map(|(rel, path)| {
                let meta = fs::metadata(&path).ok()?;
                (syncs(&rel) && meta.len() <= MAX_BLOB as u64).then_some((rel, path, meta))
            })
            .collect()
    }

    /// Whether files are on their way, up or down: the sweep waits.
    /// One held back by the server isn't on its way.
    pub fn busy(&self) -> bool {
        let now = Instant::now();
        let recent = |at: &Instant| now.duration_since(*at) < RETRY;
        !self.sending.is_empty() || self.offered.values().any(recent) || self.asked.values().any(recent)
    }

    /// How many files put in here the server hasn't got yet: offered,
    /// being sent, or held back (the account full, or read only).
    pub fn waiting(&self) -> usize {
        let mut ids: HashSet<&BlobId> = self.offered.keys().collect();
        ids.extend(&self.sending);
        ids.extend(self.held.keys());
        ids.extend(&self.failed);
        ids.extend(self.missing.values().filter(|id| self.gone.contains(*id)));
        ids.extend(self.repairs.keys());
        ids.len() + self.conflicts.len()
    }

    /// Why the files waiting wait, when it's something that won't mend
    /// by itself, in words; none while none waits.
    pub fn held_why(&self) -> Option<&str> {
        self.problem.as_deref().or_else(|| self.held_why.filter(|_| self.waiting() > 0))
    }

    /// How a send or a fetch over HTTP went, before the session hears of
    /// it: a send that failed waits before it's offered again, longer
    /// each time; and why, if trying again won't mend it.
    pub fn transferred(&mut self, id: BlobId, put: bool, result: &Result<Vec<u8>, String>) {
        if let (false, Err(error)) = (put, result) {
            self.get_failed.insert(id, lasting(error).is_some());
        }
        let (true, Err(error)) = (put, result) else { return };
        let now = Instant::now();
        self.failed.insert(id);
        // Files failing together are one failure: the wait grows once.
        if self.put_after.is_none_or(|at| now >= at) {
            self.put_wait = if self.put_wait.is_zero() { PUT_WAIT_FIRST } else { (self.put_wait * 2).min(PUT_WAIT_MOST) };
            self.put_after = Some(now + self.put_wait);
        }
        self.held_why = lasting(error).or(self.held_why);
    }

    /// One went: the others needn't wait, nor the next failure long.
    fn put_went(&mut self) {
        self.failed.clear();
        self.put_after = None;
        self.put_wait = Duration::ZERO;
        self.held_why = None;
    }

    /// The wait before failed files are offered again, as if over.
    #[cfg(test)]
    pub fn wait_over(&mut self) {
        self.put_after = Some(Instant::now());
    }

    /// The wait the last failure set.
    #[cfg(test)]
    pub fn put_wait(&self) -> Duration {
        self.put_wait
    }

    /// Whether the vault's file at `rel` (a path from the notes folder),
    /// not here, is on its way: asked for, and not given up on. None the
    /// vault doesn't name, or not seen missing yet, is.
    pub fn coming(&self, rel: &str) -> bool {
        self.missing.get(rel).is_some_and(|id| !self.gone.contains(id))
    }

    /// The files being sent, held back, or wanted back: paths from the
    /// notes folder.
    pub fn busy_paths(&self) -> BTreeSet<String> {
        let going = |id: &BlobId| self.offered.contains_key(id) || self.sending.contains(id) || self.held.contains_key(id) || self.failed.contains(id) || self.repairs.contains_key(id);
        let mut out: BTreeSet<String> = self.index.iter().filter(|(_, k)| going(&k.id)).map(|(p, _)| p.clone()).collect();
        out.extend(self.reviving.values().flatten().cloned());
        out.extend(self.conflicts.iter().cloned());
        out
    }

    /// The server held back what was offered (`Refused`: the account
    /// full, or read only): no answer comes for it, so it's not awaited,
    /// and it's offered again once there's room.
    pub fn held_back(&mut self) {
        let now = Instant::now();
        for (id, _) in self.offered.drain() {
            self.held.insert(id, now);
        }
    }

    /// There's room again (the plan raised, the account writable again,
    /// or a new login): what was held back, or offered and not answered,
    /// is offered at the next [`FileSync::tick`].
    pub fn retry(&mut self) {
        self.held.clear();
        self.offered.clear();
        self.asked.clear();
        self.put_went();
    }

    /// Whether any file is held back by the server.
    #[cfg(test)]
    pub fn is_holding(&self) -> bool {
        !self.held.is_empty()
    }

    /// What names the key a session's file ids are made under: the id
    /// it gives no bytes at all. Two sessions of one account give the
    /// same; of two accounts, not.
    fn mark(session: &Session) -> String {
        hex(&session.blob_id(&[]))
    }

    /// The index, if its ids were made under another key than `session`'s
    /// (another account's; or kept before it said), started again: what
    /// it knew is of no use here.
    fn under(&mut self, session: &Session) {
        let mark = Self::mark(session);
        if self.under.as_deref() == Some(mark.as_str()) {
            return;
        }
        // When moving to another account, the old vault still holds
        // its previous ids until the new account confirms the upload.
        self.replacing = self.index.iter().filter(|(_, k)| k.stored).map(|(p, k)| (p.clone(), k.id)).collect();
        self.index.clear();
        self.repairs.clear();
        self.conflicts.clear();
        self.problem = None;
        self.offered.clear();
        self.sending.clear();
        self.held.clear();
        self.asked.clear();
        self.missing.clear();
        self.gone.clear();
        self.get_failed.clear();
        self.reviving.clear();
        self.put_went();
        self.under = Some(mark);
        self.keep();
    }

    /// One round: new files here hashed and offered, sent ones put in
    /// the vault, missing ones asked for. True if the vault changed.
    pub fn tick(&mut self, store: &mut Store, session: &mut Session) -> bool {
        if !store.unavailable.is_empty() { return false; }
        self.under(session);
        let Some(replica) = store.replica.as_ref() else { return false };
        let vault = replica.vault().files();
        let dropped = replica.vault().dropped_files();
        let mut changed_index = false;

        // Named by an earlier Carnet, which synced the pictures beside
        // notes too: the user's, let go in the vault, once a run (one such
        // Carnet still running would name them again). Their files stay.
        let mut wrote = false;
        let before = self.index.len();
        self.index.retain(|p, _| syncs(p));
        changed_index |= self.index.len() != before;
        if !std::mem::replace(&mut self.let_go, true) {
            for rel in vault.keys().filter(|p| !syncs(p)) {
                wrote |= store.unname(rel);
            }
        }

        // Dropped on another device: gone here, or, shown by a note here,
        // offered again.
        let mut here = Self::scan(store);
        if here.iter().any(|(rel, ..)| dropped.contains(rel)) {
            let candidates = here.iter().filter(|(rel, ..)| dropped.contains(rel)).map(|(rel, ..)| rel.clone()).collect();
            let unused = store.unused_attachments(&candidates).unwrap_or_default();
            here.retain(|(rel, path, ..)| {
                if !unused.contains(rel) { return true; }
                // The drop identifies specific bytes. An offline edit
                // or a new file with the old name must be offered again,
                // even if it has exactly the same size and timestamp.
                let Some(id) = store.replica.as_ref().and_then(|r| r.vault().dropped_id(rel)).and_then(|s| unhex(&s)) else { return true };
                let Ok(bytes) = fs::read(path) else { return true };
                if session.blob_id(&bytes) != id {
                    self.index.remove(rel);
                    return true;
                }
                fs::remove_file(path).is_err()
            });
            for (rel, ..) in here.iter().filter(|(rel, ..)| dropped.contains(rel)) {
                if let Some(k) = self.index.get_mut(rel) {
                    k.stored = false;
                }
            }
        }

        // What is here, by id; a file changed since it was hashed, again.
        let present: HashSet<&str> = here.iter().map(|(p, ..)| p.as_str()).collect();
        let before = self.index.len();
        self.index.retain(|p, _| present.contains(p.as_str()));
        changed_index |= self.index.len() != before;
        let before = self.replacing.len();
        self.replacing.retain(|p, old| present.contains(p.as_str()) && vault.get(p).and_then(|v| unhex(v)) == Some(*old));
        changed_index |= self.replacing.len() != before;
        self.conflicts.clear();
        let mut checked_one = false;
        for (rel, path, meta) in &here {
            let size = meta.len();
            let modified = meta.modified().map_or(0, millis);
            let checked = Some(stamp(path, meta));
            let known = self.index.get(rel);
            let remote = || vault.get(rel).and_then(|v| unhex(v));
            if let Some(k) = known.filter(|k| k.size == size && k.modified == modified) {
                if (matches!(k.checked, Some(Stamp::Stable(..))) && k.checked == checked)
                    || (matches!(k.checked, None | Some(Stamp::Recent)) && checked_one && remote() == Some(k.id))
                {
                    continue;
                }
                checked_one = true;
            }
            let Ok(bytes) = fs::read(path) else {
                self.conflicts.insert(rel.clone());
                continue;
            };
            if bytes.len() as u64 != size {
                self.conflicts.insert(rel.clone());
                continue;
            }
            let id = session.blob_id(&bytes);
            let remote = remote();
            let stored = remote == Some(id);
            // A changed timestamp on a known file is evidence of a local
            // edit. Zeroing, bit rot with unchanged metadata, or a cache
            // that disagrees with the vault are not permission to publish.
            // A pending edit only explains its own bytes. A second change
            // without a newer timestamp must not inherit permission to
            // replace the last good copy while the first PUT is in flight.
            if stored || size == 0 || known.is_some_and(|k| k.id != id && modified <= k.modified) {
                self.replacing.remove(rel);
            } else if let Some(old) = known
                && old.stored && remote == Some(old.id) && modified > old.modified
            {
                self.replacing.insert(rel.clone(), old.id);
            }
            let mut entry = Known { size, modified, id, stored, checked: known.and_then(|k| k.checked) };
            changed_index |= known != Some(&entry);
            entry.checked = checked;
            self.index.insert(rel.clone(), entry);
        }

        // Here and not (or not so) in the vault: in it if the server has
        // it, else offered.
        // Not while one is awaited or being sent; one held back, after
        // a while, or once there's room.
        let now = Instant::now();
        self.offered.retain(|_, at| now.duration_since(*at) < RETRY);
        self.held.retain(|_, at| now.duration_since(*at) < HELD_AGAIN);
        if self.put_after.is_some_and(|at| now >= at) {
            self.failed.clear();
        }
        let mut offer = Vec::new();
        self.repairs.retain(|id, _| self.gone.contains(id) && self.index.values().any(|k| k.id == *id));
        for (rel, k) in &self.index {
            if self.conflicts.contains(rel) {
                continue;
            }
            if vault.get(rel).is_some_and(|v| *v == hex(&k.id)) {
                if !self.gone.contains(&k.id) || k.checked.is_none() || !session.is_ready()
                    || self.repairs.get(&k.id).is_some_and(|at| now.duration_since(*at) < RETRY) { continue; }
                self.repairs.insert(k.id, now);
            } else if vault.get(rel).is_some_and(|v| self.replacing.get(rel).is_none_or(|old| hex(old) != *v)) {
                self.conflicts.insert(rel.clone());
                continue;
            }
            if !self.offered.contains_key(&k.id) && !self.sending.contains(&k.id) && !self.held.contains_key(&k.id) && !self.failed.contains(&k.id) && !offer.iter().any(|(id, _)| *id == k.id) {
                offer.push((k.id, k.size as usize));
            }
        }
        // Offered only if it goes: one not sent (logging in) is offered
        // at the next tick.
        if session.is_ready() {
            self.offered.extend(offer.iter().map(|(id, _)| (*id, now)));
            session.offer_blobs(offer);
        }

        // A restored note may only be saved once. Keep asking for its
        // dropped files on the same schedule as ordinary downloads,
        // until the file returns or the vault no longer has that drop.
        let mut wanted = vault;
        self.reviving.retain(|id, paths| {
            paths.retain(|path| {
                if present.contains(path.as_str())
                    || store.replica.as_ref().and_then(|r| r.vault().dropped_id(path)).and_then(|s| unhex(&s)) != Some(*id)
                {
                    return false;
                }
                wanted.insert(path.clone(), hex(id));
                true
            });
            !paths.is_empty()
        });
        self.missing.clear();
        for (rel, id) in &wanted {
            // One beside a note is the user's, on the device that has it.
            if present.contains(rel.as_str()) || !syncs(rel) {
                continue;
            }
            let Some(id) = unhex(id).filter(|_| missing(&store.dir.join(rel))) else {
                self.conflicts.insert(rel.clone());
                continue;
            };
            self.missing.insert(rel.clone(), id);
            if self.asked.get(&id).is_some_and(|at| now.duration_since(*at) < RETRY) {
                continue;
            }
            self.asked.insert(id, now);
            session.get_blob(id);
        }
        self.problem = if let Some(path) = self.conflicts.first() {
            Some(format!("Sync paused for {path}. Check the local copy. Move it outside attachments to retrieve the synced version."))
        } else if !self.repairs.is_empty()
            && let Some((path, _)) = self.index.iter().find(|(_, k)| self.repairs.contains_key(&k.id))
        {
            Some(format!("Couldn't verify the server copy of {path}. Keep the local file safe."))
        } else {
            self.missing.iter().find(|(_, id)| self.gone.contains(*id))
                .map(|(path, _)| format!("Couldn't recover {path} from the server. Check another device or a backup."))
        };
        if changed_index {
            self.keep();
        }
        wrote
    }

    /// Of `paths` (what notes just saved show), those dropped whose file
    /// isn't here: asked for again by the id they had, while the server
    /// still keeps it, and put back when they come.
    pub fn want_back(&mut self, store: &Store, session: &mut Session, paths: &std::collections::BTreeSet<String>) {
        self.under(session);
        let Some(replica) = store.replica.as_ref() else { return };
        for path in paths {
            if !syncs(path) || store.dir.join(path).exists() {
                continue;
            }
            let Some(id) = replica.vault().dropped_id(path).and_then(|h| unhex(&h)) else { continue };
            let wanting = self.reviving.entry(id).or_default();
            if !wanting.contains(path) {
                wanting.push(path.clone());
            }
            self.asked.insert(id, Instant::now());
            session.get_blob(id);
        }
    }

    /// What the session said of a file. True if the vault changed.
    pub fn event(&mut self, e: &Event, store: &mut Store, session: &mut Session, rng: &mut impl Random) -> io::Result<bool> {
        if !store.unavailable.is_empty() && matches!(e, Event::BlobGot(..)) {
            // Leave the request pending; normal retry fetches it again once
            // the local folder is readable. Never recreate an absent vault.
            return Err(io::Error::other("Waiting for the notes folder to be available"));
        }
        self.under(session);
        match e {
            Event::BlobWanted(id) => {
                self.offered.remove(id);
                self.held.remove(id);
                let path = self.index.iter().find(|(_, k)| k.id == *id).map(|(p, _)| store.dir.join(p));
                match path.and_then(|p| fs::read(p).ok()) {
                    // Still the file it was: sent.
                    Some(bytes) if session.blob_id(&bytes) == *id && session.put_blob(&bytes, rng) => {
                        self.sending.insert(*id);
                    }
                    _ => {}
                }
                Ok(false)
            }
            Event::BlobStored(id) => {
                self.offered.remove(id);
                self.sending.remove(id);
                self.held.remove(id);
                self.put_went();
                if self.repairs.contains_key(id) {
                    self.asked.insert(*id, Instant::now());
                    session.get_blob(*id);
                }
                let mut wrote = false;
                let mut changed = false;
                let vault = store.replica.as_ref().map(|r| r.vault().files()).unwrap_or_default();
                for (rel, k) in self.index.iter_mut().filter(|(_, k)| k.id == *id) {
                    // A late confirmation could belong to a different
                    // path with identical bytes, or precede a remote edit.
                    if k.stored || self.conflicts.contains(rel) || k.checked.is_none()
                        || vault.get(rel).map(String::as_str) != self.replacing.get(rel).map(hex).as_deref()
                    {
                        continue;
                    }
                    let Ok(path) = store.inside(store.dir.join(rel)) else { continue };
                    let Ok(bytes) = fs::read(path) else { continue };
                    if session.blob_id(&bytes) != *id {
                        k.checked = None;
                        continue;
                    }
                    self.replacing.remove(rel);
                    k.stored = true;
                    changed = true;
                    wrote |= store.set_file(rel, &hex(id));
                }
                if changed {
                    self.keep();
                }
                Ok(wrote)
            }
            Event::BlobGot(id, bytes) => {
                self.repairs.remove(id);
                self.asked.remove(id);
                self.gone.remove(id);
                self.get_failed.remove(id);
                self.missing.retain(|_, m| m != id);
                // Brought back: written where it was, and named again.
                let mut wrote = false;
                for rel in self.reviving.get(id).into_iter().flatten().filter(|p| syncs(p)) {
                    if store.replica.as_ref().and_then(|r| r.vault().dropped_id(rel)).and_then(|s| unhex(&s)) != Some(*id) {
                        continue;
                    }
                    let Ok(path) = store.inside(store.dir.join(rel)) else { continue };
                    if !missing(&path) { continue; }
                    write_received(&path, bytes)?;
                    let meta = fs::metadata(&path)?;
                    self.index.insert(rel.clone(), Known { size: meta.len(), modified: meta.modified().map_or(0, millis), id: *id, stored: true, checked: Some(stamp(&path, &meta)) });
                    self.arrived = true;
                    wrote |= store.set_file(rel, &hex(id));
                }
                self.reviving.remove(id);

                let vault = store.replica.as_ref().map(|r| r.vault().files()).unwrap_or_default();
                for rel in vault.iter().filter(|(p, v)| unhex(v) == Some(*id) && syncs(p)).map(|(p, _)| p) {
                    // Its path checked twice over: plain (the vault reads
                    // no other), and in the notes folder once joined.
                    let Ok(path) = store.inside(store.dir.join(rel)) else { continue };
                    if !missing(&path) {
                        continue;
                    }
                    write_received(&path, bytes)?;
                    let meta = fs::metadata(&path)?;
                    self.index.insert(rel.clone(), Known { size: meta.len(), modified: meta.modified().map_or(0, millis), id: *id, stored: true, checked: Some(stamp(&path, &meta)) });
                    self.arrived = true;
                }
                self.keep();
                Ok(wrote)
            }
            // Asked, or offered, again later.
            Event::BlobFailed(id) => {
                // A fetch answered (connected still) with nothing to show,
                // or failed for good: given up on, for now. One cut off,
                // or failing a while (offline, the storage busy), isn't.
                let lasting = self.get_failed.remove(id).unwrap_or_else(|| session.is_ready());
                if self.asked.contains_key(id) && lasting {
                    self.gone.insert(*id);
                }
                self.offered.remove(id);
                self.sending.remove(id);
                Ok(false)
            }
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn received_file_leaves_an_existing_staging_file_and_its_other_name_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("Photo.jpg");
        let target = dir.path().join("Trip.pdf");
        let sidecar = target.with_extension("tmp-carnet");
        fs::write(&original, b"Only copy").unwrap();
        fs::hard_link(&original, &sidecar).unwrap();
        write_received(&target, b"Received").unwrap();
        assert_eq!(fs::read(&original).unwrap(), b"Only copy");
        assert_eq!(fs::read(&sidecar).unwrap(), b"Only copy");
        assert_eq!(fs::read(&target).unwrap(), b"Received");
    }

    #[test]
    fn received_file_does_not_replace_a_file_that_appeared_during_download() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Trip.pdf");
        fs::write(&target, b"Just saved").unwrap();
        assert_eq!(write_received(&target, b"Received").unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"Just saved");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// A 4xx from the file storage won't mend by itself; a timeout,
    /// "too many", a 5xx or no answer at all will.
    #[test]
    fn only_a_refusal_is_lasting() {
        for e in ["HTTP 400", "HTTP 401", "HTTP 403", "HTTP 404", "HTTP 413"] {
            assert_eq!(lasting(e), Some(TURNED_AWAY), "{e}");
        }
        for e in ["HTTP 408", "HTTP 429", "HTTP 500", "HTTP 503", "connection refused", "timed out", "HTTP x"] {
            assert_eq!(lasting(e), None, "{e}");
        }
    }
}
