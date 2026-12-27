//! A checksum inventory for a SQLite backup. File contents are streamed.
//! Never open paths supplied by the manifest. Walk the actual backup
//! instead, comparing every entry, including marks and the catalog.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::blobs::sync_dir;
use crate::storage::Failed;

const CHECKS: &str = "backup-checks";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Inventory {
    format: u8,
    bucket: bool,
    files: BTreeMap<String, String>,
}

pub struct Verified {
    pub files: usize,
    pub bucket: bool,
}

fn failed(e: impl std::fmt::Display) -> Failed {
    Failed(format!("backup verification failed: {e}"))
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    crate::blobs::hex(&Sha256::digest(bytes))
}

/// Observe the source while writing, then independently read the result.
pub(crate) fn stream(path: &Path, mut out: impl Write) -> io::Result<String> {
    let mut file = File::open(path)?;
    let expected = file.metadata()?.len();
    let mut hash = Sha256::new();
    let mut buf = [0; 64 * 1024];
    let mut size = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 { break; }
        hash.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        size += n as u64;
    }
    if size != expected {
        return Err(io::Error::other(format!("{} changed while reading", path.display())));
    }
    Ok(crate::blobs::hex(&hash.finalize()))
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = crate::private::create().create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

impl Inventory {
    pub(crate) fn new(bucket: bool) -> Self {
        Self { format: 1, bucket, files: BTreeMap::new() }
    }

    pub(crate) fn database(&mut self, root: &Path, name: String) -> Result<(), Failed> {
        let sum = stream(&root.join(&name), io::sink()).map_err(failed)?;
        self.files.insert(name, sum);
        Ok(())
    }

    pub(crate) fn copy_tree(&mut self, from: &Path, root: &Path, rel: &str) -> io::Result<()> {
        let to = root.join(rel);
        crate::private::dir(&to)?;
        for e in fs::read_dir(from)? {
            let entry = e?;
            let name = entry.file_name().into_string().map_err(|_| io::Error::other("non-UTF-8 backup name"))?;
            let name = format!("{rel}/{name}");
            let kind = entry.file_type()?;
            if kind.is_dir() {
                self.copy_tree(&entry.path(), root, &name)?;
            } else if kind.is_file() {
                let mut out = crate::private::create().create_new(true).open(root.join(&name))?;
                let sum = stream(&entry.path(), &mut out)?;
                out.sync_all()?;
                self.files.insert(name, sum);
            } else {
                return Err(io::Error::other(format!("{} is not a regular file or folder", entry.path().display())));
            }
        }
        sync_dir(&to)
    }

    pub(crate) fn finish(self, root: &Path) -> Result<(), Failed> {
        let checks = root.join(CHECKS);
        crate::private::dir(&checks).map_err(failed)?;
        let json = serde_json::to_vec(&self).map_err(failed)?;
        write_new(&checks.join("manifest.json"), &json).map_err(failed)?;
        write_new(&checks.join("manifest.sha256"), digest(&json).as_bytes()).map_err(failed)?;
        sync_dir(&checks).map_err(failed)?;
        drop(self);
        drop(json);
        verify_files(root).map(|_| ())
    }

    fn check(&mut self, root: &Path, name: &str) -> Result<(), Failed> {
        let path = root.join(name);
        let kind = fs::symlink_metadata(&path).map_err(|e| failed(format!("{name}: {e}")))?.file_type();
        if kind.is_dir() && name != "carnet.db" {
            if self.files.contains_key(name) { return Err(failed(format!("{name} became a directory"))); }
            for entry in fs::read_dir(path).map_err(failed)? {
                let entry = entry.map_err(failed)?;
                let leaf = entry.file_name().into_string().map_err(|_| failed("non-UTF-8 backup name"))?;
                self.check(root, &format!("{name}/{leaf}"))?;
            }
            return Ok(());
        }
        if !kind.is_file() { return Err(failed(format!("{name} is not a regular file"))); }
        let expected = self.files.remove(name).ok_or_else(|| failed(format!("unexpected file {name}")))?;
        let actual = stream(&path, io::sink()).map_err(|e| failed(format!("{name}: {e}")))?;
        if expected != actual { return Err(failed(format!("checksum mismatch for {name}"))); }
        if name.starts_with("blobs/") {
            crate::blobs::check_digest(&path, &actual).map_err(failed)?;
        }
        Ok(())
    }
}

fn verify_files(root: &Path) -> Result<Verified, Failed> {
    let dir = root.join(CHECKS);
    let json = fs::read(dir.join("manifest.json")).map_err(|e| failed(format!("cannot read {}: {e}", dir.display())))?;
    if fs::read(dir.join("manifest.sha256")).map_err(failed)? != digest(&json).as_bytes() {
        return Err(failed("damaged backup manifest"));
    }
    let mut manifest: Inventory = serde_json::from_slice(&json).map_err(failed)?;
    if manifest.format != 1 { return Err(failed("unknown backup format")); }
    let report = Verified { files: manifest.files.len(), bucket: manifest.bucket };
    for ext in ["wal", "shm", "journal"] {
        if root.join(format!("carnet.db-{ext}")).try_exists().map_err(failed)? {
            return Err(failed(format!("unexpected carnet.db-{ext}")));
        }
    }
    manifest.check(root, "carnet.db")?;
    manifest.check(root, "accounts")?;
    if root.join("blobs").try_exists().map_err(failed)? {
        manifest.check(root, "blobs")?;
    }
    if let Some((name, _)) = manifest.files.first_key_value() {
        return Err(failed(format!("missing {name}")));
    }
    crate::sqlite::check_archive(root)?;
    Ok(report)
}

/// Explicit verification never writes to the archive, including SQLite side files.
pub fn verify(root: &Path) -> Result<Verified, Failed> {
    crate::sqlite::check_complete(root)?;
    verify_files(root)
}

pub(crate) fn check_source(root: &Path) -> Result<Option<Verified>, Failed> {
    crate::sqlite::check_complete(root)?;
    match fs::symlink_metadata(root.join(CHECKS)) {
        Ok(m) if m.is_dir() => verify_files(root).map(Some),
        Ok(_) => Err(failed("backup-checks must be a directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(e)),
    }
}

/// Once opened for writing this is a live data folder. Retain the
/// original inventory for diagnosis without applying it to later edits.
pub(crate) fn activate(root: &Path, bucket: Option<bool>) -> Result<(), Failed> {
    if let Some(scope) = check_source(root)? {
        if bucket.is_some_and(|b| b != scope.bucket) {
            return Err(failed(if scope.bucket {
                "records-only backup. Configure the restored bucket with --s3"
            } else {
                "backup contains local files. Restore them before migrating to a bucket"
            }));
        }
        fs::rename(root.join(CHECKS), root.join("restored-checks")).map_err(failed)?;
        sync_dir(root).map_err(failed)?;
    }
    Ok(())
}
