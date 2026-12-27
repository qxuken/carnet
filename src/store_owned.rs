//! Whose a file is (docs/SYNC.md §4).
//!
//! Carnet's are the ones in the notes folder's attachments folder: where a
//! paste, a drop, the paperclip, an import or an export's gathering puts them. They sync,
//! and Carnet may tidy them away. Any other file a note shows or links to (beside
//! its note, elsewhere in the folder, or outside it) is the user's: shown,
//! never synced, never moved or removed but when the user asks for it
//! (Move into Carnet, Copy into Carnet).
//!
//! The sweep: a file of Carnet's nothing shows or links to any more (no note, a
//! note in Deleted included; no version of one; no text in the trash) for
//! [`SWEEP_GRACE`] goes to `.trash/attachments/`, where it can be put back
//! by hand, and is dropped in the vault, so other devices drop their
//! copies and the server, after its own 30 days, the blob.

use super::*;

/// How long a file of Carnet's goes unshown before the sweep takes it:
/// a week, so one taken out by mistake and put back within days, or one a
/// note on another device shows and whose text hasn't come yet, stays.
pub const SWEEP_GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Beside `pictures.txt` in the replica's folder: each file of Carnet's
/// seen unshown, and since when (`path`, tab, milliseconds since 1970).
const UNSHOWN: &str = "unshown.txt";

/// Whether a path from the notes folder (`/` between parts) is in the
/// attachments folder, case aside, and goes nowhere else: each of its
/// parts a plain name ([`is_plain_path`](carnet_core::name::is_plain_path):
/// no `..`, no `\`, no drive).
pub fn is_owned(rel: &str) -> bool {
    carnet_core::name::is_plain_path(rel)
        && rel.split_once('/').is_some_and(|(top, rest)| top.eq_ignore_ascii_case(ATTACHMENTS) && !rest.is_empty())
}

/// Whether two paths name one file, `..` worked out and case aside, as
/// the file systems notes mostly live on see names.
pub fn same_file(a: &Path, b: &Path) -> bool {
    let (x, y) = (path_parts(a), path_parts(b));
    x.len() == y.len() && x.iter().zip(&y).all(|(p, q)| p.eq_ignore_ascii_case(q))
}

/// A path under `dir` as its parts from there, joined with `/`, as they
/// are written. `None` for one outside it.
fn rel_under(dir: &Path, p: &Path) -> Option<String> {
    let (d, q) = (path_parts(dir), path_parts(p));
    if q.len() <= d.len() || !d.iter().zip(&q).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
        return None;
    }
    Some(q[d.len()..].join("/"))
}

fn millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The pictures in a doc that `edits` names (block id, src) given those
/// `src`s. True if any changed.
pub fn set_srcs(doc: &mut Doc, edits: &[(u64, String)]) -> bool {
    let mut changed = false;
    for (id, new) in edits {
        let Some(i) = doc.index_of(*id) else { continue };
        if matches!(&doc.blocks()[i].kind, Kind::Image { src, .. } if src != new)
            && let Kind::Image { src, .. } = &mut doc.block_mut(i).kind
        {
            *src = new.clone();
            changed = true;
        }
    }
    changed
}

/// The pictures among a doc's table cells' words that `edits` names (the
/// `src` it has, whether an Obsidian embed names it, the `src` it gets)
/// given those `src`s. True if any changed.
pub fn set_cell_srcs(doc: &mut Doc, edits: &[(String, bool, String)]) -> bool {
    if edits.is_empty() {
        return false;
    }
    let mut changed = false;
    for i in 0..doc.len() {
        let Kind::Table(t) = &doc.blocks()[i].kind else { continue };
        let mut cells = t.clone();
        let mut here = false;
        for cell in cells.rows.iter_mut().flat_map(|r| r.cells.iter_mut()) {
            let to = |p: &carnet_core::doc::CellPicture| edits.iter().find(|(src, wiki, _)| *src == p.src && *wiki == p.wiki).map(|(_, _, new)| new.clone());
            if let Some(new) = carnet_core::doc::relink_cell(cell, to) {
                *cell = new;
                here = true;
            }
        }
        if here {
            doc.block_mut(i).kind = Kind::Table(cells);
            changed = true;
        }
    }
    changed
}

/// What Move into Carnet did: enough to undo it.
#[derive(Clone, Debug, PartialEq)]
pub struct Moved {
    /// Where the picture was, and where it is now.
    pub from: PathBuf,
    pub to: PathBuf,
    /// The notes that show it there now, by id, each with the pictures'
    /// `src`s as they were (block id, src).
    pub notes: Vec<(u64, Vec<(u64, String)>)>,
    /// Notes in Deleted that show it there now: their file, and the text
    /// before and after.
    pub trashed: Vec<(PathBuf, String, String)>,
    /// The file couldn't be taken from where it was (a folder Carnet may
    /// not write to): it's there still, and a copy is Carnet's.
    pub left: bool,
}

/// Repeating Copy and Undo can leave an identical copy at the recovery
/// path. Only reuse a regular file that matches through the last byte.
fn identical_attachments(a: &Path, b: &Path) -> io::Result<bool> {
    use std::io::Read;
    let (left, right) = (fs::symlink_metadata(a)?, fs::symlink_metadata(b)?);
    if !left.is_file() || !right.is_file() || left.len() != right.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (fs::File::open(a)?, fs::File::open(b)?);
    let (mut x, mut y) = ([0u8; 32768], [0u8; 32768]);
    let mut remaining = left.len();
    while remaining > 0 {
        let n = remaining.min(x.len() as u64) as usize;
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
        remaining -= n as u64;
    }
    Ok(a.read(&mut x[..1])? == 0 && b.read(&mut y[..1])? == 0)
}

