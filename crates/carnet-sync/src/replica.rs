//! This device's replica of a notes folder: every note's [`NoteDoc`], and
//! an index from each note's [`Key`] to where its file is and what it
//! last held.
//!
//! ```text
//! <dir>/index.log        a line per change: key, text hash, version, path
//! <dir>/notes/<key>.loro each note's doc, history and all
//! <dir>/notes/<key>.merge pending history while a remote merge writes Markdown
//! <dir>/vault.loro       the vault doc: where each note lives (vault.rs)
//! <dir>/vault.applied    the vault's version last applied to the files
//! <dir>/version          the layout these files are in (LAYOUT)
//! ```
//!
//! The desktop keeps two more files here, under the same layout:
//! `files.txt` (files.rs) and `forgotten.txt` (sync.rs).
//!
//! A replica from a release that laid it out differently is brought up to
//! date as it opens, a step at a time ([`LAYOUT`]); one from a newer
//! release is left as it is, and does not open ([`Newer`]).
//!
//! It lives in the app's data folder, keyed by the notes folder, never
//! inside it: a folder synced by Dropbox would sync this too and conflict
//! (docs/SYNC.md §4). Nothing in it is needed to read a note. Lost, it is
//! rebuilt from the files, without their history; that is why its writes
//! are atomic but not flushed to disk as the notes' are.
//!
//! The index is a log, appended to as notes change and rewritten whole
//! when it opens with more stale lines than live ones, so a save appends
//! one short line rather than rewriting the index of 10,000 notes.
//!
//! Docs are written by a thread of their own: a save hands over the bytes
//! and goes on, and a doc still waiting to be written is read from memory.
//! Opening a folder of 5,000 notes for the first time makes 5,000 docs in
//! about a tenth of a second; writing their files takes six times that,
//! and the window need not wait for it. Dropping the replica waits for
//! every write.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;

use crate::note::{Key, NoteDoc, Origin, Revision, Version, random_u64};
use crate::session::Docs;
use crate::vault;

const INDEX: &str = "index.log";
const NOTES: &str = "notes";
const VAULT: &str = "vault.loro";
const APPLIED: &str = "vault.applied";
const STAMP: &str = "version";

/// How the replica's files are laid out and what they hold, kept in
/// `<dir>/version`. Raised when a release changes either in a way an
/// older one would misread, with a step in [`UPGRADES`] from the one
/// before. A replica with no stamp was made before there were stamps, as
/// layout 1.
pub const LAYOUT: u32 = 1;

/// A step from one layout to the next: given the replica's folder, it
/// changes the files as the next layout has them.
type Upgrade = fn(&Path) -> io::Result<()>;

/// The steps, oldest first: `UPGRADES[n - 1]` takes layout n to n + 1.
/// A step may be cut short (a crash, the power) and is run again from the
/// start, so each must be safe to run twice: the stamp moves on only once
/// it is done.
const UPGRADES: &[Upgrade] = &[];
const _: () = assert!(UPGRADES.len() + 1 == LAYOUT as usize, "a step per layout");
/// Docs kept in memory: the open note and the few saved around it.
const CACHED: usize = 32;

/// What the replica knows of a note's file.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// Relative to the notes folder, `/` between the parts.
    pub path: String,
    /// The file's text as last written or read here ([`text_hash`]): what
    /// tells a file changed while the app was closed, and finds a file
    /// renamed by another app.
    pub hash: u64,
    /// The doc's version when the file held that text: the base of a
    /// three-way merge.
    pub version: Version,
}

/// Local changes merged alongside a remote edit, held apart until the
/// Markdown file is written. Dropping this leaves the replica untouched.
pub struct PreparedMerge {
    key: Key,
    before: Version,
    doc: NoteDoc,
}

impl PreparedMerge {
    pub fn text(&self) -> String {
        self.doc.text()
    }

    /// Stage the actual merged history before publishing the Markdown.
    /// A retry can then distinguish our merged file from a new outside edit.
    pub fn publish(self, replica: &mut Replica, write: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let key = self.key;
        if replica.checked_doc(key)?.version() != self.before {
            return Err(io::Error::other("The note changed during the merge"));
        }
        let path = replica.merge_path(key);
        let bytes = self.doc.to_bytes();
        check_snapshot(&bytes)?;
        let tmp = path.with_extension(format!("{:016x}.tmp", random_u64()));
        let mut file = File::create_new(&tmp)?;
        let stage = file.write_all(&bytes).and_then(|()| file.sync_all());
        drop(file);
        stage.and_then(|()| fs::rename(&tmp, &path)).inspect_err(|_| { let _ = fs::remove_file(tmp); })?;
        write().inspect_err(|_| { let _ = fs::remove_file(&path); })?;
        replica.install_merge(key, self.doc, None)
    }

    /// The file write succeeded. Keep the same history and peer that
    /// produced the file, including the separate authors of its edits.
    pub fn commit(self, replica: &mut Replica) -> io::Result<()> {
        if replica.checked_doc(self.key)?.version() != self.before {
            return Err(io::Error::other("The note changed during the merge"));
        }
        replica.cache.insert(self.key, self.doc);
        replica.write_doc(self.key)
    }
}

pub struct Replica {
    dir: PathBuf,
    /// This run's writer: a fresh one each time the app opens, so two
    /// runs never write as one peer (docs/SYNC.md §5).
    peer: u64,
    entries: HashMap<Key, Entry>,
    /// Lowercased path to key: file systems people use compare names
    /// without case.
    by_path: HashMap<String, Key>,
    cache: HashMap<Key, NoteDoc>,
    /// Each cached doc's version as its file has it (or will, once the
    /// writer is done): a doc sync changed since is written before it
    /// leaves memory, not lost.
    clean: HashMap<Key, Version>,
    /// Sync needs a doc even when disk access fails. Never write such
    /// a placeholder over a history that could still be recovered.
    unreadable: HashMap<Key, io::ErrorKind>,
    /// Rooms sync made a doc for that no file of the folder is yet: a note
    /// another device has, whose words haven't come or were empty. Each
    /// is a room this device joins on every login (the session's cursor
    /// passes it), so it's kept as a doc file, and found again on open.
    known: BTreeSet<Key>,
    writer: Writer,
    /// Docs sync asked for under a name that is not a key: kept apart,
    /// never written.
    strays: HashMap<String, NoteDoc>,
    vault: NoteDoc,
    /// The vault's version as last applied to the files.
    applied: Version,
    /// The device writing here, named in each change; none with sync off.
    author: Option<Vec<u8>>,
}

