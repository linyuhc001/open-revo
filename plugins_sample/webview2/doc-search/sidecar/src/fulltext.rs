//! Optional document-content index (built with `--features fulltext`).
//! Design follows the DocSniffer approach: Tantivy + CJK unigram tokenizer,
//! content indexed but NOT stored; snippets are produced by re-reading a hit.

use crate::{excluded_path, incremental_dirs, load_full_index, plugin_dir, SearchItem};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{AllQuery, QueryParser, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, NumericOptions, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::tokenizer::{Token, TokenStream, Tokenizer};
use tantivy::{Index, IndexReader, IndexWriter, TantivyDocument, Term};

const TOKENIZER_ZH: &str = "zh";
const MAX_CANDIDATES: usize = 1_000_000;
const MAX_DOC_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CONTENT: usize = 16 * 1024;
const MAX_ARCHIVE_TOTAL: u64 = 100 * 1024 * 1024;
const DOC_EXTS: &[&str] = &[
    "txt", "md", "markdown", "log", "ini", "json", "csv", "xml", "html", "htm", "yaml",
    "yml", "toml", "py", "rs", "js", "ts", "c", "cpp", "h", "cs", "java", "go", "sql",
    "doc", "docx", "xlsx", "xlsm", "pptx", "pdf",
];

pub struct DocStatus {
    pub count: usize,
    pub building: bool,
    pub scanned: usize,
    pub elapsed_s: u64,
    pub bytes: u64,
    pub error: String,
}

#[derive(Clone, Copy)]
struct Fields {
    id: Field,
    path: Field,
    name: Field,
    content: Field,
    size: Field,
    mtime: Field,
}

fn build_schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let raw = TextFieldIndexing::default()
        .set_tokenizer("raw")
        .set_index_option(IndexRecordOption::Basic);
    let zh = TextFieldIndexing::default()
        .set_tokenizer(TOKENIZER_ZH)
        .set_index_option(IndexRecordOption::WithFreqsAndPositions);
    let id = b.add_text_field("id", TextOptions::default().set_indexing_options(raw));
    let path = b.add_text_field(
        "path",
        TextOptions::default().set_indexing_options(zh.clone()).set_stored(),
    );
    let name = b.add_text_field(
        "name",
        TextOptions::default().set_indexing_options(zh.clone()).set_stored(),
    );
    // Content is indexed for search but deliberately not stored.
    let content = b.add_text_field("content", TextOptions::default().set_indexing_options(zh));
    let numeric = NumericOptions::default().set_indexed().set_stored().set_fast();
    let size = b.add_u64_field("size", numeric.clone());
    let mtime = b.add_u64_field("mtime", numeric);
    (
        b.build(),
        Fields { id, path, name, content, size, mtime },
    )
}

/// Mutable build progress, shared separately so status queries never block
/// on a long-running index build.
#[derive(Default)]
struct DocProgress {
    building: bool,
    started: Option<Instant>,
    scanned: usize,
    error: String,
}

pub struct DocIndex {
    index: Index,
    reader: IndexReader,
    writer: Arc<Mutex<IndexWriter>>,
    fields: Fields,
    dir: PathBuf,
    progress: Arc<Mutex<DocProgress>>,
}

impl DocIndex {
    pub fn new() -> DocIndex {
        let dir = plugin_dir().join("docindex");
        fs::create_dir_all(&dir).expect("create docindex dir");
        let (schema, fields) = build_schema();
        let index = if dir.join("meta.json").exists() {
            Index::open_in_dir(&dir).expect("open docindex")
        } else {
            Index::create_in_dir(&dir, schema).expect("create docindex")
        };
        index.tokenizers().register(TOKENIZER_ZH, CjkTokenizer);
        let reader = index.reader().expect("docindex reader");
        let writer = index.writer(50_000_000).expect("docindex writer");
        DocIndex {
            index,
            reader,
            writer: Arc::new(Mutex::new(writer)),
            fields,
            dir,
            progress: Arc::new(Mutex::new(DocProgress::default())),
        }
    }

