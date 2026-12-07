//! Search / replace engine for Nutser Renamer.
//!
//! The engine is deliberately content based: it does not care about file
//! extensions. Every file is read, checked for binary content and decoded with
//! the best matching encoding, so arbitrary text formats are supported.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Instant;

use walkdir::WalkDir;

/// Files bigger than this are skipped (they are almost always binary media).
pub const MAX_FILE_SIZE: u64 = 128 * 1024 * 1024;

/// How many matching lines per file are kept for the UI / export.
const MAX_LINES_PER_FILE: usize = 200;
/// Longest line snippet kept for the UI / export.
const MAX_LINE_DISPLAY: usize = 400;
/// How often progress messages are emitted.
const PROGRESS_EVERY: usize = 64;

#[derive(Clone, Debug)]
pub struct SearchParams {
    pub folder: PathBuf,
    pub needle: String,
    pub exact_match: bool,
    pub exact_word: bool,
    pub replace_with: String,
    pub backup: bool,
}

#[derive(Clone, Debug)]
pub struct MatchLine {
    pub number: usize,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct FileMatch {
    pub path: PathBuf,
    pub encoding: String,
    pub occurrences: usize,
    pub lines: Vec<MatchLine>,
    /// Matching lines that were counted but not stored because of the cap.
    pub hidden_lines: usize,
}

#[derive(Debug)]
pub enum EngineMsg {
    Progress {
        scanned: usize,
        matched_files: usize,
    },
    Found(FileMatch),
    SearchDone {
        scanned: usize,
        matched_files: usize,
        occurrences: usize,
        elapsed_ms: u128,
        cancelled: bool,
    },
    ReplaceProgress {
        done: usize,
        total: usize,
    },
    ReplaceDone {
        changed_files: usize,
        occurrences: usize,
        failed: Vec<String>,
        elapsed_ms: u128,
        cancelled: bool,
    },
}

// ---------------------------------------------------------------------------
// Encoding handling
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Legacy(&'static encoding_rs::Encoding),
}

impl TextEncoding {
    pub fn label(&self) -> String {
        match self {
            TextEncoding::Utf8 => "UTF-8".to_string(),
            TextEncoding::Utf8Bom => "UTF-8 (BOM)".to_string(),
            TextEncoding::Utf16Le => "UTF-16 LE".to_string(),
            TextEncoding::Utf16Be => "UTF-16 BE".to_string(),
            TextEncoding::Legacy(enc) => enc.name().to_string(),
        }
    }
}

/// Decode a byte buffer if it looks like text. Returns `None` for binaries.
pub fn decode_bytes(bytes: &[u8]) -> Option<(String, TextEncoding)> {
    if bytes.is_empty() {
        return None;
    }

    // BOM based detection is exact and must run first (UTF-16 contains NULs).
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let text = String::from_utf8_lossy(&bytes[3..]).into_owned();
        if looks_binary(&text) {
            return None;
        }
        return Some((text, TextEncoding::Utf8Bom));
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let text = decode_utf16(&bytes[2..], true);
        if looks_binary(&text) {
            return None;
        }
        return Some((text, TextEncoding::Utf16Le));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let text = decode_utf16(&bytes[2..], false);
        if looks_binary(&text) {
            return None;
        }
        return Some((text, TextEncoding::Utf16Be));
    }

    // Fast path: valid UTF-8 without NUL bytes.
    if !bytes.contains(&0) {
        if let Ok(text) = std::str::from_utf8(bytes) {
            if looks_binary(text) {
                return None;
            }
            return Some((text.to_owned(), TextEncoding::Utf8));
        }
    }

    // Slow path: let chardetng guess the legacy encoding.
    let mut detector = chardetng::EncodingDetector::new();
    detector.feed(bytes, true);
    let guessed = detector.guess(None, true);