impl Replica {
    /// The replica in `dir`, made if it is not there, and brought up to
    /// this release's layout if it is older. One from a newer release is
    /// left untouched: the error is a [`Newer`].
    pub fn open(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        settle(dir, UPGRADES, LAYOUT)?;
        fs::create_dir_all(dir.join(NOTES))?;
        let index = dir.join(INDEX);
        let text = match fs::read_to_string(&index) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        // A partial last path can otherwise look like a valid one, and
        // the next append would join two different notes into one line.
        if !text.is_empty() && !text.ends_with('\n') {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "incomplete history index"));
        }
        let mut entries = HashMap::new();
        let mut lines = 0;
        for line in text.lines() {
            lines += 1;
            if let Some((key, entry)) = parse_line(line) {
                entries.insert(key, entry);
            } else if let Some(key) = parse_gone(line) {
                entries.remove(&key);
            } else {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "damaged history index"));
            }
        }
        // Validate the other metadata before rewriting even a healthy
        // index. Only a missing file is a first start.
        let peer = random_u64();
        let vault = match fs::read(dir.join(VAULT)) {
            Ok(bytes) => NoteDoc::load(&bytes, peer).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => NoteDoc::new(peer),
            Err(e) => return Err(e),
        };
        // A note and the vault may share the same run's peer and
        // counters, but the vault never contains Markdown.
        if !vault.text().is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "expected vault metadata, found a note"));
        }
        let applied = match fs::read(dir.join(APPLIED)) {
            Ok(bytes) => Version::from_bytes(&bytes)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "damaged vault version"))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Version::default(),
            Err(e) => return Err(e),
        };
        // A partial restore can mix two valid files. Applying an unknown
        // frontier would silently compare the local layout to an empty one.
        if applied != vault.version() && vault.loro().frontiers_to_vv(applied.frontiers()).is_none() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "vault history is missing its applied version"));
        }
        let mut known = BTreeSet::new();
        for item in fs::read_dir(dir.join(NOTES))? {
            let name = item?.file_name();
            if let Some(key) = name.to_str().and_then(|n| n.strip_suffix(".loro")).and_then(Key::parse)
                && !entries.contains_key(&key)
            {
                known.insert(key);
            }
        }
        if lines > 2 * entries.len() + 64 {
            let mut out = String::new();
            for (key, entry) in &entries {
                out.push_str(&format_line(*key, entry));
            }
            let tmp = dir.join(format!("{INDEX}.tmp"));
            fs::write(&tmp, out)?;
            fs::rename(&tmp, &index)?;
        }
        let by_path = entries
            .iter()
            .map(|(k, e)| (e.path.to_lowercase(), *k))
            .collect();
        let log = OpenOptions::new().create(true).append(true).open(&index)?;
        Ok(Replica {
            dir: dir.to_path_buf(),
            peer,
            entries,
            by_path,
            cache: HashMap::new(),
            clean: HashMap::new(),
            unreadable: HashMap::new(),
            known,
            writer: Writer::start(dir.join(NOTES), log),
            strays: HashMap::new(),
            vault,
            applied,
            author: None,
        })
    }

    /// Where it is kept.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The vault doc (vault.rs).
    pub fn vault(&self) -> &NoteDoc {
        &self.vault
    }

    /// The vault doc kept: after a change here, or from another device.
    pub fn persist_vault(&self) -> io::Result<()> {
        let bytes = self.vault.to_bytes();
        check_snapshot(&bytes)?;
        write_atomic(&self.dir.join(VAULT), &bytes)
    }

    /// The vault's version as last applied to the files.
    pub fn applied(&self) -> &Version {
        &self.applied
    }

    /// The files now are as the vault is: its version now is the one last
    /// applied.
    pub fn set_applied(&mut self) -> io::Result<()> {
        let applied = self.vault.version();
        write_atomic(&self.dir.join(APPLIED), &applied.to_bytes())?;
        self.applied = applied;
        Ok(())
    }

    pub fn key_at_path(&self, path: &str) -> Option<Key> {
        self.by_path.get(&path.to_lowercase()).copied()
    }

    pub fn entry(&self, key: Key) -> Option<&Entry> {
        self.entries.get(&key)
    }

    /// Which note the file at `path` holding `text` is: the one last seen
    /// at that path, or else the one last seen holding exactly this text at
    /// a path where no file is now (renamed in another app) — when only one
    /// note fits, and `taken` says no note open now has it.
    pub fn key_for(
        &self,
        path: &str,
        text: &str,
        taken: impl Fn(Key) -> bool,
        exists: impl Fn(&str) -> bool,
    ) -> Option<Key> {
        if let Some(&k) = self.by_path.get(&path.to_lowercase())
            && !taken(k)
        {
            return Some(k);
        }
        let hash = text_hash(text);
        let mut moved = self
            .entries
            .iter()
            .filter(|(k, e)| e.hash == hash && !taken(**k) && !exists(&e.path))
            .map(|(k, _)| *k);
        match (moved.next(), moved.next()) {
            (Some(k), None) => Some(k),
            _ => None,
        }
    }

    /// The file at `path` holds `text` now: written here, or read from
    /// disk. A text the note did not hold yet becomes a version, from
    /// `origin` (or [`Origin::Import`] for a note seen the first time).
    pub fn record(&mut self, key: Key, path: &str, text: &str, origin: Origin) -> io::Result<()> {
        let hash = text_hash(text);
        if let Some(e) = self.entries.get(&key)
            && e.hash == hash
        {
            // A remote undo can restore the same text with different
            // operations. Future edits must fork from the restored text.
            if let Some(doc) = self.cache.get(&key)
                && !self.unreadable.contains_key(&key)
                && doc.version() != e.version && doc.text() == text
            {
                return self.set(key, Entry { path: path.to_string(), hash, version: doc.version() });
            }
            return if e.path == path { Ok(()) } else { self.moved(key, path) };
        }
        self.load_doc(key, true);
        self.readable(key)?;
        let doc = &self.cache[&key];
        let origin = if doc.text().is_empty() { Origin::Import } else { origin };
        if doc.record(text, origin) {
            self.write_doc(key)?;
        }
        let version = self.cache[&key].version();
        self.set(key, Entry { path: path.to_string(), hash, version })
    }

    /// The note's file moved to `path`, unchanged.
    pub fn moved(&mut self, key: Key, path: &str) -> io::Result<()> {
        let Some(mut e) = self.entries.get(&key).cloned() else { return Ok(()) };
        e.path = path.to_string();
        self.set(key, e)
    }

    /// The note's file was changed elsewhere to `theirs` while `ours` was
    /// being written here: both become changes from the version the file
    /// last held, and the merged text comes back, to be written and then
    /// [`record`](Replica::record)ed. `None` when the replica never saw this
    /// note's file, so has no version to merge from.
    pub fn merge(&mut self, key: Key, theirs: &str, ours: &str) -> io::Result<Option<String>> {
        let Some(base) = self.entries.get(&key).map(|e| e.version.clone()) else {
            return Ok(None);
        };
        let doc = self.checked_doc(key)?;
        let merged = doc.merge(&base, theirs, ours).map_err(io::Error::other)?;
        self.write_doc(key)?;
        Ok(Some(merged))
    }

    /// The note and its history are gone from the replica, as if never
    /// seen: its entry, its doc, and so its room, which sync no longer
    /// sends. For a note that was never anyone's but this device's own,
    /// such as an untouched welcome note on a device joining an account.
    pub fn forget(&mut self, key: Key) -> io::Result<()> {
        self.writer.forget(key, self.entries.contains_key(&key))?;
        if let Some(old) = self.entries.remove(&key)
            && self.by_path.get(&old.path.to_lowercase()) == Some(&key)
        {
            self.by_path.remove(&old.path.to_lowercase());
        }
        self.cache.remove(&key);
        self.clean.remove(&key);
        self.unreadable.remove(&key);
        self.known.remove(&key);
        let _ = fs::remove_file(self.merge_path(key));
        match fs::remove_file(self.doc_path(key)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Every note the replica has an entry for.
    pub fn keys(&self) -> Vec<Key> {
        self.entries.keys().copied().collect()
    }

    /// The note's text as its doc has it now: what sync brought in, past
    /// what its file holds.
    pub fn text(&mut self, key: Key) -> String {
        self.checked_text(key).unwrap_or_default()
    }

    /// A placeholder is never a request to clear a Markdown file.
    pub fn checked_text(&mut self, key: Key) -> io::Result<String> {
        Ok(self.checked_doc(key)?.text())
    }

    /// Changes sync brought in, kept: the doc written as it is now.
    pub fn persist(&mut self, key: Key) -> io::Result<()> {
        if self.cache.contains_key(&key) { self.write_doc(key) } else { Ok(()) }
    }

    fn merge_path(&self, key: Key) -> PathBuf {
        self.doc_path(key).with_extension("merge")
    }

    /// Promote a completed merge without letting an older queued write
    /// replace it afterwards. The index can now safely name this version.
    fn install_merge(&mut self, key: Key, doc: NoteDoc, combined: Option<&[u8]>) -> io::Result<()> {
        let _writing = self.writer.writing.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bytes) = combined {
            check_snapshot(bytes)?;
            write_note(&self.doc_path(key), bytes)?;
        } else {
            fs::rename(self.merge_path(key), self.doc_path(key))?;
        }
        self.writer.queue.lock().unwrap_or_else(|e| e.into_inner()).waiting.remove(&key);
        self.clean.insert(key, doc.version());
        self.cache.insert(key, doc);
        Ok(())
    }

    /// Recover only a published merge. The file may still contain an
    /// outside edit if we stopped before the Markdown rename.
    pub fn recover_merge(&mut self, key: Key, path: &str, read: impl FnOnce() -> io::Result<String>) -> io::Result<bool> {
        let stage = self.merge_path(key);
        let bytes = match fs::read(&stage) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let file = match read() {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let doc = NoteDoc::load(&bytes, self.peer).map_err(io::Error::other)?;
        if doc.text() != file { return Ok(false); }
        let doc = self.check_doc(key, doc)?;
        let version = doc.version();
        // Another remote update may have arrived before the retry.
        doc.import(&self.checked_doc(key)?.to_bytes()).map_err(io::Error::other)?;
        doc.set_author(self.author.as_deref());
        let combined = (doc.version() != version).then(|| doc.to_bytes());
        self.install_merge(key, doc, combined.as_deref())?;
        self.set(key, Entry { path: path.to_string(), hash: text_hash(&file), version })?;
        if combined.is_some() { let _ = fs::remove_file(stage); }
        Ok(true)
    }

    /// Apply each local edit from the same file version, in a private
    /// copy. A retry after a failed file write must not add the same edit
    /// to the live doc a second time.
    pub fn prepare_merge(&mut self, key: Key, edits: &[(&str, Origin)]) -> io::Result<Option<PreparedMerge>> {
        let Some(base) = self.entries.get(&key).map(|e| e.version.clone()) else { return Ok(None) };
        let staged = self.prepare_change(key)?;
        for &(text, origin) in edits {
            staged.doc.apply_from(&base, text, origin).map_err(io::Error::other)?;
        }
        Ok(Some(staged))
    }

    fn prepare_change(&mut self, key: Key) -> io::Result<PreparedMerge> {
        let original = self.checked_doc(key)?;
        let before = original.version();
        let doc = NoteDoc::load(&original.to_bytes(), original.peer()).map_err(io::Error::other)?;
        doc.set_author(self.author.as_deref());
        Ok(PreparedMerge { key, before, doc })
    }

    /// Create the restore on a private copy until its file is safely
    /// written. A failed restore must never enter the live sync history.
    pub fn prepare_restore(&mut self, key: Key, version: &Version) -> io::Result<PreparedMerge> {
        let staged = self.prepare_change(key)?;
        staged.doc.restore(version).map_err(io::Error::other)?;
        Ok(staged)
    }

    /// The editor's unsaved `text` for a note another device changed
    /// meanwhile: written as a change from what the file last held,
    /// beside the other device's, and the merged text back. `None` for a
    /// note the replica never saw.
    pub fn absorb(&mut self, key: Key, text: &str) -> io::Result<Option<String>> {
        self.absorb_as(key, text, Origin::Save)
    }

    /// [`absorb`](Replica::absorb), the change named for where it came
    /// from: another app's, for a file changed outside before it was read.
    pub fn absorb_as(&mut self, key: Key, text: &str, origin: Origin) -> io::Result<Option<String>> {
        let Some(base) = self.entries.get(&key).map(|e| e.version.clone()) else { return Ok(None) };
        let merged = self.checked_doc(key)?.apply_from(&base, text, origin).map_err(io::Error::other)?;
        self.write_doc(key)?;
        Ok(Some(merged))
    }

    /// Whether `needle` is anywhere in what the note's doc keeps, history
    /// and all, as its bytes have it: a quick way to pass over notes that
    /// never held a text (text typed a letter at a time may be kept in
    /// pieces, so `true` only says it may have).
    pub fn may_have_held(&mut self, key: Key, needle: &str) -> bool {
        if !self.entries.contains_key(&key) || needle.is_empty() {
            return false;
        }
        let bytes = self.doc(key).to_bytes();
        bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
    }

    /// When the note last changed, on whichever device changed it, in
    /// seconds since 1970 (0: never, or by a writer keeping no clock).
    pub fn modified(&mut self, key: Key) -> i64 {
        self.doc(key).modified()
    }

    /// Every version of the note, newest first; none for a note the
    /// replica never saw.
    pub fn history(&mut self, key: Key) -> Vec<Revision> {
        if !self.entries.contains_key(&key) {
            return Vec::new();
        }
        self.checked_doc(key).map(NoteDoc::history).unwrap_or_default()
    }

    /// The note's text at `version`.
    pub fn text_at(&mut self, key: Key, version: &Version) -> io::Result<String> {
        self.checked_doc(key)?.text_at(version).map_err(io::Error::other)
    }

    /// The note becomes what it was at `version`, as a new version, and
    /// its text comes back, to be written and then
    /// [`record`](Replica::record)ed.
    pub fn restore(&mut self, key: Key, version: &Version) -> io::Result<String> {
        let doc = self.checked_doc(key)?;
        let changed = doc.restore(version).map_err(io::Error::other)?;
        let text = doc.text();
        if changed {
            self.write_doc(key)?;
        }
        Ok(text)
    }

    /// The sync trait needs a doc even on failure, but local operations
    /// must never edit its placeholder. That would send a new history to
    /// other devices even though the eventual disk write is refused.
    fn checked_doc(&mut self, key: Key) -> io::Result<&NoteDoc> {
        self.doc(key);
        self.readable(key)?;
        Ok(&self.cache[&key])
    }

    fn readable(&self, key: Key) -> io::Result<()> {
        if let Some(&kind) = self.unreadable.get(&key) {
            return Err(io::Error::new(kind, "could not read this note’s history"));
        }
        Ok(())
    }

    /// The note's doc: in memory, else from its file, else a new one.
    fn doc(&mut self, key: Key) -> &NoteDoc {
        self.load_doc(key, false);
        &self.cache[&key]
    }

    /// Only recording actual Markdown can rebuild a corrupt snapshot
    /// from scratch. A history read or a sync retry has no such text.
    fn load_doc(&mut self, key: Key, from_markdown: bool) {
        if !self.cache.contains_key(&key) {
            if self.cache.len() >= CACHED {
                self.unload();
            }
            let path = self.doc_path(key);
            let loaded = if let Some(bytes) = self.writer.waiting(key) {
                // A pending snapshot is different from the file on disk.
                NoteDoc::load(&bytes, self.peer).map_err(io::Error::other)
            } else {
                match fs::read(&path) {
                    Ok(bytes) => match NoteDoc::load(&bytes, self.peer) {
                        Ok(doc) => self.check_doc(key, doc),
                        Err(_) if from_markdown => set_aside(&path, &bytes).map(|()| NoteDoc::new(self.peer)),
                        Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
                    },
                    // A new, untouched blank note may not have a file.
                    // Any indexed version must still be recoverable.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => self.check_doc(key, NoteDoc::new(self.peer)),
                    Err(e) => Err(e),
                }
            };
            let doc = loaded.unwrap_or_else(|error| {
                self.unreadable.insert(key, error.kind());
                NoteDoc::new(self.peer)
            });
            doc.set_author(self.author.as_deref());
            self.clean.insert(key, doc.version());
            self.cache.insert(key, doc);
        }
    }

    /// Check a snapshot only when first loading it. Equal frontiers alone
    /// cannot distinguish two notes written by this peer in the same run.
    /// Incoming changes can already be ahead of the Markdown file, so in
    /// that case validate the indexed version, not the newest text.
    fn check_doc(&self, key: Key, doc: NoteDoc) -> io::Result<NoteDoc> {
        if let Some(entry) = self.entries.get(&key) {
            let text = if doc.version() == entry.version {
                doc.text()
            } else {
                doc.text_at(&entry.version).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            };
            if text_hash(&text) != entry.hash {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "note history does not match its index"));
            }
        }
        Ok(doc)
    }

    /// The device writing here from now on (sync on), named in each change
    /// a note's history lists; `None`, nobody (sync off).
    pub fn set_author(&mut self, device: Option<&[u8]>) {
        if self.author.as_deref() == device {
            return;
        }
        self.author = device.map(<[u8]>::to_vec);
        for doc in self.cache.values().chain([&self.vault]) {
            doc.set_author(device);
        }
    }

    /// Every doc out of memory. What sync took in and the store hasn't
    /// written yet (a device catching up takes in many notes before it
    /// writes one) goes to disk first, not lost.
    fn unload(&mut self) {
        for (k, doc) in self.cache.drain() {
            if !self.unreadable.contains_key(&k) && self.clean.get(&k) != Some(&doc.version()) {
                let _ = self.writer.write(k, doc.to_bytes());
            }
        }
        self.clean.clear();
        self.unreadable.clear();
    }

    fn doc_path(&self, key: Key) -> PathBuf {
        self.dir.join(NOTES).join(format!("{key}.loro"))
    }

    fn write_doc(&mut self, key: Key) -> io::Result<()> {
        self.readable(key)?;
        let doc = &self.cache[&key];
        self.writer.write(key, doc.to_bytes())?;
        self.clean.insert(key, doc.version());
        Ok(())
    }

    fn set(&mut self, key: Key, entry: Entry) -> io::Result<()> {
        self.writer.index(key, &entry, self.entries.get(&key))?;
        if let Some(old) = self.entries.get(&key)
            && self.by_path.get(&old.path.to_lowercase()) == Some(&key)
        {
            self.by_path.remove(&old.path.to_lowercase());
        }
        self.by_path.insert(entry.path.to_lowercase(), key);
        self.entries.insert(key, entry);
        Ok(())
    }
}

