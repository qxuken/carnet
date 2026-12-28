//! Note links: choosing a destination and keeping ordinary Markdown
//! paths pointing at that destination when its stable identity moves.

use std::collections::{BTreeMap, HashMap, HashSet};
use crate::{doc::{self, Doc, Kind}, inline};

pub type Paths = BTreeMap<String, String>;

/// The desktop's deterministic collision suffixes, also used in the web
/// picker. A note with the title "Plan" may really be "Plan 2.md".
pub fn file_paths(notes: Vec<(String, String, String)>) -> Paths {
    type Placement = (String, String, String);
    let mut groups: BTreeMap<(String, String), Vec<Placement>> = BTreeMap::new();
    for (id, folder, name) in notes { groups.entry((folder.to_lowercase(), name.to_lowercase())).or_default().push((id, folder, name)); }
    let plain: HashSet<_> = groups.keys().cloned().collect();
    let mut paths = Paths::new();
    for ((folder_key, name_key), mut notes) in groups {
        notes.sort_by(|a, b| a.0.cmp(&b.0));
        let mut suffixes = (2..).filter(|n| !plain.contains(&(folder_key.clone(), format!("{name_key} {n}"))));
        for (i, (id, folder, name)) in notes.into_iter().enumerate() {
            let stem = if i == 0 { name } else { format!("{name} {}", suffixes.next().unwrap()) };
            paths.insert(id, if folder.is_empty() { format!("{stem}.md") } else { format!("{folder}/{stem}.md") });
        }
    }
    paths
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub id: String,
    pub title: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub fragment: String,
}

pub fn sections(doc: &Doc) -> Vec<Section> {
    let mut used: HashSet<String> = doc.blocks().iter().filter_map(|b| match &b.kind { Kind::Text(t) => doc::anchor_id(t), _ => None }).collect();
    doc.blocks().iter().filter_map(|b| match &b.kind {
        Kind::Text(t) => doc::anchor_id(t).map(|id| Section { name: format!("#{id}"), fragment: format!("#{}", encode(&id)) }),
        Kind::Heading { text, .. } => Some(Section { name: inline::plain(text), fragment: format!("#{}", encode(&doc::heading_id(text, &mut used))) }),
        _ => None,
    }).collect()
}

/// Titles first; the path is searchable too and disambiguates names.
pub fn search(notes: &[Note], query: &str) -> Vec<Note> {
    let query = query.trim().to_lowercase();
    let words: Vec<_> = query.split_whitespace().collect();
    let mut found: Vec<_> = notes.iter().filter(|n| words.iter().all(|w| format!("{} {}", n.title, n.path).to_lowercase().contains(w))).cloned().collect();
    found.sort_by_key(|n| (!n.title.to_lowercase().starts_with(&query), n.title.to_lowercase(), n.path.to_lowercase()));
    found
}

pub fn folder(path: &str) -> &str { path.rsplit_once('/').map_or("", |(f, _)| f) }

/// Pasting an address into the note search can use the address tab.
pub fn typed_address(text: &str) -> bool {
    let text = text.trim();
    if text.contains("://") || text.contains('@') || doc::is_note_link(text) || doc::is_attachment_path(&doc::percent_decoded(text)) { return true; }
    if text.starts_with("mailto:") || text.starts_with('#') && text.len() > 1 { return true; }
    if text.chars().any(char::is_whitespace) { return false; }
    let host = text.split(['/', '?', '#']).next().unwrap_or("");
    let host = match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => {
            if name.eq_ignore_ascii_case("localhost") || name.parse::<std::net::Ipv4Addr>().is_ok() { return true; }
            name
        }
        _ => host,
    };
    host.rsplit_once('.').is_some_and(|(name, suffix)| !name.is_empty() && !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_alphabetic()))
}

/// A destination relative to its source, encoded for a Markdown URL.
pub fn href(source: &str, target: &str, fragment: Option<&str>) -> String {
    if source == target && let Some(fragment) = fragment { return fragment.to_string(); }
    href_from_folder(folder(source), target, fragment)
}

