//! Stream session state & cumulative cost derivation from `<base>.events.jsonl`.
//!
//! Mirrors `ts/stream/state.ts` and `ts/stream/cost.ts` so Rust `ay ls`,
//! `ay status`, and `ayrs serve` report identical stream state, pending
//! permission/question prompts, and cumulative session cost.

use super::types::{AyEvent, PendingRequest};
use crate::pid_store::PidRecord;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const DEFAULT_TAIL_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamSnapshot {
    /// "active" | "idle" | "needs_input" | "stuck"
    pub state: String,
    pub question: Option<String>,
    pub cost_usd: Option<f64>,
    pub model: Option<String>,
    pub session_id: Option<String>,
    pub pending_req: Option<PendingRequest>,
}

/// Resolve the `.events.jsonl` path corresponding to a `PidRecord`.
pub fn event_file_for(log_file: Option<&str>, cwd: &str, pid: u32) -> PathBuf {
    if let Some(lf) = log_file {
        if let Some(base) = lf
            .strip_suffix(".raw.log")
            .or_else(|| lf.strip_suffix(".log"))
        {
            return PathBuf::from(format!("{base}.events.jsonl"));
        }
    }
    Path::new(cwd)
        .join(".agent-yes")
        .join(format!("{pid}.events.jsonl"))
}

/// Resolve the `.native.jsonl` path corresponding to a `PidRecord`.
pub fn native_file_for(log_file: Option<&str>, cwd: &str, pid: u32) -> PathBuf {
    if let Some(lf) = log_file {
        if let Some(base) = lf
            .strip_suffix(".raw.log")
            .or_else(|| lf.strip_suffix(".log"))
        {
            return PathBuf::from(format!("{base}.native.jsonl"));
        }
    }
    Path::new(cwd)
        .join(".agent-yes")
        .join(format!("{pid}.native.jsonl"))
}

/// Read recent committed `AyEvent`s from the tail of `.events.jsonl`.
/// Drops any incomplete trailing line without `\n`.
pub fn read_events(path: &Path, max_bytes: u64) -> Vec<AyEvent> {
    read_events_with_end(path, max_bytes).0
}

/// `read_events`, plus the file offset just after the last complete line read
/// (0 when there is none).
fn read_events_with_end(path: &Path, max_bytes: u64) -> (Vec<AyEvent>, u64) {
    let none = (Vec::new(), 0);
    let Ok(mut file) = File::open(path) else {
        return none;
    };
    let Ok(meta) = file.metadata() else {
        return none;
    };
    let size = meta.len();
    if size == 0 {
        return none;
    }
    let offset = size.saturating_sub(max_bytes);
    if offset > 0 && file.seek(SeekFrom::Start(offset)).is_err() {
        return none;
    }
    let mut buf = Vec::with_capacity((size - offset) as usize);
    if file.read_to_end(&mut buf).is_err() {
        return none;
    }
    let end = match buf.iter().rposition(|&b| b == b'\n') {
        Some(idx) => offset + idx as u64 + 1,
        None => return none,
    };
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if offset > 0 {
        if let Some(nl) = text.find('\n') {
            text = text[nl + 1..].to_string();
        } else {
            return none;
        }
    }
    // Only process lines terminated by '\n'.
    let committed = match text.rfind('\n') {
        Some(idx) => &text[..idx],
        None => return (Vec::new(), end),
    };
    let mut events = Vec::new();
    for line in committed.split('\n') {
        if line.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<AyEvent>(line) {
            events.push(ev);
        }
    }
    (events, end)
}