/// Sync's view of the replica: a room is a note, by its key in hex.
impl Docs for Replica {
    fn rooms(&self) -> Vec<String> {
        let mut rooms: Vec<String> = self.entries.keys().chain(self.cache.keys()).chain(&self.known).map(Key::to_string).collect();
        rooms.sort_unstable();
        rooms.dedup();
        // The vault first: where the notes go comes before the notes.
        rooms.insert(0, vault::ROOM.to_string());
        rooms
    }

    fn doc(&mut self, room: &str) -> &NoteDoc {
        match Key::parse(room) {
            Some(key) => {
                // A room new to this device: kept as one from now on.
                if !self.entries.contains_key(&key) && self.known.insert(key) {
                    Replica::doc(self, key);
                    let _ = self.write_doc(key);
                }
                Replica::doc(self, key)
            }
            None if room == vault::ROOM => &self.vault,
            None => {
                let peer = self.peer;
                self.strays.entry(room.to_string()).or_insert_with(|| NoteDoc::new(peer))
            }
        }
    }
}

/// The thread that writes docs. Only the newest bytes for a doc are kept
/// while it waits, so a burst of saves to one note is one write.
struct Writer {
    dir: PathBuf,
    writing: Arc<Mutex<()>>,
    queue: Arc<Mutex<Queue>>,
    tx: Option<mpsc::Sender<Key>>,
    thread: Option<JoinHandle<()>>,
}

