//! Incremental reader for Claude Code session transcripts
//! (`~/.claude/projects/<project>/<session>.jsonl`).
//!
//! Transcripts are append-only JSONL and grow to hundreds of MB. The TS
//! wrapper re-read and re-parsed the whole file every 3s, which held
//! multi-GB heaps. This reader keeps a byte cursor, reads only appended
//! bytes in fixed-size chunks, and holds at most one chunk plus one
//! unfinished line in memory.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

const CHUNK: usize = 1 << 20;
const FINGERPRINT: usize = 64;

/// Claude Code bookkeeping lines that are not conversation messages.
const INTERNAL_TYPES: &[&str] = &["file-history-snapshot", "change", "queue-operation"];

/// One new transcript line, already JSON-parsed.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Stable dedupe key (uuid, or summary key), see [`entry_key`].
    pub key: String,
    pub value: Value,
}

/// Dedupe key matching the TS scanner's `messageKey` / `transcriptEventKey`.
pub fn entry_key(v: &Value) -> Option<String> {
    let ty = v.get("type")?.as_str()?;
    match ty {
        "summary" => Some(format!(
            "summary: {}: {}",
            v.get("leafUuid")?.as_str()?,
            v.get("summary")?.as_str()?
        )),
        "user" | "assistant" | "system" => Some(v.get("uuid")?.as_str()?.to_owned()),
        _ => v.get("uuid").and_then(Value::as_str).map(|u| format!("event:{u}")),
    }
}

/// Byte cursor over a single transcript file.
#[derive(Debug)]
pub struct Tailer {
    path: PathBuf,
    offset: u64,
    ino: Option<u64>,
    /// Bytes after the last newline (line still being written). Raw bytes,
    /// so a UTF-8 sequence split across reads is never decoded early.
    partial: Vec<u8>,
    /// Last bytes before `offset`; re-checked each poll to detect a file
    /// replaced in place (same inode, size >= offset).
    fingerprint: Vec<u8>,
}

impl Tailer {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), offset: 0, ino: None, partial: Vec::new(), fingerprint: Vec::new() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Read everything appended since the last call, invoking `f` for each
    /// complete line that parses as JSON. A missing file yields nothing.
    pub fn poll(&mut self, mut f: impl FnMut(Value)) -> io::Result<()> {
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        let size = meta.len();
        let ino = inode(&meta);

        let mut replaced = self.ino != Some(ino) || size < self.offset;
        if !replaced && !self.fingerprint.is_empty() {
            let mut check = vec![0; self.fingerprint.len()];
            file.seek(SeekFrom::Start(self.offset - check.len() as u64))?;
            file.read_exact(&mut check)?;
            replaced = check != self.fingerprint;
        }
        if replaced {
            self.offset = 0;
            self.ino = Some(ino);
            self.partial.clear();
            self.fingerprint.clear();
        }

        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = vec![0u8; CHUNK];
        while self.offset < size {
            let want = CHUNK.min((size - self.offset) as usize);
            let n = file.read(&mut buf[..want])?;
            if n == 0 {
                break;
            }
            let read = &buf[..n];
            self.offset += n as u64;
            self.update_fingerprint(read);

            let mut start = 0;
            for nl in memchr::memchr_iter(b'\n', read) {
                let line = &read[start..nl];
                start = nl + 1;
                if self.partial.is_empty() {
                    parse_line(line, &mut f);
                } else {
                    self.partial.extend_from_slice(line);
                    let joined = std::mem::take(&mut self.partial);
                    parse_line(&joined, &mut f);
                }
            }
            self.partial.extend_from_slice(&read[start..]);
        }
        Ok(())
    }

    fn update_fingerprint(&mut self, read: &[u8]) {
        if read.len() >= FINGERPRINT {
            self.fingerprint.clear();
            self.fingerprint.extend_from_slice(&read[read.len() - FINGERPRINT..]);
        } else {
            self.fingerprint.extend_from_slice(read);
            let excess = self.fingerprint.len().saturating_sub(FINGERPRINT);
            self.fingerprint.drain(..excess);
        }
    }
}

fn parse_line(line: &[u8], f: &mut impl FnMut(Value)) {
    if line.iter().all(u8::is_ascii_whitespace) {
        return;
    }
    let Ok(v) = serde_json::from_slice::<Value>(line) else { return };
    if let Some(ty) = v.get("type").and_then(Value::as_str) {
        if INTERNAL_TYPES.contains(&ty) {
            return;
        }
    }
    f(v);
}

#[cfg(unix)]
fn inode(meta: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(meta)
}

#[cfg(not(unix))]
fn inode(_meta: &std::fs::Metadata) -> u64 {
    0
}

/// A [`Tailer`] plus a seen-key set, so a reset (file replaced) never
/// re-emits entries that were already delivered.
#[derive(Debug)]
pub struct DedupTailer {
    tailer: Tailer,
    seen: HashSet<String>,
}

impl DedupTailer {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { tailer: Tailer::new(path), seen: HashSet::new() }
    }

    /// Consume what is on disk now without emitting it (e.g. on `--resume`,
    /// when the server already holds the history).
    pub fn skip_existing(&mut self) -> io::Result<()> {
        let seen = &mut self.seen;
        self.tailer.poll(|value| {
            if let Some(key) = entry_key(&value) {
                seen.insert(key);
            }
        })
    }

    /// New, never-before-seen entries appended since the last poll.
    pub fn poll(&mut self) -> io::Result<Vec<Entry>> {
        let seen = &mut self.seen;
        let mut out = Vec::new();
        self.tailer.poll(|value| {
            let Some(key) = entry_key(&value) else { return };
            if seen.insert(key.clone()) {
                out.push(Entry { key, value });
            }
        })?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