/// Fold a slice of `AyEvent`s into a live snapshot.
pub fn snapshot_from_events(events: &[AyEvent]) -> StreamSnapshot {
    let mut snap = StreamSnapshot {
        state: "active".into(),
        ..Default::default()
    };
    for ev in events {
        match ev {
            AyEvent::Session { session_id, model } => {
                snap.session_id = Some(session_id.clone());
                if model.is_some() {
                    snap.model = model.clone();
                }
            }
            AyEvent::TurnStart { .. }
            | AyEvent::Text { .. }
            | AyEvent::ToolCall { .. }
            | AyEvent::ToolResult { .. } => {
                snap.state = "active".into();
                snap.question = None;
                snap.pending_req = None;
            }
            AyEvent::NeedsInput {
                req_id,
                question,
                options,
            } => {
                snap.state = "needs_input".into();
                snap.question = Some(question.clone());
                snap.pending_req = Some(PendingRequest {
                    kind: "input".into(),
                    req_id: req_id.clone(),
                    prompt: question.clone(),
                    tool: None,
                    input: None,
                    options: options.clone().unwrap_or_default(),
                });
            }
            AyEvent::NeedsPermission {
                req_id,
                tool,
                input,
                options,
            } => {
                snap.state = "needs_input".into();
                let desc = format!(
                    "{tool}: {}",
                    serde_json::to_string(input).unwrap_or_default()
                );
                snap.question = Some(desc.clone());
                snap.pending_req = Some(PendingRequest {
                    kind: "permission".into(),
                    req_id: req_id.clone(),
                    prompt: desc,
                    tool: Some(tool.clone()),
                    input: Some(input.clone()),
                    options: options.clone(),
                });
            }
            AyEvent::TurnEnd { cost_usd, .. } => {
                snap.state = "idle".into();
                snap.question = None;
                snap.pending_req = None;
                if cost_usd.is_some() {
                    snap.cost_usd = *cost_usd;
                }
            }
            AyEvent::Error { message, .. } => {
                snap.state = "stuck".into();
                snap.question = Some(message.clone());
                snap.pending_req = None;
            }
            AyEvent::User { .. } | AyEvent::Meta { .. } => {}
        }
    }
    snap
}

/// Read the latest stream snapshot for a `PidRecord`, falling back to a full
/// cost scan if the tail window had no `turn_end.costUsd`.
pub fn read_stream_snapshot(record: &PidRecord) -> StreamSnapshot {
    let path = event_file_for(record.log_file.as_deref(), &record.cwd, record.pid);
    let events = read_events(&path, DEFAULT_TAIL_BYTES);
    let mut snap = snapshot_from_events(&events);
    if snap.cost_usd.is_none() {
        snap.cost_usd = scan_latest_cost(&path);
    }
    snap
}

/// How far the cost of one `.events.jsonl` has been read: `cost` is the latest
/// one reported before `offset`, which is always the start of a line.
#[derive(Debug, Clone, Default)]
pub struct CostScan {
    offset: u64,
    cost: Option<f64>,
    /// Device and inode the offset belongs to.
    file: (u64, u64),
}

/// `read_stream_snapshot` for a caller that polls: `scan` carries over what an
/// earlier call read, so only appended lines are searched for a cost. Reports
/// the same cost as a full scan.
pub fn resume_stream_snapshot(record: &PidRecord, scan: &mut CostScan) -> StreamSnapshot {
    let path = event_file_for(record.log_file.as_deref(), &record.cwd, record.pid);
    let (events, end) = read_events_with_end(&path, DEFAULT_TAIL_BYTES);
    let mut snap = snapshot_from_events(&events);
    if let Err(e) = scan.advance(&path, snap.cost_usd.map(|c| (c, end))) {
        // Unreadable: nothing is known about this file any more.
        tracing::debug!("cost scan of {:?} failed: {}", path, e);
        *scan = CostScan::default();
    }
    snap.cost_usd = snap.cost_usd.or(scan.cost);
    snap
}

impl CostScan {
    /// Read the complete lines after `offset`, or start over when the file was
    /// replaced or cut. `tail` is the latest cost of the file and the offset it
    /// holds for, when the caller already knows it.
    fn advance(&mut self, path: &Path, tail: Option<(f64, u64)>) -> std::io::Result<()> {
        use std::io::BufRead;
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        let id = file_id(&meta);
        if id != self.file || !self.starts_a_line(&mut file, meta.len()) {
            *self = CostScan {
                file: id,
                ..Default::default()
            };
        }
        if let Some((cost, end)) = tail {
            self.cost = Some(cost);
            self.offset = end;
            return Ok(());
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = std::io::BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if line.last() != Some(&b'\n') {
                return Ok(()); // end of file, or a line still being written
            }
            self.offset += n as u64;
            if let Some(cost) = std::str::from_utf8(&line).ok().and_then(cost_of_line) {
                self.cost = Some(cost);
            }
        }
    }

    /// Whether `offset` still follows a line end, as it does in a file that was
    /// only appended to.
    fn starts_a_line(&self, file: &mut File, len: u64) -> bool {
        if self.offset == 0 {
            return true;
        }
        let mut last = [0u8];
        self.offset <= len
            && file.seek(SeekFrom::Start(self.offset - 1)).is_ok()
            && file.read_exact(&mut last).is_ok()
            && last[0] == b'\n'
    }
}