struct Queue {
    log: File,
    waiting: HashMap<Key, Pending>,
}

#[derive(Default)]
struct Pending {
    bytes: Vec<u8>,
    /// The version already on disk and the line to publish once the
    /// newest snapshot is there. A sync-only write has no new line.
    index: Option<(Entry, String)>,
}

impl Pending {
    fn publish(&self, log: &mut File) -> io::Result<()> {
        if let Some((_, line)) = &self.index {
            log.write_all(line.as_bytes())?;
        }
        Ok(())
    }
}

impl Writer {
    fn start(dir: PathBuf, log: File) -> Self {
        let queue = Arc::new(Mutex::new(Queue { log, waiting: HashMap::new() }));
        let (tx, rx) = mpsc::channel::<Key>();
        let shared = queue.clone();
        let writing = Arc::new(Mutex::new(()));
        let worker = writing.clone();
        let notes = dir.clone();
        let thread = std::thread::Builder::new()
            .name("carnet-replica".into())
            .spawn(move || {
                for key in rx {
                    let _writing = worker.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(bytes) = shared.lock().ok().and_then(|q| q.waiting.get(&key).map(|p| p.bytes.clone())) else {
                        continue;
                    };
                    let path = notes.join(format!("{key}.loro"));
                    // A failed write must not evict the newest copy. It
                    // may include edits still waiting to reach Markdown.
                    if write_note(&path, &bytes).is_err() { continue; }
                    // Done, unless newer bytes came while it was written;
                    // and taken off again if the note was forgotten
                    // meanwhile (`forget` found no file to remove yet).
                    if let Ok(mut q) = shared.lock() {
                        let Queue { log, waiting } = &mut *q;
                        match waiting.get(&key) {
                            Some(newest) if newest.bytes == bytes && newest.publish(log).is_ok() => {
                                waiting.remove(&key);
                            }
                            Some(_) => {}
                            None => {
                                let _ = fs::remove_file(&path);
                            }
                        }
                    }
                }
            })
            .ok();
        Writer { dir, writing, queue, tx: thread.is_some().then_some(tx), thread }
    }