/// A link to another note, when the picker already knows the two notes differ.
pub fn href_from_folder(source_folder: &str, target: &str, fragment: Option<&str>) -> String {
    let from: Vec<_> = source_folder.split('/').filter(|p| !p.is_empty()).collect();
    let to: Vec<_> = target.split('/').collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let path = std::iter::repeat_n("..", from.len() - common).chain(to[common..].iter().copied()).collect::<Vec<_>>().join("/");
    format!("{}{}", encode(&path), fragment.unwrap_or(""))
}

pub fn encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) { out.push(b as char); }
        else { out.push_str(&format!("%{b:02X}")); }
    }
    out
}

/// Only destinations whose stable identity changed path. No scan of
/// document contents is needed when nothing was renamed or moved.
pub fn moves(before: &Paths, after: &Paths) -> HashMap<String, String> {
    before.iter().filter_map(|(id, old)| after.get(id).filter(|new| *new != old).map(|new| (old.clone(), new.clone()))).collect()
}

/// Lines that can contain links, with their original byte offsets. Both
/// note moves and attachment imports leave front matter and fences alone.
fn prose_lines(md: &str) -> impl Iterator<Item = (usize, &str)> {
    let body = md.strip_prefix('\u{feff}').unwrap_or(md);
    let mut offset = md.len() - body.len();
    let mut fence: Option<(u8, usize)> = None;
    let mut front = false;
    let has_front = body.lines().next().is_some_and(|l| l.trim() == "---") && body.lines().skip(1).any(|l| matches!(l.trim(), "---" | "..."));
    body.split_inclusive('\n').enumerate().filter_map(move |(line_no, line)| {
        let at = offset;
        offset += line.len();
        let trimmed = line.trim();
        if line_no == 0 && has_front { front = true; return None; }
        if front {
            if matches!(trimmed, "---" | "...") { front = false; }
            return None;
        }
        let bytes = trimmed.as_bytes();
        let run = bytes.first().filter(|c| matches!(c, b'`' | b'~')).map(|ch| (*ch, bytes.iter().take_while(|b| *b == ch).count()));
        if let Some((ch, n)) = run.filter(|(_, n)| *n >= 3) {
            match fence {
                None => fence = Some((ch, n)),
                Some((open, len)) if ch == open && n >= len && bytes[n..].iter().all(u8::is_ascii_whitespace) => fence = None,
                _ => {}
            }
            return None;
        }
        fence.is_none().then_some((at, line))
    })
}

/// A code span may cross a line break. Blank lines and fences leave
/// gaps in the offsets, so backticks on either side can't pair up.
fn prose_blocks(md: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut lines = prose_lines(md).filter(|(_, line)| !line.trim().is_empty()).peekable();
    std::iter::from_fn(move || {
        let (offset, first) = lines.next()?;
        let mut end = offset + first.len();
        while let Some((_, next)) = lines.next_if(|(at, _)| *at == end) {
            end += next.len();
        }
        Some((offset, &md[offset..end]))
    })
}

/// Visit the parts of the note outside code and front matter, with
/// their byte offsets, so file links in examples stay as written.
pub fn visit_link_text(md: &str, mut visit: impl FnMut(usize, &str)) {
    for (offset, block) in prose_blocks(md) {
        let mut start = 0;
        if block.contains('`') {
            let mut code = inline::pairs(block);
            code.retain(|p| p.kind == inline::Kind::Code);
            code.sort_unstable_by_key(|p| p.open.0);
            for p in code {
                visit(offset + start, &block[start..p.open.0]);
                start = p.close.1;
            }
        }
        visit(offset + start, &block[start..]);
    }
}

/// Only files kept in the library's top-level attachments folder stay
/// put on every move. A nested folder can travel with the note.
fn destination(source: &str, url: &str) -> Option<(String, Option<String>)> {
    let dir = folder(source);
    if let Some(note) = doc::note_link(dir, url) { return Some(note); }
    let path = doc::percent_decoded(url);
    if !doc::is_attachment_path(&path) { return None; }
    let target = doc::join_path(dir, &path)?;
    let (root, _) = target.split_once('/')?;
    root.eq_ignore_ascii_case("attachments").then_some((target, None))
}