    if guessed == encoding_rs::UTF_16LE {
        let text = decode_utf16(bytes, true);
        if looks_binary(&text) {
            return None;
        }
        return Some((text, TextEncoding::Utf16Le));
    }
    if guessed == encoding_rs::UTF_16BE {
        let text = decode_utf16(bytes, false);
        if looks_binary(&text) {
            return None;
        }
        return Some((text, TextEncoding::Utf16Be));
    }

    if bytes.contains(&0) {
        return None;
    }

    let (decoded, _, had_errors) = guessed.decode(bytes);
    if had_errors {
        // Cyrillic legacy files are by far the most common case where the
        // detector gives up, so fall back to windows-1251 instead of dropping
        // the file completely.
        let (fallback, _, _) = encoding_rs::WINDOWS_1251.decode(bytes);
        if looks_binary(&fallback) {
            return None;
        }
        return Some((fallback.into_owned(), TextEncoding::Legacy(encoding_rs::WINDOWS_1251)));
    }

    if looks_binary(&decoded) {
        return None;
    }
    Some((decoded.into_owned(), TextEncoding::Legacy(guessed)))
}

/// Encode text back into the encoding it was read with (BOM preserved).
pub fn encode_text(text: &str, encoding: TextEncoding) -> Vec<u8> {
    match encoding {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf8Bom => {
            let mut out = Vec::with_capacity(text.len() + 3);
            out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            out.extend_from_slice(text.as_bytes());
            out
        }
        TextEncoding::Utf16Le => encode_utf16(text, true),
        TextEncoding::Utf16Be => encode_utf16(text, false),
        TextEncoding::Legacy(enc) => {
            let (bytes, _, _) = enc.encode(text);
            bytes.into_owned()
        }
    }
}

fn encode_utf16(text: &str, little_endian: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + text.len() * 2);
    if little_endian {
        out.extend_from_slice(&[0xFF, 0xFE]);
        for unit in text.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
    } else {
        out.extend_from_slice(&[0xFE, 0xFF]);
        for unit in text.encode_utf16() {
            out.extend_from_slice(&unit.to_be_bytes());
        }
    }
    out
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

/// Very small heuristic: control characters (except whitespace) are a strong
/// signal for binary data. UTF-16 has already been decoded at this point.
fn looks_binary(text: &str) -> bool {
    let mut total = 0usize;
    let mut control = 0usize;
    for ch in text.chars().take(8192) {
        total += 1;
        if ch == '\0' {
            return true;
        }
        if ch.is_control() && !matches!(ch, '\n' | '\r' | '\t' | '\u{0B}' | '\u{0C}') {
            control += 1;
        }
    }
    total > 0 && (control as f32 / total as f32) > 0.05
}

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Matcher {
    needle: String,
    needle_folded: String,
    exact_match: bool,
    exact_word: bool,
    needle_starts_word: bool,
    needle_ends_word: bool,
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

impl Matcher {
    pub fn new(needle: &str, exact_match: bool, exact_word: bool) -> Self {
        let mut chars = needle.chars();
        let needle_starts_word = chars.next().map(is_word_char).unwrap_or(false);
        let needle_ends_word = needle.chars().next_back().map(is_word_char).unwrap_or(false);
        Self {
            needle: needle.to_string(),
            needle_folded: needle.to_lowercase(),
            exact_match,
            exact_word,
            needle_starts_word,
            needle_ends_word,
        }
    }

    /// Byte ranges of all non-overlapping matches inside `line`.
    pub fn find_ranges(&self, line: &str) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        if self.needle.is_empty() || line.is_empty() {
            return ranges;
        }

        if self.exact_match {
            let mut from = 0usize;
            while from < line.len() {
                let Some(offset) = line[from..].find(&self.needle) else {
                    break;
                };
                let start = from + offset;
                let end = start + self.needle.len();
                if self.boundary_ok(line, start, end) {
                    ranges.push((start, end));
                }
                if end <= from {
                    break;
                }
                from = end;
            }
        } else {
            let mut skip_before = 0usize;
            for (start, _) in line.char_indices() {
                if start < skip_before {
                    continue;
                }
                let Some(end) = self.match_ci_at(line, start) else {
                    continue;
                };
                if self.boundary_ok(line, start, end) {
                    ranges.push((start, end));
                    skip_before = end;
                }
            }
        }

        ranges
    }

    /// Replace every match inside a single line. Line endings are untouched.
    pub fn replace_line(&self, line: &str, replacement: &str) -> (String, usize) {
        let ranges = self.find_ranges(line);
        if ranges.is_empty() {
            return (line.to_string(), 0);
        }

        let mut out = String::with_capacity(line.len());
        let mut last = 0usize;
        for (start, end) in &ranges {
            out.push_str(&line[last..*start]);
            out.push_str(replacement);
            last = *end;
        }
        out.push_str(&line[last..]);
        (out, ranges.len())
    }

    fn match_ci_at(&self, line: &str, start: usize) -> Option<usize> {
        let mut folded = String::new();
        for (offset, ch) in line[start..].char_indices() {
            for lower in ch.to_lowercase() {
                folded.push(lower);
            }
            if !self.needle_folded.starts_with(&folded) {
                return None;
            }
            if folded.len() == self.needle_folded.len() {
                return Some(start + offset + ch.len_utf8());
            }
        }
        None
    }

    fn boundary_ok(&self, line: &str, start: usize, end: usize) -> bool {
        if !self.exact_word {
            return true;
        }
        let before_ok = if self.needle_starts_word {
            line[..start]
                .chars()
                .next_back()
                .map_or(true, |ch| !is_word_char(ch))
        } else {
            true
        };
        let after_ok = if self.needle_ends_word {
            line[end..]
                .chars()
                .next()
                .map_or(true, |ch| !is_word_char(ch))
        } else {
            true
        };
        before_ok && after_ok
    }
}