    /// Never advance the on-disk version before its snapshot. Keep the
    /// key and path current even for a new or renamed note. After a crash
    /// the Markdown can then be recorded from the last durable version.
    fn index(&self, key: Key, entry: &Entry, previous: Option<&Entry>) -> io::Result<()> {
        let line = format_line(key, entry);
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let Queue { log, waiting } = &mut *q;
        let Some(pending) = waiting.get_mut(&key) else { return log.write_all(line.as_bytes()) };
        let base = pending.index.as_ref().map(|(base, _)| base).or(previous);
        let mut disk = base.cloned().unwrap_or_else(|| Entry {
            path: String::new(), hash: text_hash(""), version: Version::default(),
        });
        if base.is_none() || disk.path != entry.path {
            disk.path.clone_from(&entry.path);
            log.write_all(format_line(key, &disk).as_bytes())?;
        }
        pending.index = Some((disk, line));
        Ok(())
    }

    fn forget(&self, key: Key, indexed: bool) -> io::Result<()> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if indexed {
            q.log.write_all(format!("{key}\t-\n").as_bytes())?;
        }
        q.waiting.remove(&key);
        Ok(())
    }

    fn write(&self, key: Key, bytes: Vec<u8>) -> io::Result<()> {
        check_snapshot(&bytes)?;
        if self.tx.is_none() {
            return write_note(&self.dir.join(format!("{key}.loro")), &bytes);
        }
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).waiting.entry(key).or_default().bytes = bytes;
        if let Some(tx) = &self.tx {
            let _ = tx.send(key);
        }
        Ok(())
    }

    /// A doc handed over and not on disk yet.
    fn waiting(&self, key: Key) -> Option<Vec<u8>> {
        self.queue.lock().ok()?.waiting.get(&key).map(|p| p.bytes.clone())
    }
}

/// Closed: what sync took in is kept, and the writer waited for.
impl Drop for Replica {
    fn drop(&mut self) {
        self.unload();
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // One final retry after transient failures, with no racing writer.
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let Queue { log, waiting } = &mut *q;
        for (key, pending) in waiting.drain() {
            let _ = write_note(&self.dir.join(format!("{key}.loro")), &pending.bytes)
                .and_then(|()| pending.publish(log));
        }
    }
}

fn write_note(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("loro.tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(tmp, path)
}

/// FNV-1a over the text's bytes: stable across runs and Rust versions,
/// which `std`'s hasher does not promise.
pub fn text_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3))
}

/// A replica laid out by a newer Carnet than this one: not opened, nor
/// changed. The notes still open from their files, without history or
/// sync, until Carnet is updated.
#[derive(Debug, PartialEq)]
pub struct Newer(pub u32);

impl Newer {
    /// The [`Newer`] an error from [`Replica::open`] is, if it is one.
    pub fn of(e: &io::Error) -> Option<&Newer> {
        e.get_ref()?.downcast_ref()
    }
}

impl fmt::Display for Newer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("These notes' history was written by a newer Carnet. Update Carnet to open it.")
    }
}

impl std::error::Error for Newer {}

/// The layout the replica in `dir` is in: its stamp, or, with none, 1
/// for one made before there were stamps and `layout` for a new one.
fn stamp(dir: &Path, layout: u32) -> io::Result<(u32, bool)> {
    match fs::read_to_string(dir.join(STAMP)) {
        Ok(t) => match t.trim().parse() {
            Ok(n) if n >= 1 => Ok((n, true)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "the replica's version doesn't read")),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let old = [INDEX, NOTES, VAULT, APPLIED].iter().any(|f| dir.join(f).exists());
            Ok((if old { 1 } else { layout }, false))
        }
        Err(e) => Err(e),
    }
}

/// The replica in `dir` brought to `layout` by `steps`, stamped after
/// each; or, stamped newer than `layout`, left alone and refused.
fn settle(dir: &Path, steps: &[Upgrade], layout: u32) -> io::Result<()> {
    let (mut at, stamped) = stamp(dir, layout)?;
    if at > layout {
        return Err(io::Error::other(Newer(at)));
    }
    if at == layout && !stamped {
        return set_stamp(dir, layout);
    }
    while at < layout {
        steps[at as usize - 1](dir)?;
        at += 1;
        set_stamp(dir, at)?;
    }
    Ok(())
}

/// The stamp, whole or not at all, and on the disk before anything goes
/// on: a step is never taken as done that is not.
fn set_stamp(dir: &Path, layout: u32) -> io::Result<()> {
    let path = dir.join(STAMP);
    let tmp = path.with_extension("tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(format!("{layout}\n").as_bytes())?;
    f.sync_all()?;
    fs::rename(&tmp, &path)?;
    // The rename itself, kept: a folder can be synced on Unix only.
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// NoteDoc::to_bytes returns an empty vector if the snapshot export
/// failed. Even a blank note has a nonempty Loro snapshot.
fn check_snapshot(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "failed to export history"));
    }
    Ok(())
}

/// Preserve every damaged snapshot, including a previous recovery
/// copy. On a full disk the original stays in place and remains protected.
fn set_aside(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut backup = path.with_extension("loro.bad");
    let mut file = loop {
        match File::create_new(&backup) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                backup = path.with_extension(format!("loro.{:016x}.bad", random_u64()));
            }
            result => break result?,
        }
    };
    file.write_all(bytes).and_then(|()| file.sync_all()).inspect_err(|_| {
        let _ = fs::remove_file(&backup);
    })?;
    fs::remove_file(path)
}

/// `bytes` at `path`, whole or not at all: written beside it, then moved.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

/// `key \t hash \t version \t path`, the path last: it is the one part
/// that could hold a tab.
fn format_line(key: Key, e: &Entry) -> String {
    let version: String = e.version.to_bytes().iter().map(|b| format!("{b:02x}")).collect();
    format!("{key}\t{:016x}\t{version}\t{}\n", e.hash, e.path)
}

/// A note [forgotten](Replica::forget): its key, then `-`.
fn parse_gone(line: &str) -> Option<Key> {
    let (key, rest) = line.split_once('\t')?;
    (rest == "-").then(|| Key::parse(key)).flatten()
}