    pub fn status(&self) -> DocStatus {
        let count = self
            .reader
            .searcher()
            .search(&AllQuery, &Count)
            .unwrap_or(0);
        let mut bytes = 0u64;
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for e in entries.flatten() {
                if let Ok(m) = e.metadata() {
                    bytes += m.len();
                }
            }
        }
        let p = match self.progress.lock() {
            Ok(p) => p,
            Err(_) => {
                return DocStatus {
                    count,
                    building: false,
                    scanned: 0,
                    elapsed_s: 0,
                    bytes,
                    error: "progress lock poisoned".to_string(),
                }
            }
        };
        DocStatus {
            count,
            building: p.building,
            scanned: p.scanned,
            elapsed_s: p.started.map(|t| t.elapsed().as_secs()).unwrap_or(0),
            bytes,
            error: p.error.clone(),
        }
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<SearchItem> {
        let q = query.trim();
        if q.is_empty() {
            return Vec::new();
        }
        let escaped = q.replace('\\', "\\\\").replace('"', "\\\"");
        let parser = QueryParser::for_index(
            &self.index,
            vec![self.fields.name, self.fields.content, self.fields.path],
        );
        let parsed = match parser.parse_query(&format!("\"{}\"", escaped)) {
            Ok(p) => p,
            Err(_) => return Vec::new(),
        };
        let searcher = self.reader.searcher();
        let hits = match searcher.search(&parsed, &TopDocs::with_limit(limit)) {
            Ok(h) => h,
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        for (_, addr) in hits {
            let doc: TantivyDocument = match searcher.doc(addr) {
                Ok(d) => d,
                Err(_) => continue,
            };
            let path = match doc.get_first(self.fields.path).and_then(|v| v.as_str()) {
                Some(p) => p.to_string(),
                None => continue,
            };
            let title = doc
                .get_first(self.fields.name)
                .and_then(|v| v.as_str())
                .unwrap_or(&path)
                .to_string();
            let snippet = snippet_from_file(&path, q);
            out.push(SearchItem {
                title,
                path,
                kind: "doc".to_string(),
                content: snippet,
            });
        }
        out
    }
}

fn stored_meta(reader: &IndexReader, fields: &Fields, path: &str) -> Option<(u64, u64)> {
    let term = Term::from_field_text(fields.id, path);
    let query = TermQuery::new(term, IndexRecordOption::Basic);
    let searcher = reader.searcher();
    let (_, addr) = searcher
        .search(&query, &TopDocs::with_limit(1))
        .ok()?
        .into_iter()
        .next()?;
    let doc: TantivyDocument = searcher.doc(addr).ok()?;
    let mtime = doc.get_first(fields.mtime)?.as_u64()?;
    let size = doc.get_first(fields.size)?.as_u64()?;
    Some((mtime, size))
}

/// Build to exhaustion: no 20k cap. Runs on a detached thread holding only
/// cloned index parts, so `docs.lock()` (status/search) stays responsive.
fn build_index_core(
    reader: &IndexReader,
    writer: &Arc<Mutex<IndexWriter>>,
    fields: &Fields,
    progress: &Arc<Mutex<DocProgress>>,
    all_paths: bool,
) {
    let candidates: Vec<PathBuf> = if all_paths {
        load_full_index()
            .into_iter()
            .map(PathBuf::from)
            .filter(|p| is_doc(p))
            .collect()
    } else {
        let mut files = Vec::new();
        for dir in incremental_dirs() {
            collect_docs(&dir, &mut files, 0);
        }
        files
    };

    let mut commits = 0usize;
    for path in candidates {
        let meta = match fs::metadata(&path) {
            Ok(m) if m.is_file() && m.len() <= MAX_DOC_BYTES => m,
            _ => continue,
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let size = meta.len();
        let p = path.to_string_lossy().into_owned();
        if stored_meta(reader, fields, &p) == Some((mtime, size)) {
            continue;
        }
        let content = match extract_text(&path) {
            Some(c) => c,
            None => continue,
        };
        let content: String = content.chars().take(MAX_CONTENT).collect();
        if content.trim().is_empty() {
            continue;
        }
        let id_term = Term::from_field_text(fields.id, &p);
        if let Ok(w) = writer.lock() {
            w.delete_term(id_term);
            let mut doc = TantivyDocument::new();
            doc.add_text(fields.id, &p);
            doc.add_text(fields.path, &p);
            doc.add_text(
                fields.name,
                path.file_name().and_then(|n| n.to_str()).unwrap_or(&p),
            );
            doc.add_text(fields.content, content);
            doc.add_u64(fields.size, size);
            doc.add_u64(fields.mtime, mtime);
            let _ = w.add_document(doc);
        }
        if let Ok(mut pg) = progress.lock() {
            pg.scanned += 1;
        }
        commits += 1;
        if commits >= 500 {
            if let Ok(mut w) = writer.lock() {
                let _ = w.commit();
            }
            let _ = reader.reload();
            commits = 0;
        }
    }

    // Remove rows whose files are gone (NotFound only). Cover the whole index.
    let paths: Vec<String> = {
        let searcher = reader.searcher();
        let num = searcher.num_docs() as usize;
        match searcher.search(&AllQuery, &TopDocs::with_limit(num.max(1))) {
            Ok(hits) => hits
                .into_iter()
                .filter_map(|(_, addr)| {
                    let d: TantivyDocument = searcher.doc(addr).ok()?;
                    d.get_first(fields.path)
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    };
    for p in paths {
        if let Err(e) = fs::metadata(&p) {
            if e.kind() == ErrorKind::NotFound {
                if let Ok(w) = writer.lock() {
                    w.delete_term(Term::from_field_text(fields.id, &p));
                }
            }
        }
    }
    if let Ok(mut w) = writer.lock() {
        if let Err(e) = w.commit() {
            if let Ok(mut pg) = progress.lock() {
                pg.error = format!("提交索引失败: {}", e);
            }
        } else if let Ok(mut pg) = progress.lock() {
            pg.error.clear();
        }
    }
    let _ = reader.reload();
    if let Ok(mut pg) = progress.lock() {
        pg.building = false;
        pg.started = None;
    }
}

pub fn start_build(docs: &Arc<Mutex<DocIndex>>, all_paths: bool) -> bool {
    let g = match docs.lock() {
        Ok(g) => g,
        Err(_) => return false,
    };
    {
        let mut pg = match g.progress.lock() {
            Ok(pg) => pg,
            Err(_) => return false,
        };
        if pg.building {
            return false;
        }
        pg.building = true;
        pg.started = Some(Instant::now());
        pg.scanned = 0;
        pg.error.clear();
    }
    let reader = g.reader.clone();
    let writer = Arc::clone(&g.writer);
    let fields = g.fields;
    let progress = Arc::clone(&g.progress);
    drop(g);
    thread::spawn(move || {
        build_index_core(&reader, &writer, &fields, &progress, all_paths);
    });
    true
}

fn is_doc(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| DOC_EXTS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

fn collect_docs(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 8 || out.len() >= MAX_CANDIDATES {
        return;
    }
    let rd = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if excluded_path(&p) {
            continue;
        }
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            collect_docs(&p, out, depth + 1);
        } else if is_doc(&p) {
            out.push(p);
        }
    }
}

fn extract_text(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_lowercase();
    if fs::metadata(path).ok()?.len() > MAX_DOC_BYTES {
        return None;
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match ext.as_str() {
        "txt" | "md" | "markdown" | "log" | "ini" | "json" | "csv" | "xml" | "html" | "htm"
        | "yaml" | "yml" | "toml" | "py" | "rs" | "js" | "ts" | "c" | "cpp" | "h" | "cs"
        | "java" | "go" | "sql" => read_text(path),
        "doc" => ole_doc_text(path),
        "docx" => zip_text(path, |n| n == "word/document.xml"),
        "xlsx" | "xlsm" => zip_text(path, |n| {
            n.contains("sharedStrings") || n.contains("worksheets/sheet")
        }),
        "pptx" => zip_text(path, |n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml")),
        "pdf" => pdf_extract::extract_text(path).ok(),
        _ => None,
    }));
    result.ok().flatten()
}

/// Extract readable text from a legacy Word 97-2003 (.doc) OLE2 file without an
/// external parser. Word stores CJK body text as UTF-16LE; scanning aligned
/// UTF-16 code units for printable runs recovers it well enough for indexing.
fn ole_doc_text(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let flush = |run: &mut String, out: &mut String| {
        if run.chars().count() >= 4 {
            let s = run.trim();
            if !s.is_empty()
                && !s.contains("SummaryInformation")
                && !s.contains("WordDocument")
                && !s.contains("WpsCustomData")
            {
                out.push_str(s);
                out.push('\n');
            }
        }
        run.clear();
    };
    let mut out = String::new();
    let mut run = String::new();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        let unit = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        let keep = match char::from_u32(unit as u32) {
            Some(c) => {
                c.is_alphanumeric()
                    || c.is_whitespace()
                    || "，。；：！？、（）【】《》“”‘’.,;:!?()[]-_/'\"\\@#$%^&*+=<>~`|".contains(c)
            }
            None => false,
        };
        if keep {
            run.push(char::from_u32(unit as u32).unwrap());
        } else {
            flush(&mut run, &mut out);
        }
        i += 2;
    }
    flush(&mut run, &mut out);
    if out.trim().is_empty() { None } else { Some(out) }
}

fn read_text(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    if let Some((enc, bom)) = encoding_rs::Encoding::for_bom(&bytes) {
        return Some(enc.decode(&bytes[bom..]).0.into_owned());
    }
    if let Ok(s) = std::str::from_utf8(&bytes) {
        return Some(s.to_string());
    }
    let mut detector = chardetng::EncodingDetector::new();
    detector.feed(&bytes, true);
    let enc = detector.guess(None, true);
    Some(enc.decode(&bytes).0.into_owned())
}

fn zip_text(path: &Path, keep: impl Fn(&str) -> bool) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let mut total = 0u64;
    for i in 0..archive.len() {
        if let Ok(f) = archive.by_index(i) {
            total = total.saturating_add(f.size());
        }
    }
    if total > MAX_ARCHIVE_TOTAL {
        return None;
    }
    let mut out = String::new();
    for i in 0..archive.len() {
        let name = match archive.by_index(i) {
            Ok(f) => f.name().to_string(),
            Err(_) => continue,
        };
        if !keep(&name) {
            continue;
        }
        let mut f = match archive.by_index(i) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let mut xml = String::new();
        if f.take(MAX_DOC_BYTES + 1).read_to_string(&mut xml).is_err() {
            continue;
        }
        if xml.len() as u64 > MAX_DOC_BYTES {
            continue;
        }
        out.push_str(&strip_xml(&xml));
        out.push(' ');
        if out.len() >= MAX_CONTENT * 2 {
            break;
        }
    }
    Some(out)
}

fn strip_xml(xml: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in xml.chars() {
        if c == '<' {
            in_tag = true;
        } else if c == '>' {
            in_tag = false;
        } else if !in_tag {
            out.push(c);
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn snippet_from_file(path: &str, q: &str) -> String {
    let text = match extract_text(Path::new(path)) {
        Some(t) => t,
        None => return String::new(),
    };
    let chars: Vec<char> = text.chars().take(MAX_CONTENT).collect();
    let needle: Vec<char> = q.to_lowercase().chars().collect();
    let lower: String = chars.iter().collect::<String>().to_lowercase();
    let lower_chars: Vec<char> = lower.chars().collect();
    let pos = if needle.is_empty() {
        0
    } else {
        lower_chars
            .windows(needle.len())
            .position(|w| w == needle.as_slice())
            .unwrap_or(0)
    };
    let start = pos.saturating_sub(40);
    let end = (pos + needle.len() + 80).min(chars.len());
    chars[start..end].iter().collect()
}

// ---- CJK unigram tokenizer (no external dictionary) -----------------------
#[derive(Clone, Default)]
pub struct CjkTokenizer;

impl Tokenizer for CjkTokenizer {
    type TokenStream<'a> = CjkStream<'a>;
    fn token_stream<'a>(&mut self, text: &'a str) -> Self::TokenStream<'a> {
        CjkStream { text, idx: 0, position: 0, token: Token::default() }
    }
}

pub struct CjkStream<'a> {
    text: &'a str,
    idx: usize,
    position: usize,
    token: Token,
}

impl TokenStream for CjkStream<'_> {
    fn advance(&mut self) -> bool {
        let bytes = self.text.as_bytes();
        while self.idx < bytes.len() {
            let ch = self.text[self.idx..].chars().next().unwrap();
            let len = ch.len_utf8();
            if ch.is_ascii_alphanumeric() {
                let start = self.idx;
                let mut end = start + len;
                while end < bytes.len() {
                    let c = self.text[end..].chars().next().unwrap();
                    if !c.is_ascii_alphanumeric() {
                        break;
                    }
                    end += c.len_utf8();
                }
                self.emit(start, end, bytes[start..end].iter().map(|b| b.to_ascii_lowercase() as char).collect());
                self.idx = end;
                return true;
            } else if (ch as u32) >= 0x2e80 && !ch.is_whitespace() {
                let start = self.idx;
                self.emit(start, start + len, ch.to_lowercase().to_string());
                self.idx += len;
                return true;
            }
            self.idx += len;
        }
        false
    }
    fn token(&self) -> &Token { &self.token }
    fn token_mut(&mut self) -> &mut Token { &mut self.token }
}

impl CjkStream<'_> {
    fn emit(&mut self, from: usize, to: usize, text: String) {
        self.token.offset_from = from;
        self.token.offset_to = to;
        self.token.position = self.position;
        self.token.position_length = 1;
        self.token.text = text;
        self.position += 1;
    }
}