// ---------------------------------------------------------------------------
// Search / replace jobs
// ---------------------------------------------------------------------------

pub fn run_search(params: SearchParams, stop: Arc<AtomicBool>, tx: Sender<EngineMsg>) {
    let started = Instant::now();
    let matcher = Matcher::new(&params.needle, params.exact_match, params.exact_word);

    let mut scanned = 0usize;
    let mut matched_files = 0usize;
    let mut occurrences = 0usize;

    let walker = WalkDir::new(&params.folder)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 || !entry.file_type().is_dir() {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            !matches!(name.as_ref(), ".git" | ".svn" | ".hg")
        });

    for entry in walker.filter_map(Result::ok) {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if is_internal_file(path) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.len() == 0 || metadata.len() > MAX_FILE_SIZE {
            continue;
        }

        scanned += 1;

        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let Some((text, encoding)) = decode_bytes(&bytes) else {
            continue;
        };

        let mut lines = Vec::new();
        let mut file_occurrences = 0usize;
        let mut hidden_lines = 0usize;

        for (index, raw_line) in text.split_inclusive('\n').enumerate() {
            let line = raw_line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                continue;
            }
            let ranges = matcher.find_ranges(line);
            if ranges.is_empty() {
                continue;
            }
            file_occurrences += ranges.len();
            if lines.len() < MAX_LINES_PER_FILE {
                lines.push(MatchLine {
                    number: index + 1,
                    text: make_excerpt(line, ranges[0].0),
                });
            } else {
                hidden_lines += ranges.len();
            }
        }

        if file_occurrences > 0 {
            matched_files += 1;
            occurrences += file_occurrences;
            let _ = tx.send(EngineMsg::Found(FileMatch {
                path: path.to_path_buf(),
                encoding: encoding.label(),
                occurrences: file_occurrences,
                lines,
                hidden_lines,
            }));
        }

        if scanned % PROGRESS_EVERY == 0 {
            let _ = tx.send(EngineMsg::Progress {
                scanned,
                matched_files,
            });
        }
    }

    let _ = tx.send(EngineMsg::SearchDone {
        scanned,
        matched_files,
        occurrences,
        elapsed_ms: started.elapsed().as_millis(),
        cancelled: stop.load(Ordering::Relaxed),
    });
}