fn parse_line(line: &str) -> Option<(Key, Entry)> {
    let mut parts = line.splitn(4, '\t');
    let key = Key::parse(parts.next()?)?;
    let hash = u64::from_str_radix(parts.next()?, 16).ok()?;
    let hex = parts.next()?;
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| hex.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok()))
        .collect::<Option<Vec<u8>>>()?;
    let version = Version::from_bytes(&bytes)?;
    let path = parts.next()?.to_string();
    Some((key, Entry { path, hash, version }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("carnet-replica-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    /// A device catching up takes in more notes than stay in memory before
    /// the store writes one: none is lost, each stays a room (after a
    /// restart too), and one forgotten goes.
    #[test]
    fn rooms_sync_made_are_kept_past_memory_and_restarts() {
        let dir = temp("catching-up");
        let keys: Vec<Key> = (0..CACHED * 2 + 5).map(|_| Key::random()).collect();
        {
            let mut r = Replica::open(&dir).unwrap();
            // As the session does: a doc made for each room it's told of,
            // then what the server holds of each taken in.
            for k in &keys {
                let _ = Docs::doc(&mut r, &k.to_string());
            }
            for (i, k) in keys.iter().enumerate() {
                let other = NoteDoc::new(7);
                other.record(&format!("note {i}\n"), Origin::Save);
                Docs::doc(&mut r, &k.to_string()).import(&other.to_bytes()).unwrap();
            }
            for (i, k) in keys.iter().enumerate() {
                assert_eq!(r.text(*k), format!("note {i}\n"), "the words taken in");
            }
            assert_eq!(r.rooms().len(), keys.len() + 1);
        }
        let mut r = Replica::open(&dir).unwrap();
        assert_eq!(r.rooms().len(), keys.len() + 1, "still rooms after a restart");
        assert_eq!(r.text(keys[0]), "note 0\n");
        // An empty one, told of and not come: a room too.
        let empty = Key::random();
        let _ = Docs::doc(&mut r, &empty.to_string());
        drop(r);
        let mut r = Replica::open(&dir).unwrap();
        assert!(r.rooms().contains(&empty.to_string()));
        r.forget(empty).unwrap();
        assert!(!r.rooms().contains(&empty.to_string()));
        drop(r);
        assert!(!Replica::open(&dir).unwrap().rooms().contains(&empty.to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_note_forgotten_is_gone_for_good() {
        let dir = temp("forget");
        let (a, b) = (Key::random(), Key::random());
        {
            let mut r = Replica::open(&dir).unwrap();
            r.record(a, "a.md", "kept\n", Origin::Save).unwrap();
            r.record(b, "b.md", "welcome\n", Origin::Save).unwrap();
            r.forget(b).unwrap();
            assert_eq!(r.keys(), [a]);
            assert_eq!(r.rooms(), [crate::vault::ROOM.to_string(), a.to_string()], "not sent (the vault, always)");
            assert_eq!(r.key_for("b.md", "welcome\n", |_| false, |_| false), None);
        }
        let mut r = Replica::open(&dir).unwrap();
        assert_eq!(r.keys(), [a], "nor back after a restart");
        assert_eq!(r.text(a), "kept\n");
        assert!(!r.doc_path(b).exists());
        r.forget(b).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn notes_are_remembered_across_runs() {
        let dir = temp("runs");
        let k = Key::random();
        {
            let mut r = Replica::open(&dir).unwrap();
            r.record(k, "Shop.md", "# Shop\n\n- milk\n", Origin::Save).unwrap();
            r.record(k, "Shop.md", "# Shop\n\n- milk\n- eggs\n", Origin::Save).unwrap();
        }
        let mut r = Replica::open(&dir).unwrap();
        let e = r.entry(k).unwrap().clone();
        assert_eq!((e.path.as_str(), e.hash), ("Shop.md", text_hash("# Shop\n\n- milk\n- eggs\n")));
        assert_eq!(r.doc(k).text(), "# Shop\n\n- milk\n- eggs\n");
        assert_eq!(r.key_for("shop.MD", "", |_| false, |_| true), Some(k), "paths compare without case");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_renamed_elsewhere_is_the_same_note() {
        let dir = temp("rename");
        let mut r = Replica::open(&dir).unwrap();
        let (a, b) = (Key::random(), Key::random());
        r.record(a, "Old name.md", "# Plan\n", Origin::Save).unwrap();
        r.record(b, "Other.md", "# Other\n", Origin::Save).unwrap();
        // Old name.md is gone, New name.md holds what it held.
        let gone = |p: &str| p != "Old name.md";
        assert_eq!(r.key_for("New name.md", "# Plan\n", |_| false, gone), Some(a));
        // Not when it is still there: that is a copy.
        assert_eq!(r.key_for("Copy.md", "# Plan\n", |_| false, |_| true), None);
        // Not when that note is open already.
        assert_eq!(r.key_for("New name.md", "# Plan\n", |k| k == a, gone), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_index_is_compacted_and_a_bad_doc_set_aside() {
        let dir = temp("compact");
        let k = Key::random();
        {
            let mut r = Replica::open(&dir).unwrap();
            // A burst of saves may be coalesced. Each new path, though,
            // must reach the log even while its snapshot is waiting.
            for i in 0..200 {
                r.record(k, &format!("Log {i}.md"), &format!("line {i}\n"), Origin::Save).unwrap();
            }
        }
        assert!(fs::read_to_string(dir.join(INDEX)).unwrap().lines().count() >= 200);
        let mut r = Replica::open(&dir).unwrap();
        assert_eq!(r.key_at_path("Log 199.md"), Some(k));
        assert_eq!(r.checked_text(k).unwrap(), "line 199\n");
        drop(r);
        let lines = fs::read_to_string(dir.join(INDEX)).unwrap().lines().count();
        assert_eq!(lines, 1);
        fs::write(dir.join(NOTES).join(format!("{k}.loro")), b"not a doc").unwrap();
        let mut r = Replica::open(&dir).unwrap();
        r.record(k, "Log.md", "rebuilt\n", Origin::Save).unwrap();
        assert_eq!(r.doc(k).text(), "rebuilt\n");
        assert!(dir.join(NOTES).join(format!("{k}.loro.bad")).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn indexed_history_must_belong_to_the_note_even_when_versions_match() {
        let dir = temp("mixed-snapshots");
        let (a, b) = (Key::random(), Key::random());
        let mut r = Replica::open(&dir).unwrap();
        r.record(a, "One.md", "one", Origin::Save).unwrap();
        r.record(b, "Two.md", "two", Origin::Save).unwrap();
        // A single run uses one peer. These two documents have exactly
        // the same frontiers, even though their words differ.
        assert_eq!(r.entry(a).unwrap().version, r.entry(b).unwrap().version);
        let (pa, pb) = (r.doc_path(a), r.doc_path(b));
        drop(r);
        fs::copy(&pb, &pa).unwrap();
        let before = snapshot(&dir);
        let mut r = Replica::open(&dir).unwrap();
        assert!(Docs::doc(&mut r, &a.to_string()).version_vector().is_empty(), "no foreign updates sent");
        assert!(r.record(a, "One.md", "edited", Origin::Save).is_err());
        assert!(Docs::doc(&mut r, &a.to_string()).version_vector().is_empty(), "the placeholder must stay empty");
        assert!(r.persist(a).is_err());
        assert_eq!(r.text(b), "two");
        drop(r);
        assert_eq!(snapshot(&dir), before);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn indexed_history_missing_after_a_partial_restore_is_not_a_blank_doc() {
        let dir = temp("missing-history");
        let key = Key::random();
        let mut r = Replica::open(&dir).unwrap();
        r.record(key, "One.md", "only copy", Origin::Save).unwrap();
        r.record(key, "One.md", "", Origin::Save).unwrap();
        let path = r.doc_path(key);
        drop(r);
        fs::remove_file(&path).unwrap();
        let mut r = Replica::open(&dir).unwrap();
        assert!(r.record(key, "One.md", "new text", Origin::Save).is_err());
        assert!(r.persist(key).is_err());
        drop(r);
        assert!(!path.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_bytes_cannot_be_applied_as_a_remote_clear() {
        let dir = temp("failed-decode");
        let key = Key::random();
        let mut r = Replica::open(&dir).unwrap();
        r.record(key, "One.md", "keep these words", Origin::Save).unwrap();
        let path = r.doc_path(key);
        drop(r);
        fs::write(&path, b"corrupt history").unwrap();
        let mut r = Replica::open(&dir).unwrap();
        assert!(r.checked_text(key).is_err());
        assert!(r.persist(key).is_err());
        drop(r);
        assert!(snapshot(&dir).iter().any(|(_, bytes)| bytes == b"corrupt history"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pending_remote_changes_still_open_with_an_older_file_version() {
        let dir = temp("remote-ahead");
        let key = Key::random();
        let blank = Key::random();
        let mut r = Replica::open(&dir).unwrap();
        r.record(key, "One.md", "before", Origin::Save).unwrap();
        r.record(blank, "Blank.md", "", Origin::Import).unwrap();
        let indexed = r.entry(key).unwrap().version.clone();
        let remote = NoteDoc::load(&r.doc(key).to_bytes(), 77).unwrap();
        remote.record("after", Origin::Save);
        r.doc(key).import(&remote.updates()).unwrap();
        r.persist(key).unwrap();
        r.vault().set_folder("Trips", true);
        r.persist_vault().unwrap();
        r.set_applied().unwrap();
        r.vault().set_folder("New", true);
        r.persist_vault().unwrap();
        drop(r);
        let mut r = Replica::open(&dir).unwrap();
        assert_eq!(r.checked_text(key).unwrap(), "after");
        assert_eq!(r.text_at(key, &indexed).unwrap(), "before");
        assert_eq!(r.checked_text(blank).unwrap(), "");
        assert!(r.vault().folders().contains("New"));
        assert!(!r.vault().layout_at(r.applied()).folders.contains("New"));
        drop(r);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_valid_note_snapshot_cannot_be_used_as_the_vault() {
        let dir = temp("note-as-vault");
        let mut r = Replica::open(&dir).unwrap();
        r.vault().set_folder("Trips", true);
        r.persist_vault().unwrap();
        r.set_applied().unwrap();
        let key = Key::random();
        r.record(key, "Plan.md", "private words", Origin::Save).unwrap();
        let path = r.doc_path(key);
        drop(r);
        fs::copy(path, dir.join(VAULT)).unwrap();
        assert!(Replica::open(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_applied_version_needs_its_actual_vault() {
        let dir = temp("mismatched-vault");
        let mut r = Replica::open(&dir).unwrap();
        r.vault().set_folder("Trips", true);
        r.persist_vault().unwrap();
        r.set_applied().unwrap();
        drop(r);
        let path = dir.join(VAULT);
        fs::remove_file(&path).unwrap();
        assert!(Replica::open(&dir).is_err());
        let other = NoteDoc::new(42);
        other.set_folder("Other", true);
        fs::write(&path, other.to_bytes()).unwrap();
        assert!(Replica::open(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pending_snapshots_follow_moves_and_never_undo_a_forget() {
        let dir = temp("writer-move");
        let (moved, gone) = (Key::random(), Key::random());
        let mut r = Replica::open(&dir).unwrap();
        let blocked = r.doc_path(moved).with_extension("loro.tmp");
        let forgotten = r.doc_path(gone).with_extension("loro.tmp");
        fs::create_dir(&blocked).unwrap();
        fs::create_dir(&forgotten).unwrap();
        r.record(moved, "One.md", "new", Origin::Save).unwrap();
        r.moved(moved, "Work/One.md").unwrap();
        r.record(gone, "Two.md", "temporary", Origin::Save).unwrap();
        r.forget(gone).unwrap();
        fs::remove_dir(forgotten).unwrap();
        drop(r);
        fs::remove_dir(blocked).unwrap();
        let mut r = Replica::open(&dir).unwrap();
        assert_eq!(r.key_at_path("Work/One.md"), Some(moved));
        assert_eq!(r.key_at_path("One.md"), None);
        assert!(!r.rooms().contains(&gone.to_string()));
        r.record(moved, "Work/One.md", "new", Origin::OtherApp).unwrap();
        assert_eq!(r.checked_text(moved).unwrap(), "new");
        drop(r);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_snapshot_write_blocked_through_exit_can_catch_up_from_markdown() {
        let dir = temp("writer-restart");
        let key = Key::random();
        let mut r = Replica::open(&dir).unwrap();
        r.record(key, "One.md", "before", Origin::Save).unwrap();
        let original = r.entry(key).unwrap().version.clone();
        let tmp = r.doc_path(key).with_extension("loro.tmp");
        drop(r);

        fs::create_dir(&tmp).unwrap();
        let mut r = Replica::open(&dir).unwrap();
        r.record(key, "One.md", "after", Origin::Save).unwrap();
        r.record(key, "One.md", "after again", Origin::Save).unwrap();
        assert_eq!(r.checked_text(key).unwrap(), "after again");
        drop(r);

        fs::remove_dir(tmp).unwrap();
        let mut r = Replica::open(&dir).unwrap();
        // Startup records the current file against the last durable
        // snapshot. Both the old history and new words remain usable.
        r.record(key, "One.md", "after again", Origin::OtherApp).unwrap();
        assert_eq!(r.checked_text(key).unwrap(), "after again");
        assert_eq!(r.text_at(key, &original).unwrap(), "before");
        drop(r);
        assert_eq!(Replica::open(&dir).unwrap().checked_text(key).unwrap(), "after again");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_background_write_still_serves_the_newest_history() {
        let dir = temp("failed-writer");
        let key = Key::random();
        let mut r = Replica::open(&dir).unwrap();
        r.record(key, "One.md", "before", Origin::Save).unwrap();
        let path = r.doc_path(key);
        drop(r);
        let mut r = Replica::open(&dir).unwrap();
        let tmp = path.with_extension("loro.tmp");
        fs::create_dir(&tmp).unwrap();
        r.record(key, "One.md", "after", Origin::Save).unwrap();
        r.unload();
        r.writer.tx = None;
        r.writer.thread.take().unwrap().join().unwrap();
        fs::remove_dir(tmp).unwrap();
        assert_eq!(r.text(key), "after");
        drop(r);
        assert_eq!(Replica::open(&dir).unwrap().text(key), "after");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn damaged_vault_metadata_never_opens_as_an_empty_vault() {
        for name in [VAULT, APPLIED] {
            let dir = temp(name);
            {
                let mut r = Replica::open(&dir).unwrap();
                r.vault().set_folder("Trips", true);
                r.persist_vault().unwrap();
                r.set_applied().unwrap();
                r.record(Key::random(), "Trips/Plan.md", "Only copy", Origin::Save).unwrap();
            }
            fs::write(dir.join(name), b"not a snapshot").unwrap();
            let before = snapshot(&dir);
            assert!(Replica::open(&dir).is_err(), "opened a damaged {name}");
            assert_eq!(snapshot(&dir), before);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn damaged_index_is_never_compacted_or_appended_to() {
        let dir = temp("damaged-index");
        let key = Key::random();
        {
            let mut r = Replica::open(&dir).unwrap();
            for i in 0..80 {
                r.record(key, &format!("Trip {i}.md"), &format!("revision {i}"), Origin::Save).unwrap();
            }
        }
        let original = fs::read_to_string(dir.join(INDEX)).unwrap();
        for text in [format!("{original}damaged line\n"), original.trim_end().to_string()] {
            fs::write(dir.join(INDEX), &text).unwrap();
            assert!(Replica::open(&dir).is_err());
            assert_eq!(fs::read_to_string(dir.join(INDEX)).unwrap(), text);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_second_damaged_doc_never_replaces_an_earlier_recovery_copy() {
        let dir = temp("second-damage");
        let key = Key::random();
        let mut r = Replica::open(&dir).unwrap();
        let path = r.doc_path(key);
        let previous = path.with_extension("loro.bad");
        fs::write(&previous, b"first recovery").unwrap();
        fs::write(&path, b"second recovery").unwrap();
        r.record(key, "Trip.md", "Markdown restored", Origin::Save).unwrap();
        drop(r);
        assert_eq!(fs::read(previous).unwrap(), b"first recovery");
        assert!(snapshot(&dir).iter().any(|(_, bytes)| bytes == b"second recovery"));
        assert_eq!(Replica::open(&dir).unwrap().text(key), "Markdown restored");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_transient_history_read_error_cannot_replace_the_original_doc() {
        let dir = temp("transient-history");
        let key = Key::random();
        let mut r = Replica::open(&dir).unwrap();
        let path = r.doc_path(key);
        let original = NoteDoc::new(23);
        original.record("An older version", Origin::Import);
        original.record("Current text", Origin::Save);
        let bytes = original.to_bytes();
        fs::create_dir(&path).unwrap();
        // A failed read returned no history. The file then becomes
        // readable before the next save, while a placeholder is cached.
        let _ = r.text(key);
        fs::remove_dir(&path).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(r.record(key, "Trip.md", "New edit", Origin::Save).is_err());
        drop(r);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_snapshot_export_never_empties_existing_history() {
        let dir = temp("empty-export");
        let key = Key::random();
        let r = Replica::open(&dir).unwrap();
        let path = r.doc_path(key);
        let original = NoteDoc::new(15);
        original.record("Existing version", Origin::Save);
        let bytes = original.to_bytes();
        fs::write(&path, &bytes).unwrap();
        assert!(r.writer.write(key, Vec::new()).is_err());
        drop(r);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Every file under `dir`, and what it holds.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p.clone());
                    out.push((p, Vec::new()));
                } else {
                    out.push((p.clone(), fs::read(&p).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn a_replica_from_before_stamps_is_stamped_and_reads_as_it_did() {
        let dir = temp("unstamped");
        let k = Key::random();
        {
            let mut r = Replica::open(&dir).unwrap();
            r.record(k, "Plan.md", "# Plan\n", Origin::Save).unwrap();
        }
        assert_eq!(fs::read_to_string(dir.join(STAMP)).unwrap(), format!("{LAYOUT}\n"), "a new one, stamped");
        // As a release before stamps left it.
        fs::remove_file(dir.join(STAMP)).unwrap();
        let mut r = Replica::open(&dir).unwrap();
        assert_eq!(r.text(k), "# Plan\n");
        assert_eq!(fs::read_to_string(dir.join(STAMP)).unwrap(), "1\n");
        drop(r);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_older_layout_is_brought_up_a_step_at_a_time() {
        let dir = temp("upgrade");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(INDEX), "").unwrap();
        // Layout 1 to 2 puts a file down; 2 to 3 fails the first time.
        fn one(d: &Path) -> io::Result<()> {
            fs::write(d.join("two"), "2")
        }
        fn two(d: &Path) -> io::Result<()> {
            if !d.join("try").exists() {
                fs::write(d.join("try"), "")?;
                return Err(io::Error::other("cut short"));
            }
            fs::write(d.join("three"), "3")
        }
        let steps: &[Upgrade] = &[one, two];
        assert!(settle(&dir, steps, 3).is_err());
        assert_eq!(fs::read_to_string(dir.join(STAMP)).unwrap(), "2\n", "the step done, kept");
        assert!(!dir.join("three").exists());
        settle(&dir, steps, 3).unwrap();
        assert_eq!(fs::read_to_string(dir.join(STAMP)).unwrap(), "3\n");
        assert!(dir.join("three").exists());
        // Done: no step runs again.
        fs::remove_file(dir.join("two")).unwrap();
        settle(&dir, steps, 3).unwrap();
        assert!(!dir.join("two").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_newer_layout_is_refused_and_left_as_it_is() {
        let dir = temp("newer");
        let k = Key::random();
        {
            let mut r = Replica::open(&dir).unwrap();
            r.record(k, "Plan.md", "# Plan\n", Origin::Save).unwrap();
        }
        fs::write(dir.join(STAMP), format!("{}\n", LAYOUT + 1)).unwrap();
        let before = snapshot(&dir);
        let Err(e) = Replica::open(&dir) else { panic!("opened a newer replica") };
        assert_eq!(Newer::of(&e), Some(&Newer(LAYOUT + 1)));
        assert!(e.to_string().contains("newer Carnet"));
        assert_eq!(snapshot(&dir), before, "untouched");
        fs::write(dir.join(STAMP), "two\n").unwrap();
        assert!(Replica::open(&dir).is_err_and(|e| Newer::of(&e).is_none()), "nor one it can't read");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_merge_starts_from_what_the_file_last_held() {
        let dir = temp("merge");
        let mut r = Replica::open(&dir).unwrap();
        let k = Key::random();
        r.record(k, "Shop.md", "- milk\n- eggs\n", Origin::Save).unwrap();
        let merged = r.merge(k, "- milk\n- [x] eggs\n", "- oat milk\n- eggs\n").unwrap().unwrap();
        assert_eq!(merged, "- oat milk\n- [x] eggs\n");
        r.record(k, "Shop.md", &merged, Origin::Save).unwrap();
        assert_eq!(r.entry(k).unwrap().hash, text_hash(&merged));
        assert_eq!(r.merge(Key::random(), "a", "b").unwrap(), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