#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_id(_meta: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// The cost a `turn_end` line reports, if it is one that does.
fn cost_of_line(line: &str) -> Option<f64> {
    if !line.contains("\"costUsd\"") {
        return None;
    }
    match serde_json::from_str::<AyEvent>(line) {
        Ok(AyEvent::TurnEnd { cost_usd, .. }) => cost_usd,
        _ => None,
    }
}

/// Scan `.events.jsonl` in bounded chunks for the latest reported `costUsd`
/// when the 256 KiB tail window did not contain a `turn_end` event.
fn scan_latest_cost(path: &Path) -> Option<f64> {
    let Ok(file) = File::open(path) else {
        return None;
    };
    let reader = std::io::BufReader::new(file);
    use std::io::BufRead;
    let mut latest = None;
    for line in reader.lines().map_while(Result::ok) {
        if let Some(c) = cost_of_line(&line) {
            latest = Some(c);
        }
    }
    latest
}

/// Check whether a `PidRecord` is a stream session (either explicitly marked
/// `mode: "stream"` or having a fresh `.events.jsonl` sidecar).
pub fn is_stream_record(record: &PidRecord) -> bool {
    if record.mode.as_deref() == Some("stream") {
        return true;
    }
    let path = event_file_for(record.log_file.as_deref(), &record.cwd, record.pid);
    if let Ok(meta) = std::fs::metadata(&path) {
        if let Ok(mtime) = meta.modified() {
            let mtime_ms = mtime
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            return mtime_ms >= record.started_at - 1000;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const FILLER: &str = "{\"type\":\"tool_result\",\"id\":\"a\",\"ok\":true}\n";

    fn turn_end(cost: f64) -> String {
        format!("{{\"type\":\"turn_end\",\"turn\":1,\"costUsd\":{cost}}}\n")
    }

    fn append(path: &Path, text: &str) {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    #[test]
    fn a_resumed_scan_reports_the_cost_of_a_full_one_and_reads_only_new_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("1111.raw.log");
        let events = dir.path().join("1111.events.jsonl");
        let record: PidRecord = serde_json::from_value(serde_json::json!({
            "pid": 1111, "cli": "codex", "cwd": "/repo/alpha", "prompt": null,
            "log_file": log.to_str().unwrap(), "status": "active",
            "exit_code": null, "exit_reason": null, "started_at": 1,
        }))
        .unwrap();
        // Pushes everything before it out of the tail window.
        let filler = FILLER.repeat(DEFAULT_TAIL_BYTES as usize / FILLER.len() + 10);
        let mut scan = CostScan::default();
        let mut check = |expected: Option<f64>| {
            let snap = resume_stream_snapshot(&record, &mut scan);
            let full = read_stream_snapshot(&record);
            assert_eq!(snap.cost_usd, expected);
            assert_eq!(
                serde_json::to_value(&snap).unwrap(),
                serde_json::to_value(&full).unwrap()
            );
            scan.offset
        };

        // Never a cost: the scan ends at the last line, so nothing is re-read.
        append(&events, &filler);
        let len = || std::fs::metadata(&events).unwrap().len();
        assert_eq!(check(None), len());

        // A cost in the tail is kept when it leaves the tail.
        append(&events, &turn_end(1.5));
        assert_eq!(check(Some(1.5)), len());
        append(&events, &filler);
        assert_eq!(check(Some(1.5)), len());

        // A cost that came and left the tail between two polls is found.
        append(&events, &(turn_end(2.5) + &filler));
        assert_eq!(check(Some(2.5)), len());

        // A line still being written is read once it is complete.
        let whole = len();
        let line = turn_end(3.5);
        append(&events, &line[..line.len() - 5]);
        assert_eq!(check(Some(2.5)), whole);
        append(&events, &(line[line.len() - 5..].to_string() + &filler));
        assert_eq!(check(Some(3.5)), len());

        // A cut or replaced file starts over.
        std::fs::File::create(&events).unwrap();
        append(&events, &filler);
        assert_eq!(check(None), len());
        append(&events, &(turn_end(4.5) + &filler));
        check(Some(4.5));
        let other = dir.path().join("other");
        append(&other, &(filler.clone() + &filler + &filler));
        std::fs::rename(&other, &events).unwrap();
        assert_eq!(check(None), len());
    }
}