/// Changes URL bytes alone, preserving labels, titles, fragments, line
/// endings and examples in code. The paths are from the notes root.
pub fn rewrite(md: &str, source_before: &str, source_after: &str, moved: &HashMap<String, String>) -> Option<String> {
    let mut edits = Vec::new();
    for (offset, line) in prose_blocks(md) {
        for p in inline::pairs(line).into_iter().filter(|p| p.kind == inline::Kind::Link && line.get(p.close.0..p.close.0 + 2) == Some("](")) {
            let range = inline::destination_range(line, &p);
            let url = &line[range.clone()];
            // Embedded pictures have their own move handling.
            if line[..p.open.0].ends_with('!') && doc::is_picture_name(&doc::percent_decoded(url)) { continue; }
            let Some((target, fragment)) = destination(source_before, url) else { continue };
            let target = moved.get(&target).unwrap_or(&target);
            let new = href(source_after, target, fragment.as_deref());
            // Preserve the original spelling if the relative destination
            // did not change, including ./ and existing URL escapes.
            if destination(source_after, url).as_ref().map(|(p, _)| p) != Some(target) {
                edits.push((offset + range.start..offset + range.end, new));
            }
        }
    }
    if edits.is_empty() { return None; }
    let mut out = md.to_string();
    edits.sort_by_key(|(r, _)| r.start);
    for (range, new) in edits.into_iter().rev() { out.replace_range(range, &new); }
    Some(out)
}