pub fn run_replace(
    files: Vec<PathBuf>,
    params: SearchParams,
    stop: Arc<AtomicBool>,
    tx: Sender<EngineMsg>,
) {
    let started = Instant::now();
    let matcher = Matcher::new(&params.needle, params.exact_match, params.exact_word);

    let total = files.len();
    let mut changed_files = 0usize;
    let mut occurrences = 0usize;
    let mut failed = Vec::new();
    let mut cancelled = false;

    for (index, path) in files.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        match replace_in_file(path, &matcher, &params.replace_with, params.backup) {
            Ok(0) => {}
            Ok(count) => {
                changed_files += 1;
                occurrences += count;
            }
            Err(error) => failed.push(format!("{}: {error}", path.display())),
        }
        let _ = tx.send(EngineMsg::ReplaceProgress {
            done: index + 1,
            total,
        });
    }

    let _ = tx.send(EngineMsg::ReplaceDone {
        changed_files,
        occurrences,
        failed,
        elapsed_ms: started.elapsed().as_millis(),
        cancelled,
    });
}

fn replace_in_file(
    path: &Path,
    matcher: &Matcher,
    replacement: &str,
    backup: bool,
) -> Result<usize, String> {
    let bytes = fs::read(path).map_err(|error| error.to_string())?;
    let (text, encoding) = decode_bytes(&bytes).ok_or_else(|| "not a text file".to_string())?;

    let mut output = String::with_capacity(text.len());
    let mut occurrences = 0usize;
    for line in text.split_inclusive('\n') {
        let (replaced, count) = matcher.replace_line(line, replacement);
        output.push_str(&replaced);
        occurrences += count;
    }

    if occurrences == 0 {
        return Ok(0);
    }

    if backup {
        let mut backup_path = path.as_os_str().to_os_string();
        backup_path.push(".bak");
        fs::copy(path, &backup_path).map_err(|error| format!("backup failed: {error}"))?;
    }

    let data = encode_text(&output, encoding);
    write_atomic(path, &data).map_err(|error| error.to_string())?;
    Ok(occurrences)
}

/// Write via a temporary file in the same directory, then swap it in.
fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let temp = path.with_file_name(format!(".{file_name}.nutser-tmp"));

    fs::write(&temp, data)?;

    #[cfg(windows)]
    {
        // std::fs::rename cannot replace an existing file on Windows.
        let _ = fs::remove_file(path);
    }

    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            let copied = fs::copy(&temp, path);
            let _ = fs::remove_file(&temp);
            copied.map(|_| ()).map_err(|_| rename_error)
        }
    }
}

fn is_internal_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map_or(false, |name| name.ends_with(".nutser-tmp"))
}

