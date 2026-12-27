//! Extract the target window's work, compositor commands and display events
//! from a pair of xctrace exports. A cell can refer to a node in another table.
use super::cadence::{self, CommandBuffer, Presentation, Pulses, Write};
use anyhow::{Context, Result, ensure};
use flate2::read::MultiGzDecoder;
use regex::Regex;
use roxmltree::{Document, Node};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::Read,
    path::Path,
};

pub(super) type Gpu = BTreeMap<u64, Vec<(i64, i64)>>;

pub(super) struct Trace {
    pub pid: u64,
    pub start: f64,
    pub vsync: Pulses,
    pub gpu: Gpu,
    pub direct: Vec<Presentation>,
    pub resolved: Vec<Presentation>,
    pub ambiguous: usize,
}

type Cell<'a> = Node<'a, 'a>;
fn child<'a>(node: Cell<'a>, tag: &str) -> Result<Cell<'a>> {
    node.children()
        .find(|n| n.has_tag_name(tag))
        .with_context(|| format!("missing <{tag}> in Metal export"))
}

struct Cells<'a>(HashMap<&'a str, Cell<'a>>);
impl<'a> Cells<'a> {
    fn resolve(&self, node: Cell<'a>) -> Result<Cell<'a>> {
        match node.attribute("ref") {
            Some(id) => self
                .0
                .get(id)
                .copied()
                .with_context(|| format!("missing Metal XML cell id={id}")),
            None => Ok(node),
        }
    }
    fn row(&self, row: Cell<'a>, required: usize) -> Result<Vec<Cell<'a>>> {
        let cells = row
            .children()
            .filter(Node::is_element)
            .map(|n| self.resolve(n))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            cells.len() >= required,
            "short Metal table row ({} cells, expected at least {required})",
            cells.len()
        );
        Ok(cells)
    }
    fn pid(&self, process: Cell<'a>) -> Result<Option<&'a str>> {
        let Some(pid) = process.children().find(|n| n.has_tag_name("pid")) else {
            return Ok(None);
        };
        Ok(self.resolve(pid)?.text())
    }
}

fn label(cell: Cell<'_>) -> &str {
    cell.attribute("fmt").unwrap_or_default()
}
fn nanos(cell: Cell<'_>) -> Result<i64> {
    Ok(cell
        .text()
        .context("missing Metal interval time")?
        .parse()?)
}

fn xml(folder: &Path) -> Result<String> {
    let path = folder.join("metal-data.xml");
    if path.try_exists()? {
        return Ok(fs::read_to_string(path)?);
    }
    let mut text = String::new();
    MultiGzDecoder::new(File::open(folder.join("metal-data.xml.gz"))?).read_to_string(&mut text)?;
    Ok(text)
}

fn start_seconds(date: &str) -> Result<f64> {
    // Older captures can omit the offset. The previous analyzer interpreted
    // such dates in the local timezone. Explicit offsets always take priority.
    let timestamp = match date.trim().parse::<jiff::Timestamp>() {
        Ok(timestamp) => timestamp,
        Err(_) => date
            .trim()
            .parse::<jiff::civil::DateTime>()?
            .to_zoned(jiff::tz::TimeZone::system())?
            .timestamp(),
    };
    // Keep the fractional component separate until the last addition. A
    // nanosecond timestamp for modern captures exceeds f64 integer precision.
    Ok(timestamp.as_second() as f64 + f64::from(timestamp.subsec_nanosecond()) / 1e9)
}

pub(super) fn read(folder: &Path, window: u64) -> Result<Trace> {
    let toc = fs::read_to_string(folder.join("metal-toc.xml"))?;
    let toc = Document::parse(&toc)?;
    let run = child(toc.root_element(), "run")?;
    let info = child(run, "info")?;
    let pid = child(child(info, "target")?, "process")?
        .attribute("pid")
        .context("missing Metal target pid")?;
    let target_pid = pid.parse()?;
    let date = child(child(info, "summary")?, "start-date")?
        .text()
        .context("missing Metal start-date")?;
    let start = start_seconds(date).context("invalid Metal start-date")?;
    let schemas = child(run, "data")?
        .children()
        .filter(|n| n.has_tag_name("table"))
        .map(|n| n.attribute("schema").unwrap_or_default())
        .collect::<Vec<_>>();
    let text = xml(folder)?;
    let doc = Document::parse(&text)?;
    let ids = Cells(
        doc.descendants()
            .filter_map(|n| Some((n.attribute("id")?, n)))
            .collect(),
    );
    let mut tables = HashMap::new();
    let number = Regex::new(r"table\[(\d+)\]")?;
    for node in doc
        .root_element()
        .children()
        .filter(|n| n.has_tag_name("node"))
    {
        let path = node
            .attribute("xpath")
            .context("missing Metal table path")?;
        let index: usize = number
            .captures(path)
            .context("missing Metal table number")?[1]
            .parse()?;
        let schema = schemas
            .get(index.checked_sub(1).context("invalid table number")?)
            .context("unknown Metal table number")?;
        tables.insert(*schema, node);
    }
    let rows = |schema: &str| {
        tables
            .get(schema)
            .into_iter()
            .flat_map(|n| n.children().filter(|c| c.has_tag_name("row")))
    };
    let mut vsync = Pulses::new();
    for row in rows("display-vsyncs-interval") {
        let c = ids.row(row, 6)?;
        if c[5].text() == Some("VSYNC") {
            vsync
                .entry(label(c[2]).to_owned())
                .or_default()
                .push(nanos(c[0])? as f64 / 1e9);
        }
    }
    for times in vsync.values_mut() {
        times.sort_by(f64::total_cmp);
    }

    let mut gpu = Gpu::new();
    let mut writes = Vec::<Write>::new();
    let mut commands = Vec::<CommandBuffer>::new();
    let mut by_id = HashMap::new();
    let resource = Regex::new(r"(Read|Write) Surface: (\d+)\(")?;
    let tagged = Regex::new(r"kui\.window\.(\d+)\.frame\.(\d+)")?;
    for row in rows("metal-gpu-intervals") {
        let c = ids.row(row, 11)?;
        let at = nanos(c[0])?;
        let end = at
            .checked_add(nanos(c[1])?)
            .context("invalid Metal interval")?;
        let start_s = at as f64 / 1e9;
        let end_s = end as f64 / 1e9;
        let resources = c.get(13).copied().map(label).unwrap_or_default();
        if label(c[10]).contains("WindowServer") {
            // Distinct command buffers in a single GPU frame may sample
            // different versions. Preserve insertion order for equal ends.
            let Some(id) = c.get(15).and_then(Node::text).filter(|s| !s.is_empty()) else {
                continue;
            };
            let index = *by_id.entry(id).or_insert_with(|| {
                commands.push(CommandBuffer::default());
                commands.len() - 1
            });
            let command = &mut commands[index];
            for op in resource.captures_iter(resources) {
                let key = op[2].parse()?;
                if &op[1] == "Read" {
                    command
                        .reads
                        .entry(key)
                        .and_modify(|t| *t = t.min(start_s))
                        .or_insert(start_s);
                } else {
                    command
                        .writes
                        .entry(key)
                        .and_modify(|t| *t = t.max(end_s))
                        .or_insert(end_s);
                }
            }
        }
        if ids.pid(c[10])? != Some(pid) {
            continue;
        }
        // Immediate mode may leave the GPU counter blank. Window labels
        // still identify all native passes, including blur.
        let Some(tag) = tagged.captures(label(c[6])) else {
            continue;
        };
        if tag[1].parse::<u64>()? != window {
            continue;
        }
        let frame = tag[2].parse()?;
        gpu.entry(frame).or_default().push((at, end));
        for op in resource.captures_iter(resources) {
            if &op[1] == "Write" {
                writes.push((op[2].parse()?, end_s, frame));
            }
        }
    }

    let mut direct = Vec::new();
    let mut scanouts = Vec::new();
    let surface = Regex::new(r"^Surface (\d+)")?;
    let owner = Regex::new(&format!(r"\({pid}\):Frame ([\d,]+):Surface"))?;
    ensure!(
        tables.contains_key("displayed-surfaces-interval"),
        "missing displayed-surfaces-interval table"
    );
    for row in rows("displayed-surfaces-interval") {
        let c = ids.row(row, 10)?;
        let shown = |frame| -> Result<Presentation> {
            Ok(Presentation {
                at: nanos(c[0])? as f64 / 1e9,
                duration_ms: nanos(c[1])? as f64 / 1e6,
                latency_ms: c[2]
                    .text()
                    .map(|s| s.parse::<i64>())
                    .transpose()?
                    .map(|n| n as f64 / 1e6),
                display: label(c[3]).to_owned(),
                frame,
            })
        };
        if let Some(id) = surface.captures(label(c[9])) {
            scanouts.push(shown(id[1].parse()?)?);
        }
        if let Some(id) = owner.captures(label(c[9])) {
            direct.push(shown(id[1].replace(',', "").parse()?)?);
        }
    }
    direct.sort_by(|a, b| a.at.total_cmp(&b.at));
    let samples = cadence::sample(&scanouts, &vsync);
    let (resolved, ambiguous) = cadence::resolve(&samples, &writes, &mut commands);
    Ok(Trace {
        pid: target_pid,
        start,
        vsync,
        gpu,
        direct,
        resolved,
        ambiguous,
    })
}

#[test]
fn captures_accept_local_times_and_respect_explicit_offsets() -> Result<()> {
    let date = "2026-11-06T12:34:56.123456";
    let absolute = start_seconds("2026-11-06T12:34:56.123456+0300")?;
    assert_eq!(absolute, start_seconds("2026-11-06T09:34:56.123456Z")?);
    let local = date
        .parse::<jiff::civil::DateTime>()?
        .to_zoned(jiff::tz::TimeZone::system())?;
    assert_eq!(
        start_seconds(date)?,
        start_seconds(&local.timestamp().to_string())?
    );
    assert!(start_seconds("unknown").is_err());
    Ok(())
}