/// The same repair in an editor's block model: block and cell identities
/// stay in place, so a link change does not replace the whole document.
pub fn rewrite_doc(doc: &mut Doc, before: &str, after: &str, moved: &HashMap<String, String>) -> bool {
    let mut changed = false;
    for i in 0..doc.len() {
        match &mut doc.block_mut(i).kind {
            Kind::Raw(_) => {}
            Kind::Table(t) => for cell in t.rows.iter_mut().flat_map(|r| &mut r.cells) {
                if let Some(new) = rewrite(cell, before, after, moved) { *cell = new; changed = true; }
            },
            _ => if let Some(text) = doc.block_mut(i).text_mut() && let Some(new) = rewrite(text, before, after, moved) { *text = new; changed = true; },
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_to_attachment_images_keep_their_files_and_follow_moves() {
        let md = r#"[Photo](attachments/Photo%201.png) and [Plan]( <attachments/My plan.pdf> 'v2') and [Other](attachments/other.pdf (Summary))"#;
        let files = doc::file_paths("", md, &doc::Files::default());
        assert_eq!(files.into_iter().collect::<Vec<_>>(), ["attachments/My plan.pdf", "attachments/Photo 1.png", "attachments/other.pdf"]);
        let moved = rewrite(md, "A.md", "Work/A.md", &HashMap::new()).unwrap();
        assert_eq!(moved, md.replace("attachments/", "../attachments/").replace("My plan", "My%20plan"));
        assert_eq!(rewrite("![Photo](attachments/photo.png)", "A.md", "Work/A.md", &HashMap::new()), None);
    }

    #[test]
    fn moves_leave_multiline_code_examples_alone() {
        let moved = HashMap::from([("A.md".into(), "B.md".into())]);
        let example = "Try `this\r\n[x](A.md)\r\nhere`";
        let md = format!("{example} and [`real`](A.md)");
        assert_eq!(rewrite(&md, "Index.md", "Index.md", &moved), Some(format!("{example} and [`real`](B.md)")));
    }

    #[test]
    fn a_moved_note_keeps_its_file_tiles_and_inline_attachments() {
        let md = "[Report](attachments/Annual%20report.pdf) [data](attachments/data.csv)\n\nSee [copy](<attachments/report.pdf> \"title\") and [web](https://example.com/report.pdf)";
        let moved = HashMap::new();
        let expected = md.replace("attachments/", "../../attachments/");
        assert_eq!(rewrite(md, "A.md", "B/C/A.md", &moved).as_deref(), Some(expected.as_str()));
        assert_eq!(rewrite(&expected, "B/C/A.md", "A.md", &moved).as_deref(), Some(md));
    }

    #[test]
    fn a_bom_does_not_hide_a_fence_or_shift_links_after_it() {
        for raw in ["---\nexample: '[x](A.md)'\n...", "```md\n[x](A.md)\n```"] {
            let md = format!("\u{feff}{raw}\n[open](A.md)");
            let mut parts = Vec::new();
            visit_link_text(&md, |at, part| parts.push(&md[at..at + part.len()]));
            assert_eq!(parts, ["[open](A.md)"]);
            let moved = HashMap::from([("A.md".into(), "B.md".into())]);
            assert_eq!(rewrite(&md, "Index.md", "Index.md", &moved), Some(format!("\u{feff}{raw}\n[open](B.md)")));
        }
    }

    #[test]
    fn attachment_examples_can_span_lines_but_not_paragraphs_or_fences() {
        for break_between in ["\r\n \r\n", "\r\n~~~\r\nexample\r\n~~~\r\n"] {
            let md = format!("Try `abc\r\n![x](sample.pdf)\r\nxyz` then `{break_between}[open](real.pdf) `");
            let mut parts = String::new();
            visit_link_text(&md, |at, part| {
                assert_eq!(part, &md[at..at + part.len()]);
                parts.push_str(part);
            });
            assert!(!parts.contains("sample.pdf"), "{parts}");
            assert!(parts.contains("[open](real.pdf)"), "{parts}");
        }
    }

    #[test]
    fn links_follow_both_ends_without_rewriting_examples_or_labels() {
        let moved = HashMap::from([("docs/Old name.md".into(), "Archive/New name.md".into())]);
        let md = "[**Label**](<docs/Old%20name.md#decision> \"keep title\")\r\n`[example](docs/Old%20name.md)`\r\n```md\r\n[example](docs/Old%20name.md)\r\n```\r\n[web](https://x/Old.md)\r\n";
        let out = rewrite(md, "Index.md", "Work/Index.md", &moved).unwrap();
        assert!(out.starts_with("[**Label**](<../Archive/New%20name.md#decision> \"keep title\")\r\n"), "{out}");
        assert!(out.contains("`[example](docs/Old%20name.md)`"));
        assert!(out.contains("```md\r\n[example](docs/Old%20name.md)\r\n```"));
        assert!(out.contains("https://x/Old.md"));
        assert_eq!(rewrite(&out, "Work/Index.md", "Work/Index.md", &moved), None);
        assert_eq!(href("docs/Index.md", "docs/A # plan.md", Some("#decision")), "A%20%23%20plan.md#decision");
        assert!(rewrite("---\n\n[link](docs/Old%20name.md)\n", "Index.md", "Index.md", &moved).unwrap().contains("Archive/New%20name.md"));
    }

    #[test]
    fn sections_and_search_are_shared_by_both_pickers() {
        let (_, doc) = doc::from_markdown("## Decision\n\n## Decision\n\n<a id=\"explicit\"></a>");
        assert_eq!(sections(&doc).iter().map(|s| s.fragment.as_str()).collect::<Vec<_>>(), ["#decision", "#decision-1", "#explicit"]);
        let notes = vec![Note { id: "1".into(), title: "Plan".into(), path: "Work/Plan.md".into() }, Note { id: "2".into(), title: "Plan".into(), path: "Home/Plan.md".into() }];
        assert_eq!(search(&notes, "plan work").iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["1"]);
        let paths = file_paths(vec![("b".into(), "Work".into(), "Plan".into()), ("a".into(), "Work".into(), "Plan".into()), ("c".into(), "Work".into(), "Plan 2".into())]);
        assert_eq!(paths["a"], "Work/Plan.md");
        assert_eq!(paths["b"], "Work/Plan 3.md");
        assert_eq!(paths["c"], "Work/Plan 2.md");
    }


}