impl Store {
    /// Whether the file at `path` is Carnet's: in the attachments folder.
    pub fn owns(&self, path: &Path) -> bool {
        key_under(&self.dir, path).is_some_and(|k| is_owned(&k))
    }

    /// The `src` a note in `folder` shows the file at `to` by: its path
    /// from the note, or an Obsidian embed's from the notes folder; one
    /// outside the notes folder by its full path.
    pub fn src_for(&self, folder: &str, to: &Path, wiki: bool) -> String {
        match rel_under(&self.dir, to) {
            Some(rel) if wiki => rel,
            Some(_) => encode_src(&relative(&self.folder_dir(folder), to)),
            None => format!("file://{}", encode_src(&to.to_string_lossy().replace('\\', "/"))),
        }
    }

    /// Note `i`'s pictures that show the file at `file`: each one's block
    /// and its `src`, and whether an Obsidian embed names it.
    fn showing(&self, i: usize, file: &Path) -> Vec<(u64, String, bool)> {
        let n = &self.notes[i];
        n.doc
            .blocks()
            .iter()
            .filter_map(|b| match &b.kind {
                Kind::Image { src, wiki, .. } if self.picture_file(&n.folder, src, *wiki).is_some_and(|p| same_file(&p, file)) => {
                    Some((b.id, src.clone(), *wiki))
                }
                _ => None,
            })
            .collect()
    }

    /// Note `i`'s pictures among its table cells' words that show the file
    /// at `file`: each one's `src`, whether an Obsidian embed names it,
    /// and the `src` that shows `to` instead ([`set_cell_srcs`]).
    pub fn cell_relinks(&self, i: usize, file: &Path, to: &Path) -> Vec<(String, bool, String)> {
        let n = &self.notes[i];
        let mut out: Vec<(String, bool, String)> = Vec::new();
        for b in n.doc.blocks() {
            let Kind::Table(t) = &b.kind else { continue };
            for cell in t.rows.iter().flat_map(|r| &r.cells) {
                for p in carnet_core::inline::cell_pictures(cell) {
                    if self.picture_file(&n.folder, &p.src, p.wiki).is_some_and(|f| same_file(&f, file)) && !out.iter().any(|(s, w, _)| *s == p.src && *w == p.wiki) {
                        let new = self.src_for(&n.folder, to, p.wiki);
                        out.push((p.src, p.wiki, new));
                    }
                }
            }
        }
        out
    }

    /// Note `i`'s pictures that show the file at `file`, each with the
    /// `src` that shows `to` instead.
    pub fn relinks(&self, i: usize, file: &Path, to: &Path) -> Vec<(u64, String)> {
        let folder = &self.notes[i].folder;
        self.showing(i, file).into_iter().map(|(id, _, wiki)| (id, self.src_for(folder, to, wiki))).collect()
    }