/// Short snippet of a long line around the first match, for the result list.
fn make_excerpt(line: &str, first_match_byte: usize) -> String {
    if line.len() <= MAX_LINE_DISPLAY {
        return line.to_string();
    }

    let match_char = line[..first_match_byte.min(line.len())].chars().count();
    let start_char = match_char.saturating_sub(80);
    let chars: Vec<char> = line.chars().collect();
    let end_char = (start_char + MAX_LINE_DISPLAY).min(chars.len());

    let mut excerpt: String = chars[start_char..end_char].iter().collect();
    if start_char > 0 {
        excerpt.insert(0, '…');
    }
    if end_char < chars.len() {
        excerpt.push('…');
    }
    excerpt
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nutser-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn case_insensitive_by_default() {
        let matcher = Matcher::new("hello", false, false);
        assert_eq!(
            matcher.find_ranges("Hello HELLO hello"),
            vec![(0, 5), (6, 11), (12, 17)]
        );
    }

    #[test]
    fn exact_match_is_case_sensitive() {
        let matcher = Matcher::new("Hello", true, false);
        assert_eq!(matcher.find_ranges("Hello hello"), vec![(0, 5)]);
    }

    #[test]
    fn exact_word_respects_boundaries() {
        let matcher = Matcher::new("cat", false, true);
        assert_eq!(matcher.find_ranges("cat concatenate cat_cat"), vec![(0, 3)]);

        let matcher = Matcher::new("кот", false, true);
        let line = "кот, котлета и кот";
        let ranges = matcher.find_ranges(line);
        assert_eq!(ranges.len(), 2);
        assert_eq!(&line[ranges[0].0..ranges[0].1], "кот");
        assert_eq!(&line[ranges[1].0..ranges[1].1], "кот");
    }

    #[test]
    fn replace_keeps_line_endings() {
        let matcher = Matcher::new("foo", false, false);
        let (output, count) = matcher.replace_line("foo bar foo\r\n", "baz");
        assert_eq!(output, "baz bar baz\r\n");
        assert_eq!(count, 2);
    }

    #[test]
    fn search_and_replace_on_disk() {
        let dir = temp_dir("disk");

        fs::write(dir.join("a.txt"), "Hello world\nhello rust\n").unwrap();

        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "Hello UTF16\n".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(dir.join("b.ini"), utf16).unwrap();

        let (cp1251, _, _) = encoding_rs::WINDOWS_1251.encode("Привет Hello\n");
        fs::write(dir.join("c.log"), cp1251.as_ref()).unwrap();

        fs::write(dir.join("binary.dat"), [0u8, 1, 2, 3, 0, 255]).unwrap();

        let params = SearchParams {
            folder: dir.clone(),
            needle: "hello".to_string(),
            exact_match: false,
            exact_word: false,
            replace_with: String::new(),
            backup: true,
        };

        let (tx, rx) = mpsc::channel();
        run_search(params.clone(), Arc::new(AtomicBool::new(false)), tx);

        let mut found_files = 0usize;
        let mut found_occurrences = 0usize;
        for message in rx {
            match message {
                EngineMsg::Found(file) => {
                    found_files += 1;
                    found_occurrences += file.occurrences;
                }
                EngineMsg::SearchDone {
                    occurrences,
                    matched_files,
                    ..
                } => {
                    assert_eq!(occurrences, found_occurrences);
                    assert_eq!(matched_files, found_files);
                }
                _ => {}
            }
        }
        assert_eq!(found_files, 3);
        assert_eq!(found_occurrences, 4);

        let files = vec![
            dir.join("a.txt"),
            dir.join("b.ini"),
            dir.join("c.log"),
        ];
        let params = SearchParams {
            replace_with: "Hi".to_string(),
            ..params
        };

        let (tx, rx) = mpsc::channel();
        run_replace(files, params, Arc::new(AtomicBool::new(false)), tx);

        let mut replaced = None;
        for message in rx {
            if let EngineMsg::ReplaceDone {
                occurrences,
                failed,
                ..
            } = message
            {
                assert!(failed.is_empty(), "{failed:?}");
                replaced = Some(occurrences);
            }
        }
        assert_eq!(replaced, Some(4));

        let a = fs::read_to_string(dir.join("a.txt")).unwrap();
        assert!(a.contains("Hi world"));
        assert!(a.contains("Hi rust"));
        assert!(dir.join("a.txt.bak").exists());

        let b = fs::read(dir.join("b.ini")).unwrap();
        assert!(b.starts_with(&[0xFF, 0xFE]));
        let (b_text, _) = decode_bytes(&b).unwrap();
        assert_eq!(b_text, "Hi UTF16\n");

        let c = fs::read(dir.join("c.log")).unwrap();
        let (c_text, encoding) = decode_bytes(&c).unwrap();
        assert_eq!(c_text, "Привет Hi\n");
        assert!(matches!(encoding, TextEncoding::Legacy(_)));

        let _ = fs::remove_dir_all(&dir);
    }
}
