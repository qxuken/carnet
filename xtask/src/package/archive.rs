//! Package identical input bytes identically, regardless of the source tree's
//! location, owner, permissions, mtimes or directory traversal order.
use std::{
    fs::File,
    io::{self, Seek, Write},
    path::Path,
};

use anyhow::{Context, Result};
use flate2::{Compression, write::GzEncoder};
use tar::{Builder, EntryType, Header};
use zip::{CompressionMethod, DateTime, ZipWriter, write::SimpleFileOptions};

/// Archive path, checkout-relative source (None for the compiled app),
/// and permissions. Packaging and release verification share this list.
pub(super) const LINUX_FILES: [(&str, Option<&str>, u32); 5] = [
    ("carnet", None, 0o755),
    (
        "carnet.desktop",
        Some("packaging/linux/carnet.desktop"),
        0o644,
    ),
    ("carnet.png", Some("assets/icon/carnet-256.png"), 0o644),
    ("carnet.svg", Some("assets/icon/carnet.svg"), 0o644),
    ("install.sh", Some("packaging/linux/install.sh"), 0o755),
];

/// Write the five files in the Linux distribution under one named directory.
/// Set the installer and binary modes explicitly even on a Windows checkout.
pub fn linux(root: &Path, binary: &Path, base: &str, output: impl Write) -> Result<()> {
    let mut tar = Builder::new(GzEncoder::new(output, Compression::default()));
    let mut dir = header(0o755, 0);
    dir.set_entry_type(EntryType::Directory);
    tar.append_data(&mut dir, format!("{base}/"), io::empty())?;
    for (name, source, mode) in LINUX_FILES {
        let source = source.map_or_else(|| binary.to_owned(), |path| root.join(path));
        let path = format!("{base}/{name}");
        // Pulling .gitattributes doesn't refresh unchanged files in an
        // existing Windows checkout. A CR in the shebang breaks exec.
        if matches!(name, "install.sh" | "carnet.desktop" | "carnet.svg") {
            let text = std::fs::read_to_string(&source)
                .with_context(|| format!("reading {}", source.display()))?
                .replace("\r\n", "\n");
            tar.append_data(&mut header(mode, text.len() as u64), path, text.as_bytes())?;
        } else {
            let file =
                File::open(&source).with_context(|| format!("opening {}", source.display()))?;
            tar.append_data(&mut header(mode, file.metadata()?.len()), path, file)?;
        }
    }
    tar.into_inner()?.finish()?;
    Ok(())
}

fn header(mode: u32, size: u64) -> Header {
    let mut header = Header::new_ustar();
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(size);
    header
}

/// A portable ZIP always has a single entry, even after an interrupted run.
pub fn windows(exe: &Path, output: impl Write + Seek) -> Result<()> {
    let mut source = File::open(exe).with_context(|| format!("opening {}", exe.display()))?;
    let mut zip = ZipWriter::new(output);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .system(zip::System::Unix)
        .unix_permissions(0o755)
        .last_modified_time(DateTime::default()); // January 1st, 1980, ZIP's epoch
    zip.start_file("carnet.exe", options)?;
    io::copy(&mut source, &mut zip)?;
    zip.finish()?;
    Ok(())
}