    /// A copy of the file at `from` in the attachments folder, under its
    /// own name made plain, or the first such name free there. With
    /// `link`, the same file under a second name where the system allows
    /// (what a move does before the old name goes).
    pub fn copy_in(&self, from: &Path, link: bool) -> io::Result<PathBuf> {
        // A picture's own kind, or another that opens to be read, or a
        // picture's: a picture is never named as one that could run.
        let ext = from
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_lowercase)
            .filter(|e| !e.is_empty() && !doc::could_run(&format!("x.{e}")));
        self.copy_in_as(from, link, ext.as_deref().unwrap_or("png"))
    }

    /// A file of any kind from elsewhere (a picture, a PDF, a `README`, a
    /// program) copied in under its own name made plain, its kind kept,
    /// lowercase, or none for one with none.
    pub fn copy_in_file(&self, from: &Path) -> io::Result<PathBuf> {
        let ext = from.extension().and_then(|e| e.to_str()).map(str::to_lowercase).unwrap_or_default();
        self.copy_in_as(from, false, &ext)
    }

    fn copy_in_as(&self, from: &Path, link: bool, ext: &str) -> io::Result<PathBuf> {
        let dir = self.dir.join(ATTACHMENTS);
        fs::create_dir_all(&dir)?;
        let stem = slug(&stem_of(from)).replace(' ', "-");
        let to = free_file(&dir, &stem, ext);
        if !(link && fs::hard_link(from, &to).is_ok()) {
            fs::copy(from, &to)?;
            // A copy is a file to open, whatever the one it came from
            // was: on a Mac or Linux, not a program by its mode (a
            // `README` that ran). A second name for the user's own file
            // is that file, left as it is.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = fs::metadata(&to) {
                    let mut mode = meta.permissions();
                    mode.set_mode(mode.mode() & !0o111);
                    let _ = fs::set_permissions(&to, mode);
                }
            }
        }
        Ok(to)
    }

    /// Move into Carnet: the user's picture at `from` into the attachments
    /// folder, under a free name, and every note that shows it (one in
    /// Deleted too) shows it there, saved as any edit is, so its history
    /// and sync see it. Then it's Carnet's, and syncs. The notes are
    /// written before the old file goes, so none ever shows nothing; if
    /// one can't be, the old file stays where it was.
    pub fn move_picture(&mut self, from: &Path) -> io::Result<Moved> {
        if !from.is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "the picture isn't there any more"));
        }
        if self.owns(from) {
            return Err(io::Error::other("it's in Carnet already"));
        }
        let to = self.copy_in(from, true)?;
        let mut moved = Moved { from: from.to_path_buf(), to: to.clone(), notes: Vec::new(), trashed: Vec::new(), left: false };
        if let Err(e) = self.show_elsewhere(from, &to, &mut moved) {
            self.index_files();
            return Err(e);
        }
        moved.left = fs::remove_file(from).is_err();
        if !moved.left {
            self.unname_picture(from);
        }
        self.index_files();
        Ok(moved)
    }

    /// Move into Carnet taken back: the picture where it was, and the
    /// notes showing it as they did, where nothing changed them since.
    pub fn unmove_picture(&mut self, m: &Moved) -> io::Result<()> {
        if !m.to.is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "it isn't in the attachments folder any more"));
        }
        if !m.left {
            if m.from.exists() {
                return Err(io::Error::other("another file is where it was"));
            }
            if let Some(dir) = m.from.parent() {
                fs::create_dir_all(dir)?;
            }
            // The attachment may outlive the move in another note
            // or its history. Editing the original must not change it.
            write_staged(&m.from, spare_stage(&m.from), publish_attachment, |_, tmp| {
                fs::copy(&m.to, tmp).map(|_| ())
            })?;
        }
        for (id, srcs) in &m.notes {
            let Some(i) = self.notes.iter().position(|n| n.id == *id) else { continue };
            let still: Vec<u64> = self.showing(i, &m.to).into_iter().map(|(b, ..)| b).collect();
            let back: Vec<(u64, String)> = srcs.iter().filter(|(b, _)| still.contains(b)).cloned().collect();
            // A cell's: shown where it was again, by its path from there.
            let cells = self.cell_relinks(i, &m.to, &m.from);
            if set_srcs(&mut self.notes[i].doc, &back) | set_cell_srcs(&mut self.notes[i].doc, &cells) {
                self.notes[i].touch();
                self.save(i, false)?;
            }
        }
        for (path, before, after) in &m.trashed {
            if fs::read_to_string(path).is_ok_and(|t| t == *after) {
                write_atomic(path, before)?;
                self.record_trashed(path, before);
            }
        }
        // Keep the copy if another note uses it, otherwise leave it
        // recoverable for a historical version. If cleanup fails, the
        // undo itself succeeded and the next sweep can retry.
        let _ = self.take_back_copy(&m.to);
        self.index_files();
        Ok(())
    }

    /// Every note that shows the file at `from` (in Deleted too) shows `to`
    /// instead, saved; what was rewritten kept in `moved`.
    fn show_elsewhere(&mut self, from: &Path, to: &Path, moved: &mut Moved) -> io::Result<()> {
        for i in 0..self.notes.len() {
            let before = self.showing(i, from);
            let cells = self.cell_relinks(i, from, to);
            if before.is_empty() && cells.is_empty() {
                continue;
            }
            let edits = self.relinks(i, from, to);
            set_srcs(&mut self.notes[i].doc, &edits);
            set_cell_srcs(&mut self.notes[i].doc, &cells);
            self.notes[i].touch();
            self.save(i, false)?;
            moved.notes.push((self.notes[i].id, before.into_iter().map(|(b, src, _)| (b, src)).collect()));
        }
        // In Deleted: their files, as written, by where they came from.
        for (_, rel, folder) in self.in_trash() {
            let path = self.dir.join(&rel);
            let Ok(text) = fs::read_to_string(&path) else { continue };
            let Some(new) = self.rewrite_links(&folder, &text, from, to) else { continue };
            write_atomic(&path, &new)?;
            self.record_trashed(&path, &new);
            moved.trashed.push((path, text, new));
        }
        Ok(())
    }

    /// The notes in Deleted this device's history knows: each one's key,
    /// its path from the notes folder, and the folder it came from (what
    /// its pictures' paths are from): as the vault says, else as the
    /// trash does.
    pub(super) fn in_trash(&self) -> Vec<(Key, String, String)> {
        let Some(r) = &self.replica else { return Vec::new() };
        let origins = self.origins();
        let mut out = Vec::new();
        for key in r.keys() {
            let Some(rel) = r.entry(key).map(|e| e.path.clone()) else { continue };
            let Some(inner) = rel.strip_prefix(&format!("{TRASH}/")) else { continue };
            let folder = r.vault().place(key).map(|p| p.folder).unwrap_or_else(|| {
                let parts: Vec<&str> = inner.split('/').collect();
                match (origins.get(parts[0]), parts.len()) {
                    (Some((folder, ..)), 1) => folder.clone(),
                    (Some((folder, name, ..)), n) => {
                        let mut all: Vec<&str> = folder.split('/').filter(|p| !p.is_empty()).collect();
                        all.push(name);
                        all.extend(&parts[1..n - 1]);
                        all.join("/")
                    }
                    (None, _) => String::new(),
                }
            });
            out.push((key, rel, folder));
        }
        out
    }

    /// `text`, a note in `folder`, with every link and picture that names
    /// the file at `from` naming `to`; `None` if none does.
    fn rewrite_links(&self, folder: &str, text: &str, from: &Path, to: &Path) -> Option<String> {
        let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
        for r in link_targets(text) {
            if self.resolve(folder, &text[r.clone()]).is_some_and(|p| same_file(&p, from)) {
                edits.push((r, self.src_for(folder, to, false)));
            }
        }
        for r in wiki_targets(text) {
            if self.picture_file(folder, &text[r.clone()], true).is_some_and(|p| same_file(&p, from)) {
                edits.push((r, self.src_for(folder, to, true)));
            }
        }
        if edits.is_empty() {
            return None;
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
        Some(out)
    }

    /// A note in Deleted written anew: its history learns it, and sync
    /// sends it.
    fn record_trashed(&mut self, path: &Path, text: &str) {
        let Some(rel) = rel_under(&self.dir, path) else { return };
        let Some(key) = self.key_at(&rel) else { return };
        if let Some(r) = self.replica.as_mut() {
            let _ = r.record(key, &rel, text, Origin::Save);
        }
        if !self.changed.contains(&key) {
            self.changed.push(key);
        }
    }

    /// The vault no longer names the picture at `path` (from the notes
    /// folder): dropped, so other devices let go of their copies and the
    /// server may drop it. True if the vault changed.
    pub fn unname_picture(&mut self, path: &Path) -> bool {
        let Some(rel) = rel_under(&self.dir, path) else { return false };
        self.unname(&rel)
    }

    /// [`unname_picture`](Self::unname_picture), by its path from the
    /// notes folder as the vault has it.
    pub fn unname(&mut self, rel: &str) -> bool {
        let Some(r) = &self.replica else { return false };
        let (changed, unused) = r.vault().drop_file(rel);
        if !changed {
            return false;
        }
        let _ = r.persist_vault();
        self.vault_changed = true;
        self.forgotten.files.extend(unused);
        true
    }

    /// The files in the attachments folder, by their paths from the
    /// notes folder (as written on disk), and where they are. A few
    /// folders deep; hidden files and ones being written left out.
    pub fn attachments(&self) -> Vec<(String, PathBuf)> {
        let mut out = Vec::new();
        let mut stack = vec![(self.dir.join(ATTACHMENTS), ATTACHMENTS.to_string(), 0)];
        while let Some((dir, rel, depth)) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                // Nor one another system would read as more than a name
                // (`a:b.png`, a Mac allows it): never synced, nor swept.
                if name.starts_with('.') || name.ends_with(".tmp-carnet") || !carnet_core::name::is_plain_name(&name) {
                    continue;
                }
                match e.file_type() {
                    Ok(t) if t.is_dir() => {
                        if depth < 4 {
                            stack.push((e.path(), format!("{rel}/{name}"), depth + 1));
                        }
                    }
                    Ok(t) if t.is_file() => out.push((format!("{rel}/{name}"), e.path())),
                    _ => {}
                }
            }
        }
        out
    }

    /// The files of Carnet's `text` (a note in `folder`) shows or links to that the
    /// sweep took to the trash: put back where they were.
    pub(super) fn bring_back(&self, folder: &str, text: &str) {
        for rel in doc::file_paths(folder, text, &self.files) {
            if !is_owned(&rel) {
                continue;
            }
            let (Ok(here), Ok(swept)) = (self.inside(self.dir.join(&rel)), self.inside(self.dir.join(TRASH).join(&rel))) else { continue };
            if here.exists() || !swept.is_file() {
                continue;
            }
            if let Some(dir) = here.parent() {
                let _ = fs::create_dir_all(dir);
            }
            // A new file may have arrived since the existence check.
            if fs::hard_link(&swept, &here).is_ok() {
                let _ = fs::remove_file(&swept);
            }
        }
    }

    /// The sweep: the files in the attachments folder that nothing
    /// shows or links to (no note, its unsaved edits and the notes in Deleted
    /// included; no version of a note this device keeps; no text in the
    /// trash) and that aren't `busy` (being sent, or wanted back: paths
    /// from the notes folder), seen so for [`SWEEP_GRACE`] since first
    /// seen, go to `.trash/` under the same path, and are dropped in the
    /// vault. Returns their paths. Without a replica nothing goes: there
    /// is no history to ask.
    pub fn sweep_files(&mut self, busy: &BTreeSet<String>, now: SystemTime) -> io::Result<Vec<String>> {
        if !self.unavailable.is_empty() || !self.incomplete.is_empty() || !self.skipped.is_empty() {
            return Ok(Vec::new());
        }
        let Some(record) = self.replica_dir().map(|d| d.join(UNSHOWN)) else { return Ok(Vec::new()) };
        let seen: HashMap<String, u64> = fs::read_to_string(&record)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (p, t) = l.split_once('\t')?;
                Some((p.to_string(), t.parse().ok()?))
            })
            .collect();
        let low = |p: &str| p.to_lowercase();
        let used: HashSet<String> = self.files_in_use().iter().chain(busy).map(|p| low(p)).collect();
        let unshown: Vec<_> = self.attachments().into_iter()
            .filter(|(rel, _)| crate::files::syncs(rel) && !used.contains(&low(rel)))
            .collect();
        let now = millis(now);
        let grace = SWEEP_GRACE.as_millis() as u64;
        // Only read histories when a file could actually go today.
        let due = unshown.iter().filter(|(rel, _)| seen.get(rel).is_some_and(|t| now.saturating_sub(*t) >= grace))
            .map(|(p, _)| p.clone()).collect();
        let Some(unused) = self.unused_attachments(&due) else { return Ok(Vec::new()) };
        let mut next: Vec<(String, u64)> = Vec::new();
        let mut swept = Vec::new();
        for (rel, path) in unshown {
            let first = seen.get(&rel).copied().unwrap_or(now);
            if due.contains(&rel) && !unused.contains(&rel) { continue; }
            if unused.contains(&rel) && self.sweep_one(&rel, &path).is_ok() {
                swept.push(rel);
            } else {
                next.push((rel, first));
            }
        }
        if next.is_empty() {
            let _ = fs::remove_file(&record);
        } else {
            let text: String = next.iter().filter(|(p, _)| !p.contains(['\t', '\n'])).map(|(p, t)| format!("{p}\t{t}\n")).collect();
            let tmp = record.with_extension("tmp");
            fs::write(&tmp, text)?;
            fs::rename(&tmp, &record)?;
        }
        if !swept.is_empty() {
            self.index_files();
        }
        Ok(swept)
    }

    /// Copy into Carnet taken back: the copy it made (`copy`, in the
    /// attachments folder) goes where the sweep puts what nothing shows —
    /// `.trash/`, from where a version restored that shows it brings it
    /// back — and is dropped in the vault. Not while a note shows it (one
    /// in Deleted too): then it stays, for the sweep to judge in time. True
    /// if it went.
    pub fn take_back_copy(&mut self, copy: &Path) -> io::Result<bool> {
        let Some(rel) = rel_under(&self.dir, copy) else { return Ok(false) };
        if !is_owned(&rel) || !copy.is_file() {
            return Ok(false);
        }
        if self.files_in_use().iter().any(|p| p.eq_ignore_ascii_case(&rel)) {
            return Ok(false);
        }
        self.sweep_one(&rel, copy)?;
        self.index_files();
        Ok(true)
    }

    /// Recovery looks up the original relative path. A numbered
    /// substitute could silently restore different bytes. Leave both
    /// files in place on a collision with different contents.
    fn sweep_one(&mut self, rel: &str, path: &Path) -> io::Result<()> {
        let to = self.inside(self.dir.join(TRASH).join(rel))?;
        if let Some(dir) = to.parent() { fs::create_dir_all(dir)?; }
        if let Err(e) = fs::hard_link(path, &to)
            && (e.kind() != io::ErrorKind::AlreadyExists || !identical_attachments(path, &to)?)
        {
            return Err(e);
        }
        fs::remove_file(path)?;
        self.unname(rel);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_deleted_notes_suspend_attachment_cleanup() {
        let dir = temp_dir("unreadable-trash");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join(ATTACHMENTS)).unwrap();
        fs::create_dir_all(dir.join(TRASH)).unwrap();
        let file = dir.join("attachments/kept.pdf");
        fs::write(&file, b"attachment").unwrap();
        let now = SystemTime::now();
        let busy = BTreeSet::new();
        assert!(s.sweep_files(&busy, now).unwrap().is_empty());
        let unreadable = dir.join(".trash/Unknown.md");
        fs::write(&unreadable, [0xff, 0xfe]).unwrap();
        assert!(s.sweep_files(&busy, now + SWEEP_GRACE * 2).unwrap().is_empty());
        assert!(file.exists(), "unknown contents might reference this attachment");
        fs::remove_file(unreadable).unwrap();
        assert_eq!(s.sweep_files(&busy, now + SWEEP_GRACE * 2).unwrap(), vec!["attachments/kept.pdf"]);
        drop(s);
        let _ = fs::remove_dir_all(dir.with_extension("replica"));
        let _ = fs::remove_dir_all(dir);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("carnet-owned-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(dir.with_extension("replica"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn note(s: &mut Store, folder: &str, title: &str, body: &str) -> usize {
        fs::create_dir_all(s.folder_dir(folder)).unwrap();
        let path = s.folder_dir(folder).join(format!("{title}.md"));
        fs::write(&path, format!("# {title}\n\n{body}\n")).unwrap();
        s.rescan();
        s.notes.iter().position(|n| n.title == title).unwrap()
    }

    fn edit(s: &mut Store, i: usize, body: &str) {
        let title = s.notes[i].title.clone();
        let (_, d) = doc::from_markdown(&format!("# {title}\n\n{body}\n"));
        s.notes[i].doc = d;
        s.notes[i].touch();
        s.save(i, false).unwrap();
    }

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    #[test]
    fn attachment_recovery_never_substitutes_an_older_photo_with_the_same_name() {
        let dir = temp_dir("sweep-name-reused");
        let mut s = Store::open(dir.clone()).unwrap();
        let now = SystemTime::now();
        let idle = BTreeSet::new();
        let rel = "attachments/DSC0001.jpg";
        let photo = dir.join(rel);
        fs::create_dir_all(photo.parent().unwrap()).unwrap();
        fs::write(&photo, b"January").unwrap();
        s.sweep_files(&idle, now).unwrap();
        s.sweep_files(&idle, now + 8 * DAY).unwrap();
        assert!(!photo.exists());
        fs::write(&photo, b"JanuarY").unwrap();
        s.sweep_files(&idle, now + 9 * DAY).unwrap();
        s.sweep_files(&idle, now + 18 * DAY).unwrap();
        let i = note(&mut s, "", "Album", "Waiting");
        edit(&mut s, i, "![](attachments/DSC0001.jpg)");
        assert_eq!(fs::read(photo).unwrap(), b"JanuarY");
        assert_eq!(fs::read(dir.join(TRASH).join(rel)).unwrap(), b"January");
    }

    #[test]
    fn attachment_recovery_undo_move_keeps_a_later_notes_photo() {
        let dir = temp_dir("undo-shared");
        let mut s = Store::open(dir.clone()).unwrap();
        let original = dir.join("bird.jpg");
        fs::write(&original, b"bird").unwrap();
        note(&mut s, "", "Field", "![](bird.jpg)");
        let moved = s.move_picture(&original).unwrap();
        let album = note(&mut s, "", "Album", "![](attachments/bird.jpg)");
        s.trash(album).unwrap();
        s.unmove_picture(&moved).unwrap();
        assert_eq!(fs::read(&original).unwrap(), b"bird");
        assert_eq!(fs::read(&moved.to).unwrap(), b"bird");
    }

    #[test]
    fn attachment_recovery_preserves_escaped_names_needed_by_history() {
        let dir = temp_dir("history-encoded");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join(ATTACHMENTS)).unwrap();
        let photo = dir.join("attachments/Barred owl.jpg");
        fs::write(&photo, b"owl").unwrap();
        let md = "![](attachments/Barred%20owl.jpg)";
        let keeper = note(&mut s, "", "Keeper", md);
        let before = s.history(keeper)[0].version.clone();
        edit(&mut s, keeper, "Removed the photo");
        let other = note(&mut s, "", "Discard", md);
        s.trash(other).unwrap();
        let t = s.trashed().into_iter().find(|t| t.title == "Discard").unwrap();
        s.delete_forever(&t).unwrap();
        s.restore_version(keeper, &before).unwrap();
        assert_eq!(fs::read(photo).unwrap(), b"owl");
    }

    #[test]
    fn attachment_recovery_pauses_for_an_incomplete_folder_listing() {
        let dir = temp_dir("sweep-incomplete");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join(ATTACHMENTS)).unwrap();
        let photo = dir.join("attachments/heron.jpg");
        fs::write(&photo, b"heron").unwrap();
        let now = SystemTime::now();
        let idle = BTreeSet::new();
        s.sweep_files(&idle, now).unwrap();
        s.incomplete.push(dir.join("Albums"));
        assert!(s.sweep_files(&idle, now + 8 * DAY).unwrap().is_empty());
        assert_eq!(fs::read(photo).unwrap(), b"heron");
    }

    #[test]
    fn attachment_recovery_remembers_paths_from_before_a_folder_move() {
        let dir = temp_dir("history-moved");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join(ATTACHMENTS)).unwrap();
        let photo = dir.join("attachments/owl.jpg");
        fs::write(&photo, b"owl").unwrap();
        let i = note(&mut s, "Woods", "Birds", "![](../attachments/owl.jpg)");
        edit(&mut s, i, "Archived");
        s.move_note(i, "").unwrap();
        let now = SystemTime::now();
        let idle = BTreeSet::new();
        s.sweep_files(&idle, now).unwrap();
        assert!(s.sweep_files(&idle, now + 8 * DAY).unwrap().is_empty());
        assert_eq!(fs::read(photo).unwrap(), b"owl");
    }

    #[test]
    fn attachment_recovery_after_undo_move_can_restore_a_saved_version() {
        let dir = temp_dir("history-undo");
        let mut s = Store::open(dir.clone()).unwrap();
        let original = dir.join("bird.jpg");
        fs::write(&original, b"bird").unwrap();
        let i = note(&mut s, "", "Field", "![](bird.jpg)");
        let moved = s.move_picture(&original).unwrap();
        let version = s.history(i)[0].version.clone();
        edit(&mut s, i, "Changed separately");
        s.unmove_picture(&moved).unwrap();
        fs::write(&original, b"retouched").unwrap();
        s.restore_version(i, &version).unwrap();
        assert!(s.notes[i].markdown().contains("attachments/bird.jpg"));
        assert_eq!(fs::read(&moved.to).unwrap(), b"bird");
    }

    #[test]
    fn whose_a_picture_is() {
        assert!(is_owned("attachments/a.png") && is_owned("Attachments/2026/a.png"));
        assert!(!is_owned("attachments") && !is_owned("Home/a.png") && !is_owned("Home/attachments/a.png"));
        let dir = temp_dir("whose");
        let s = Store::open(dir.clone()).unwrap();
        assert!(s.owns(&dir.join("Home/../attachments/a.png")));
        assert!(!s.owns(&dir.join("Home/a.png")) && !s.owns(Path::new("/tmp/a.png")));
        assert_eq!(s.src_for("Home", &dir.join("attachments/a b.png"), false), "../attachments/a%20b.png");
        assert_eq!(s.src_for("Home", &dir.join("attachments/a b.png"), true), "attachments/a b.png");
    }

    /// Move into Carnet: the file into the attachments folder, every note
    /// showing it (one in Deleted too) saved showing it there; undone, all
    /// as it was, and the vault doesn't name it.
    #[test]
    fn a_picture_moved_into_carnet_takes_every_note_with_it_and_comes_back() {
        let dir = temp_dir("move");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join("Home")).unwrap();
        fs::write(dir.join("Home/hill view.jpg"), b"hill").unwrap();
        let a = note(&mut s, "Home", "Walk", "![The hill](hill%20view.jpg)");
        let b = note(&mut s, "", "Index", "Words.\n\n![](Home/hill%20view.jpg)");
        let c = note(&mut s, "Home", "Old", "![](hill%20view.jpg)");
        s.trash(c).unwrap();
        let (a_id, b_id) = (s.notes[a].id, s.notes[b].id);
        let from = dir.join("Home/hill view.jpg");
        let m = s.move_picture(&from).unwrap();
        assert_eq!(m.to, dir.join("attachments/hill-view.jpg"));
        assert!(!from.exists() && m.to.exists() && !m.left);
        let file = |s: &Store, id: u64| fs::read_to_string(s.notes.iter().find(|n| n.id == id).unwrap().path.as_ref().unwrap()).unwrap();
        assert!(file(&s, a_id).contains("![The hill](../attachments/hill-view.jpg)"), "{}", file(&s, a_id));
        assert!(file(&s, b_id).contains("![](attachments/hill-view.jpg)"));
        let trashed = fs::read_to_string(&m.trashed[0].0).unwrap();
        assert!(trashed.contains("](../attachments/hill-view.jpg)"), "{trashed}");
        assert!(s.files_in_use().contains("attachments/hill-view.jpg"));
        // Its history has it, as a save.
        let i = s.notes.iter().position(|n| n.id == a_id).unwrap();
        assert!(s.history(i).len() >= 2);

        s.unmove_picture(&m).unwrap();
        assert!(from.exists() && !m.to.exists());
        assert!(file(&s, a_id).contains("![The hill](hill%20view.jpg)"));
        assert!(file(&s, b_id).contains("![](Home/hill%20view.jpg)"));
        assert!(fs::read_to_string(&m.trashed[0].0).unwrap().contains("](hill%20view.jpg)"));
    }

    /// Delete forever takes Carnet's pictures the note showed, never the
    /// user's.
    #[test]
    fn deleting_forever_takes_only_carnets_pictures() {
        let dir = temp_dir("forever");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join(ATTACHMENTS)).unwrap();
        fs::create_dir_all(dir.join("Home")).unwrap();
        fs::write(dir.join("attachments/pasted.png"), b"p").unwrap();
        fs::write(dir.join("Home/hill.jpg"), b"h").unwrap();
        let i = note(&mut s, "Home", "Walk", "![](hill.jpg)\n\n![](../attachments/pasted.png)");
        s.trash(i).unwrap();
        let t = s.trashed().into_iter().next().unwrap();
        s.delete_forever(&t).unwrap();
        assert!(!dir.join("attachments/pasted.png").exists(), "Carnet's goes");
        assert!(dir.join("Home/hill.jpg").exists(), "the user's stays");
    }

    /// A note's picture whose path climbs out with Windows' `\` (Windows
    /// reads `attachments\..\..\x` as `x`, beside the notes folder), or
    /// names a drive or another folder outright, is never Carnet's: Delete
    /// forever leaves it, wherever it is. And no removal or rename asked
    /// for a path outside the notes folder is done.
    #[test]
    fn deleting_forever_never_reaches_outside_the_notes_folder() {
        let base = temp_dir("forever-outside");
        let dir = base.join("notes");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join(ATTACHMENTS)).unwrap();
        fs::write(base.join("secret.docx"), b"s").unwrap();
        fs::write(dir.join("attachments/pasted.png"), b"p").unwrap();
        let outside = base.join("secret.docx").to_string_lossy().replace('\\', "/");
        let body = format!(
            "![](attachments/..\\..\\secret.docx)\n\n![](attachments\\..\\..\\secret.docx)\n\n![](attachments/../../secret.docx)\n\n![]({outside})\n\n![](file://{outside})\n\n![](attachments/pasted.png)"
        );
        let i = note(&mut s, "", "Walk", &body);
        assert_eq!(doc::file_paths("", &s.notes[i].markdown(), &s.files).into_iter().collect::<Vec<_>>(), ["attachments/pasted.png"]);
        s.trash(i).unwrap();
        let t = s.trashed().into_iter().next().unwrap();
        s.delete_forever(&t).unwrap();
        assert!(base.join("secret.docx").exists(), "outside: never touched");
        assert!(!dir.join("attachments/pasted.png").exists(), "Carnet's own goes");
        // Asked outright, past every check before it: refused.
        for p in ["attachments/../../secret.docx", "../secret.docx"] {
            assert!(s.inside(dir.join(p)).is_err(), "{p}");
        }
        assert!(s.inside(base.join("secret.docx")).is_err() && s.inside(dir.join("attachments/a.png")).is_ok() && s.inside(dir.clone()).is_ok());
        s.drop_files(&["attachments/../../secret.docx".to_string()].into());
        s.bring_back("", "![](attachments/../../secret.docx)");
        assert!(base.join("secret.docx").exists());
        let _ = fs::remove_dir_all(dir.with_extension("replica"));
        let _ = fs::remove_dir_all(&base);
    }

    /// A picture taken in keeps its kind, a picture's or another that
    /// opens to be read; with none, or one that could run, it's named a
    /// picture.
    #[test]
    fn a_copy_in_is_named_as_a_picture() {
        let dir = temp_dir("copy-in-kind");
        let s = Store::open(dir.clone()).unwrap();
        // A document keeps its kind too (a page, source code, a macro's
        // sheet); a program's doesn't.
        for (name, kind) in [
            ("photo.JPG", "jpg"),
            ("id_rsa", "png"),
            ("run.command", "png"),
            ("x.webp", "webp"),
            ("Report.PDF", "pdf"),
            ("page.html", "html"),
            ("sums.xlsm", "xlsm"),
            ("main.RS", "rs"),
        ] {
            fs::write(dir.join(name), b"x").unwrap();
            let to = s.copy_in(&dir.join(name), false).unwrap();
            assert_eq!(to.extension().and_then(|e| e.to_str()), Some(kind), "{name}");
        }
        let _ = fs::remove_dir_all(dir.with_extension("replica"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A file copied in keeps its kind, whatever it is, and one with none
    /// keeps none (a `README` is no picture); a copy never runs for its
    /// mode.
    #[test]
    fn a_file_copied_in_keeps_its_kind_or_none() {
        let dir = temp_dir("copy-in-file");
        let s = Store::open(dir.clone()).unwrap();
        for (name, to) in [
            ("README", "README"),
            ("Makefile", "Makefile"),
            ("main.rs", "main.rs"),
            ("Trip plan.pdf", "Trip-plan.pdf"),
            ("README", "README-2"),
            ("Setup.EXE", "Setup.exe"),
            ("Report.lnk", "Report.lnk"),
        ] {
            fs::write(dir.join(name), b"x").unwrap();
            let got = s.copy_in_file(&dir.join(name)).unwrap();
            assert_eq!(got, dir.join(ATTACHMENTS).join(to), "{name}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tool = dir.join("tool");
            fs::write(&tool, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
            let got = s.copy_in_file(&tool).unwrap();
            assert_eq!(fs::metadata(&got).unwrap().permissions().mode() & 0o777, 0o644);
        }
        let _ = fs::remove_dir_all(dir.with_extension("replica"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A picture pasted and taken out before the note was saved: no
    /// version shows it, so it's swept once it has gone unshown for the
    /// grace period, to the trash, and a save showing it again brings it
    /// back. The user's own pictures are never looked at.
    #[test]
    fn an_unshown_picture_is_swept_after_the_grace_period_and_comes_back_when_shown() {
        let dir = temp_dir("sweep");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join(ATTACHMENTS)).unwrap();
        fs::create_dir_all(dir.join("Home")).unwrap();
        fs::write(dir.join("attachments/pasted.png"), b"p").unwrap();
        fs::write(dir.join("Home/mine.jpg"), b"m").unwrap();
        fs::write(dir.join("loose.png"), b"l").unwrap();
        let i = note(&mut s, "Home", "Walk", "Words.");
        let t0 = SystemTime::now();
        let none = BTreeSet::new();
        assert!(s.sweep_files(&none, t0).unwrap().is_empty(), "seen unshown, kept for now");
        assert!(s.sweep_files(&none, t0 + 6 * DAY).unwrap().is_empty());
        // Busy (being sent): kept, and its week starts again.
        let busy: BTreeSet<String> = ["attachments/pasted.png".to_string()].into();
        assert!(s.sweep_files(&busy, t0 + 8 * DAY).unwrap().is_empty());
        assert!(s.sweep_files(&none, t0 + 8 * DAY).unwrap().is_empty());
        assert_eq!(s.sweep_files(&none, t0 + 15 * DAY).unwrap(), vec!["attachments/pasted.png".to_string()]);
        assert!(!dir.join("attachments/pasted.png").exists());
        assert!(dir.join(".trash/attachments/pasted.png").exists(), "in the trash, to be put back by hand");
        assert!(dir.join("Home/mine.jpg").exists() && dir.join("loose.png").exists(), "the user's are never swept");
        assert!(s.trashed().is_empty(), "not listed in Deleted");
        // Shown again (a paste's undo undone, a version restored): back.
        edit(&mut s, i, "![](../attachments/pasted.png)");
        assert!(dir.join("attachments/pasted.png").exists());
    }

    /// A file in the attachments folder (one the paperclip put there, or
    /// an export gathered) a note links to is in use, as a picture it
    /// shows is, and stays; one no note links to is swept as an unshown
    /// picture is, whatever its kind: a PDF, one with none, source code,
    /// a script. (A linked one used to go to the trash a week after it
    /// came.)
    #[test]
    fn a_file_is_swept_only_when_no_note_links_to_it() {
        let dir = temp_dir("sweep-docs");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join(ATTACHMENTS)).unwrap();
        for f in ["report.pdf", "old.pdf", "pasted.png", "tool.sh", "README", "old.rs", "setup.exe"] {
            fs::write(dir.join(ATTACHMENTS).join(f), b"x").unwrap();
        }
        note(&mut s, "", "Trip", "See [report.pdf](attachments/report.pdf), [README](attachments/README) and [setup](attachments/setup.exe).");
        let t0 = SystemTime::now();
        let none = BTreeSet::new();
        assert!(s.sweep_files(&none, t0).unwrap().is_empty());
        // In the folder's order, which is the system's: sorted to compare.
        let mut swept = s.sweep_files(&none, t0 + 15 * DAY).unwrap();
        swept.sort();
        assert_eq!(swept, ["attachments/old.pdf", "attachments/old.rs", "attachments/pasted.png", "attachments/tool.sh"], "the unlinked files and the unshown picture");
        for kept in ["report.pdf", "README", "setup.exe"] {
            assert!(dir.join(ATTACHMENTS).join(kept).is_file(), "the linked {kept} stays");
        }
        let _ = fs::remove_dir_all(dir.with_extension("replica"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Pictures among a table's cells' words are pictures as any other:
    /// shown, so in use and never swept (nor dropped on another device's
    /// word); a note moved to another folder has their paths rewritten
    /// from there, and the user's own one moved into Carnet is shown from
    /// the attachments folder, and from where it was again when that is
    /// undone.
    #[test]
    fn pictures_in_a_tables_cells_are_pictures_too() {
        let dir = temp_dir("cells");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join(ATTACHMENTS)).unwrap();
        fs::create_dir_all(dir.join("Home")).unwrap();
        fs::write(dir.join("attachments/cell.png"), b"c").unwrap();
        fs::write(dir.join("Home/mine.png"), b"m").unwrap();
        let i = note(&mut s, "Home", "Walk", "| a | b |\n| --- | --- |\n| ![|left|260](../attachments/cell.png) and words | ![](mine.png) |");
        assert!(s.files_in_use().contains("attachments/cell.png"));
        let key = s.notes[i].key.unwrap();
        assert!(s.shown_by(&[key]).contains("attachments/cell.png"), "what sync asks back");
        let t0 = SystemTime::now();
        let none = BTreeSet::new();
        for d in [0, 8, 30] {
            assert!(s.sweep_files(&none, t0 + d * DAY).unwrap().is_empty(), "day {d}");
        }
        assert!(dir.join("attachments/cell.png").exists());
        // Moved to the top: each path from there.
        s.move_note(i, "").unwrap();
        let read = || fs::read_to_string(dir.join("Walk.md")).unwrap();
        assert!(read().contains("| ![|left|260](attachments/cell.png) and words | ![](Home/mine.png) |"), "{}", read());
        // The user's own, moved into Carnet: shown from there; back.
        let m = s.move_picture(&dir.join("Home/mine.png")).unwrap();
        assert!(read().contains("| ![](attachments/mine.png) |"), "{}", read());
        s.unmove_picture(&m).unwrap();
        assert!(read().contains("| ![](Home/mine.png) |"), "{}", read());
        let _ = fs::remove_dir_all(dir.with_extension("replica"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A picture taken out of its note by an edit stays while the note's
    /// history shows it, which is for as long as the note is kept; one only
    /// a note in Deleted shows stays too.
    #[test]
    fn a_picture_any_version_or_a_deleted_note_shows_is_kept() {
        let dir = temp_dir("kept");
        let mut s = Store::open(dir.clone()).unwrap();
        fs::create_dir_all(dir.join(ATTACHMENTS)).unwrap();
        fs::write(dir.join("attachments/old.png"), b"o").unwrap();
        fs::write(dir.join("attachments/binned.png"), b"b").unwrap();
        let i = note(&mut s, "", "Walk", "![](attachments/old.png)");
        edit(&mut s, i, "No picture now.");
        let j = note(&mut s, "", "Bin", "![](attachments/binned.png)");
        s.trash(j).unwrap();
        let t0 = SystemTime::now();
        let none = BTreeSet::new();
        for d in [0, 8, 30] {
            assert!(s.sweep_files(&none, t0 + d * DAY).unwrap().is_empty(), "day {d}");
        }
        assert!(dir.join("attachments/old.png").exists() && dir.join("attachments/binned.png").exists());
        // The note in Deleted, deleted forever: its picture goes with it
        // (no other note, nor version, shows it).
        let t = s.trashed().into_iter().next().unwrap();
        s.delete_forever(&t).unwrap();
        assert!(!dir.join("attachments/binned.png").exists());
        assert!(dir.join("attachments/old.png").exists(), "its note's history still shows it");
    }
}
