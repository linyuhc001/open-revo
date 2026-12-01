// file-search-service
// Lightweight companion service for the OpenRevo File Search plugin.
// Modelled after process-manager's sidecar:
//   * listening port is configurable from the plugin page and persisted in
//     manifest.json (`service.port` / `health_url` / `args` are the single
//     source of truth, re-read by the host on every start).
//   * real bind probe for port-conflict detection.
//   * lifecycle (start on plugin enable / stop when dormant) is managed by
//     the host via `service.auto_start` / `service.auto_stop`; after a port
//     change the service spawns a fresh instance and exits.
//
// HTTP API (all on 127.0.0.1):
//   GET  /api/health
//   GET  /api/search?q=...&limit=20
//   POST /api/index/rebuild
//   POST /api/index/full                 start a full-disk filename index build
//   GET  /api/index/full/status          build progress / index size
//   GET  /api/port/check?port=N
//   POST /api/config/port            { "port": 19112 }
//   POST /api/open                   { "path": "...", "reveal": false }
//   GET  /api/wake
// No async runtime: a small threaded TCP server is enough for a local daemon.

#[cfg(feature = "fulltext")]
mod fulltext;
#[cfg(not(feature = "fulltext"))]
mod docstub {
    use super::SearchItem;
    use std::sync::{Arc, Mutex};

    pub struct DocStatus {
        pub count: usize,
        pub building: bool,
        pub scanned: usize,
        pub elapsed_s: u64,
        pub bytes: u64,
        pub error: String,
    }
    pub struct DocIndex;
    impl DocIndex {
        pub fn new() -> Self { DocIndex }
        pub fn status(&self) -> DocStatus {
            DocStatus {
                count: 0,
                building: false,
                scanned: 0,
                elapsed_s: 0,
                bytes: 0,
                error: "fulltext feature not enabled".to_string(),
            }
        }
        pub fn search(&self, _q: &str, _limit: usize) -> Vec<SearchItem> { Vec::new() }
    }
    pub fn start_build(_d: &Arc<Mutex<DocIndex>>, _all: bool) -> bool { false }
}

#[cfg(feature = "fulltext")]
use fulltext::{start_build, DocIndex, DocStatus};
#[cfg(not(feature = "fulltext"))]
use docstub::{start_build, DocIndex, DocStatus};

use serde::{Deserialize, Serialize};
use std::fs;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

// ShellExecuteW = the same "open with the system default app" action as
// double-clicking a file in Explorer. Using cmd /C start or explorer.exe
// directly both introduce argument-quoting quirks, so call the shell API.
#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(
        hwnd: *mut std::ffi::c_void,
        lpoperation: *const u16,
        lpfile: *const u16,
        lpparameters: *const u16,
        lpdirectory: *const u16,
        nshow: i32,
    ) -> *mut std::ffi::c_void;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Reveal a file in Explorer with it selected. ShellExecuteW takes a raw
/// command-line string for its parameters, so the whole `/select,<path>` is
/// passed verbatim (with the path quoted) -- Explorer parses this correctly
/// even with spaces/CJK, unlike Rust's per-argument quoting in Command.
fn reveal_in_explorer(target: &str) -> bool {
    let op = wide("open");
    let file = wide("explorer.exe");
    let params = wide(&format!("/select,\"{}\"", target));
    unsafe {
        let r = ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            std::ptr::null(),
            1,
        );
        (r as usize) > 32
    }
}

fn shell_execute(target: &str, verb: &str) -> bool {
    let op = wide(verb);
    let file = wide(target);
    unsafe {
        let r = ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        );
        (r as usize) > 32
    }
}
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(feature = "fulltext")]
const VERSION: &str = "3.0.0-docs";
#[cfg(not(feature = "fulltext"))]
const VERSION: &str = "2.1.0";
const DEFAULT_PORT: u16 = 19112;
/// Idle seconds after which the service reports itself dormant. The host owns
/// the real process lifecycle via auto_start/auto_stop; this flag lets the
/// panel show an accurate "asleep" state.
const DORMANT_AFTER_SECS: u64 = 180;

#[derive(Clone, Serialize, Deserialize)]
struct SearchItem {
    title: String,
    path: String,
    kind: String,
    content: String,
}

struct State {
    items: Vec<SearchItem>,
    port: u16,
    start: Instant,
    last_request: Instant,
}

/// Compact full-disk filename index. Kept under a separate lock so a long
/// filename scan does not block health/status requests.
struct FullIndex {
    paths: Vec<String>,
    building: bool,
    dirty: bool,
    scanned: usize,
    started: Option<Instant>,
    error: String,
}

/// exe lives at <plugin>/sidecar/file-search-service.exe -> plugin root is two levels up.
fn plugin_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().and_then(|d| d.parent()).map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn manifest_path() -> PathBuf {
    plugin_dir().join("manifest.json")
}

fn index_path() -> PathBuf {
    plugin_dir().join("index.json")
}

fn load_index() -> Vec<SearchItem> {
    let text = match fs::read_to_string(index_path()) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_index(items: &[SearchItem]) {
    if let Ok(text) = serde_json::to_string(items) {
        let _ = fs::write(index_path(), text);
    }
}

// ---- compact full-disk filename index ------------------------------------
// Format: "RFI1" | u32 count | repeated [u16 shared_prefix_len, u16 suffix_len, suffix bytes].
// Paths are sorted, so each entry only stores what differs from the previous
// one. This keeps a few hundred thousand paths in the tens-of-MB range.
const FULL_MAGIC: &[u8; 4] = b"RFI1";
const MAX_FULL_FILES: usize = 800_000;
const EXCLUDED_PARTS: &[&str] = &[
    "\\windows\\", "\\program files", "\\programdata\\", "\\appdata\\",
    "\\$recycle.bin\\", "\\system volume information\\", "\\node_modules\\",
    "\\.git\\", "\\target\\", "\\__pycache__\\", "\\.cache\\", "\\temp\\",
    "\\tmp\\", "\\.venv\\", "\\venv\\",
];

fn full_index_path() -> PathBuf {
    plugin_dir().join("filename.idx")
}

fn excluded_path(p: &Path) -> bool {
    let s = p.to_string_lossy().to_lowercase();
    EXCLUDED_PARTS.iter().any(|part| s.contains(part))
}

fn full_roots() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let mut roots = Vec::new();
        for c in b'A'..=b'Z' {
            let root = PathBuf::from(format!("{}:\\", c as char));
            if root.is_dir() {
                roots.push(root);
            }
        }
        roots
    }
    #[cfg(not(windows))]
    {
        vec![home_dir()]
    }
}

fn save_full_index(paths: &[String]) -> std::io::Result<()> {
    let tmp = plugin_dir().join("filename.idx.tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(FULL_MAGIC)?;
    f.write_all(&(paths.len() as u32).to_le_bytes())?;
    let mut prev = String::new();
    for p in paths {
        let pb = p.as_bytes();
        let prb = prev.as_bytes();
        let max = pb.len().min(prb.len()).min(u16::MAX as usize);
        let mut prefix = 0usize;
        while prefix < max && pb[prefix] == prb[prefix] {
            prefix += 1;
        }
        let suffix = &pb[prefix..];
        if suffix.len() > u16::MAX as usize {
            continue;
        }
        f.write_all(&(prefix as u16).to_le_bytes())?;
        f.write_all(&(suffix.len() as u16).to_le_bytes())?;
        f.write_all(suffix)?;
        prev.clear();
        prev.push_str(p);
    }
    f.flush()?;
    drop(f);
    fs::rename(&tmp, full_index_path())
}

fn load_full_index() -> Vec<String> {
    let data = match fs::read(full_index_path()) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    if data.len() < 8 || &data[..4] != FULL_MAGIC {
        return Vec::new();
    }
    let count = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    let mut out = Vec::with_capacity(count.min(200_000));
    let mut i = 8usize;
    let mut prev = String::new();
    for _ in 0..count {
        if i + 4 > data.len() {
            break;
        }
        let prefix = u16::from_le_bytes([data[i], data[i + 1]]) as usize;
        let suffix_len = u16::from_le_bytes([data[i + 2], data[i + 3]]) as usize;
        i += 4;
        if i + suffix_len > data.len() {
            break;
        }
        let mut bytes = Vec::with_capacity(prefix + suffix_len);
        let safe_prefix = prefix.min(prev.len());
        bytes.extend_from_slice(&prev.as_bytes()[..safe_prefix]);
        bytes.extend_from_slice(&data[i..i + suffix_len]);
        i += suffix_len;
        let cur = String::from_utf8_lossy(&bytes).into_owned();
        prev = cur.clone();
        out.push(cur);
    }
    out
}

fn scan_full_paths(progress: &Arc<Mutex<FullIndex>>) -> Vec<String> {
    let mut stack = full_roots();
    let mut out: Vec<String> = Vec::new();
    let mut reported = 0usize;
    while let Some(dir) = stack.pop() {
        if out.len() >= MAX_FULL_FILES {
            break;
        }
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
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
                stack.push(p);
            } else {
                out.push(p.to_string_lossy().into_owned());
            }
        }
        if out.len().saturating_sub(reported) >= 5000 {
            reported = out.len();
            if let Ok(mut g) = progress.lock() {
                g.scanned = out.len();
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Directories refreshed whenever the sidecar wakes up. Deliberately small:
/// a quick incremental pass, not another full-disk scan.
fn incremental_dirs() -> Vec<PathBuf> {
    let home = home_dir();
    [home.join("Desktop"), home.join("Downloads"), home.join("Documents")]
        .into_iter()
        .filter(|p| p.is_dir())
        .collect()
}

/// Collect files under `dirs` that are not in the sorted snapshot yet.
fn scan_new_paths(dirs: &[PathBuf], snapshot: &[String], cap: usize) -> Vec<String> {
    let mut stack: Vec<PathBuf> = dirs.to_vec();
    let mut out: Vec<String> = Vec::new();
    while let Some(dir) = stack.pop() {
        if out.len() >= cap {
            break;
        }
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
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
                stack.push(p);
            } else {
                let s = p.to_string_lossy().into_owned();
                if snapshot.binary_search(&s).is_err() && !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Add recently created files in common user folders to the existing index.
/// No wholesale replacement: deletions are handled lazily by search hits.
fn run_incremental(full: &Arc<Mutex<FullIndex>>) {
    let snapshot = match full.lock() {
        Ok(g) if !g.building => g.paths.clone(),
        _ => return,
    };
    let fresh = scan_new_paths(&incremental_dirs(), &snapshot, 50_000);
    if fresh.is_empty() {
        return;
    }
    if let Ok(mut g) = full.lock() {
        if g.building {
            return;
        }
        let mut to_add = Vec::new();
        for p in fresh {
            if g.paths.binary_search(&p).is_err() {
                to_add.push(p);
            }
        }
        g.paths.extend(to_add);
        g.paths.sort();
        g.paths.dedup();
        let paths = g.paths.clone();
        match save_full_index(&paths) {
            Ok(_) => {
                g.dirty = false;
                g.error.clear();
            }
            Err(e) => g.error = format!("增量索引写入失败: {}", e),
        }
    }
}

/// Persist lazy deletions outside the request path. Holding the lock while
/// writing keeps the file consistent if a full rebuild starts meanwhile.
fn save_dirty_loop(full: Arc<Mutex<FullIndex>>) {
    loop {
        thread::sleep(Duration::from_secs(10));
        let pending = match full.lock() {
            Ok(g) => g.dirty && !g.building,
            Err(_) => false,
        };
        if !pending {
            continue;
        }
        if let Ok(mut g) = full.lock() {
            if !g.dirty || g.building {
                continue;
            }
            match save_full_index(&g.paths) {
                Ok(_) => {
                    g.dirty = false;
                    g.error.clear();
                }
                Err(e) => g.error = format!("索引写回失败: {}", e),
            }
        }
    }
}

fn build_full_index(progress: Arc<Mutex<FullIndex>>) {
    let paths = scan_full_paths(&progress);
    if let Err(e) = save_full_index(&paths) {
        if let Ok(mut g) = progress.lock() {
            g.error = format!("写入索引失败: {}", e);
            g.building = false;
            g.started = None;
        }
        return;
    }
    if let Ok(mut g) = progress.lock() {
        g.paths = paths;
        g.scanned = g.paths.len();
        g.building = false;
        g.dirty = false;
        g.started = None;
        g.error.clear();
    }
}

/// Port declared in manifest.json (source of truth).
fn manifest_port() -> Option<u16> {
    let text = fs::read_to_string(manifest_path()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("service")?
        .get("port")?
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
}

/// Rewrite manifest.json service.port / health_url / args so the host will
/// launch a restarted service on the new port.
fn update_manifest_port(port: u16) -> bool {
    let path = manifest_path();
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return false,
    };
    let mut v: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let Some(obj) = v.as_object_mut() else { return false };
    let service = obj
        .entry("service")
        .or_insert_with(|| serde_json::json!({}));
    let Some(svc) = service.as_object_mut() else { return false };

    svc.insert("port".to_string(), serde_json::json!(port));
    svc.insert(
        "health_url".to_string(),
        serde_json::json!(format!("http://127.0.0.1:{}/api/health", port)),
    );
    let args = svc
        .entry("args")
        .or_insert_with(|| serde_json::json!(["--serve", "--port", "0"]));
    if let Some(arr) = args.as_array_mut() {
        let mut i = 0;
        let mut found = false;
        while i < arr.len() {
            if arr[i].as_str() == Some("--port") && i + 1 < arr.len() {
                arr[i + 1] = serde_json::json!(port.to_string());
                found = true;
                break;
            }
            i += 1;
        }
        if !found {
            arr.push(serde_json::json!("--port"));
            arr.push(serde_json::json!(port.to_string()));
        }
    }

    match serde_json::to_string_pretty(&v) {
        Ok(s) => fs::write(&path, s).is_ok(),
        Err(_) => false,
    }
}

fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("USERPROFILE") {
            return PathBuf::from(p);
        }
    }
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn scan_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home = home_dir();
    dirs.push(home.join("Desktop"));
    dirs.push(home.join("Downloads"));
    dirs.push(home.join("Documents"));
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            dirs.push(PathBuf::from(appdata).join("Microsoft/Windows/Start Menu/Programs"));
        }
        if let Ok(pd) = std::env::var("ProgramData") {
            dirs.push(PathBuf::from(&pd).join("Microsoft/Windows/Start Menu/Programs"));
            dirs.push(PathBuf::from(&pd).join("../Users/Public/Desktop"));
        }
    }
    dirs
}

/// Extract printable strings from a Windows .lnk file (ASCII + UTF-16LE).
fn extract_lnk_target(path: &Path) -> Option<String> {
    let data = fs::read(path).ok()?;
    if data.len() < 0x4C {
        return None;
    }
    let mut candidates: Vec<String> = Vec::new();

    let mut cur: Vec<u8> = Vec::new();
    for &b in &data {
        if (0x20..0x7F).contains(&b) {
            cur.push(b);
        } else {
            if cur.len() >= 6 {
                candidates.push(String::from_utf8_lossy(&cur).into_owned());
            }
            cur.clear();
        }
    }
    if cur.len() >= 6 {
        candidates.push(String::from_utf8_lossy(&cur).into_owned());
    }

    let mut cur16: Vec<u16> = Vec::new();
    for pair in data.chunks_exact(2) {
        let u = u16::from_le_bytes([pair[0], pair[1]]);
        if (0x20..0x7F).contains(&u) || u >= 0x4E00 {
            cur16.push(u);
        } else {
            if cur16.len() >= 5 {
                candidates.push(String::from_utf16_lossy(&cur16));
            }
            cur16.clear();
        }
    }
    if cur16.len() >= 5 {
        candidates.push(String::from_utf16_lossy(&cur16));
    }

    for c in &candidates {
        let lower = c.to_lowercase();
        if (lower.contains(":\\") || lower.contains("\\users\\")) && lower.contains('.') {
            if lower.ends_with(".exe") || lower.contains(".exe ") || lower.contains(".exe\"") {
                return Some(c.trim().to_string());
            }
        }
    }
    for c in &candidates {
        let lower = c.to_lowercase();
        if (lower.contains(":\\") || lower.contains("\\users\\")) && lower.contains('.') {
            return Some(c.trim().to_string());
        }
    }
    None
}

fn walk_collect(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 5 || out.len() > 12000 {
        return;
    }
    let rd = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with('.') || matches!(name, "node_modules" | "target" | ".git") {
                continue;
            }
            walk_collect(&p, out, depth + 1);
        } else {
            out.push(p);
        }
    }
}

fn build_index() -> Vec<SearchItem> {
    let mut files = Vec::new();
    for d in scan_dirs() {
        walk_collect(&d, &mut files, 0);
    }

    let mut items: Vec<SearchItem> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for p in files {
        let path_s = p.to_string_lossy().to_string();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();

        let (title, target, kind, content) = match ext.as_str() {
            "lnk" => {
                let target = extract_lnk_target(&p).unwrap_or_else(|| path_s.clone());
                (
                    name.trim_end_matches(".lnk").to_string(),
                    target,
                    "app".to_string(),
                    String::new(),
                )
            }
            "exe" => (name.clone(), path_s.clone(), "app".to_string(), String::new()),
            "txt" | "md" | "log" | "ini" | "json" | "csv" => {
                let content = fs::read_to_string(&p).unwrap_or_default();
                if content.len() > 512 * 1024 {
                    continue;
                }
                (name.clone(), path_s.clone(), "text".to_string(), content)
            }
            _ => continue,
        };

        if title.is_empty() || !seen.insert(target.clone()) {
            continue;
        }
        items.push(SearchItem { title, path: target, kind, content });
    }

    items.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    items
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push(c),
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn query_param<'a>(path: &'a str, key: &str) -> Option<String> {
    let q = path.split_once('?')?.1;
    for part in q.split('&') {
        if let Some((k, v)) = part.split_once('=') {
            if k == key {
                return Some(url_decode(v));
            }
        }
    }
    None
}

fn search(items: &[SearchItem], query: &str, limit: usize) -> Vec<SearchItem> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return items.iter().take(limit).cloned().collect();
    }
    let mut scored: Vec<(i32, SearchItem)> = items
        .iter()
        .filter_map(|it| {
            let title = it.title.to_lowercase();
            let path = it.path.to_lowercase();
            // Filename-only mode: never match document body text.
            let score = if title.contains(&q) {
                100
            } else if path.contains(&q) {
                60
            } else {
                return None;
            };
            Some((score, it.clone()))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.title.cmp(&b.1.title)));
    scored.into_iter().take(limit).map(|(_, it)| it).collect()
}

/// Filename/path matches from the full-disk index. Chinese filenames work as
///-is: both the query and paths are UTF-8 and `contains` is Unicode-aware.
fn search_full_paths(paths: &[String], query: &str, limit: usize) -> Vec<SearchItem> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<(i32, &str)> = Vec::new();
    for p in paths {
        if !p.to_lowercase().contains(&q) {
            continue;
        }
        let name = Path::new(p)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let score = if name.to_lowercase().contains(&q) { 90 } else { 45 };
        found.push((score, p.as_str()));
    }
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.len().cmp(&b.1.len()))
            .then_with(|| a.1.cmp(b.1))
    });
    found
        .into_iter()
        .take(limit)
        .map(|(_, p)| SearchItem {
            title: Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(p)
                .to_string(),
            path: p.to_string(),
            kind: "file".to_string(),
            content: String::new(),
        })
        .collect()
}

fn merge_results(app: Vec<SearchItem>, full: Vec<SearchItem>, limit: usize) -> Vec<SearchItem> {
    let mut out = app;
    let mut seen: std::collections::HashSet<String> =
        out.iter().map(|it| it.path.clone()).collect();
    for it in full {
        if out.len() >= limit {
            break;
        }
        if seen.insert(it.path.clone()) {
            out.push(it);
        }
    }
    out.truncate(limit);
    out
}

/// Real bind probe: a port is free if we can bind it right now.
fn port_available(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Pick a random-looking 5-digit port that can be bound right now.
/// Stays below Windows' dynamic client port range (49152+) so random
/// listeners do not collide with short-lived outgoing connections.
fn pick_random_free_port(exclude: u16) -> Option<u16> {
    const MIN: u64 = 20000;
    const MAX: u64 = 49151;
    const SPAN: u64 = MAX - MIN + 1;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seed = nanos ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let start = seed % SPAN;

    for offset in 0..SPAN {
        let p = (MIN + (start + offset) % SPAN) as u16;
        if p == exclude {
            continue;
        }
        if port_available(p) {
            return Some(p);
        }
    }
    None
}

fn bind_with_retry(port: u16, secs: u64) -> Option<TcpListener> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(l) => return Some(l),
            Err(_) => {
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn json_response(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        409 => "Conflict",
        _ => "Not Found",
    };
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nConnection: close\r\n\r\n",
        status,
        reason,
        body.as_bytes().len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn json_body(req: &str) -> serde_json::Value {
    let body_start = req.find("\r\n\r\n").map(|i| i + 4).unwrap_or(0);
    serde_json::from_str(&req[body_start..]).unwrap_or(serde_json::Value::Null)
}

fn handle_client(
    mut stream: TcpStream,
    state: &Arc<Mutex<State>>,
    full: &Arc<Mutex<FullIndex>>,
    docs: &Arc<Mutex<DocIndex>>,
) {
    let mut buf = [0u8; 8192];
    let n = match stream.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return,
    };
    if n == 0 {
        return;
    }
    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
    let first = req.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();

    // Any request wakes the service.
    if let Ok(mut s) = state.lock() {
        s.last_request = Instant::now();
    }

    if method == "OPTIONS" {
        json_response(&mut stream, 200, "{}");
        return;
    }

    if path.starts_with("/api/health") {
        let (port, indexed, dormant, uptime) = {
            let s = state.lock().unwrap();
            (
                s.port,
                s.items.len(),
                s.last_request.elapsed().as_secs() >= DORMANT_AFTER_SECS,
                s.start.elapsed().as_secs(),
            )
        };
        let (full_indexed, full_building, full_dirty) = {
            let g = full.lock().unwrap();
            (g.paths.len(), g.building, g.dirty)
        };
        let body = format!(
            "{{\"status\":\"ok\",\"version\":\"{}\",\"port\":{},\"indexed\":{},\"full_indexed\":{},\"full_building\":{},\"full_dirty\":{},\"dormant\":{},\"uptime_s\":{}}}",
            VERSION, port, indexed, full_indexed, full_building, full_dirty, dormant, uptime
        );
        json_response(&mut stream, 200, &body);
        return;
    }

    if path.starts_with("/api/search") {
        let q = query_param(&path, "q").unwrap_or_default();
        let limit = query_param(&path, "limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(20)
            .min(100);
        let items = {
            let s = state.lock().unwrap();
            let mut g = full.lock().unwrap();
            let mut found = search_full_paths(&g.paths, &q, limit);
            // Drop paths that are definitely gone. Permission errors and
            // offline network paths are left alone to avoid false deletions.
            if !g.building && !q.is_empty() {
                let mut stale: Vec<String> = Vec::new();
                for it in &found {
                    if it.path.starts_with("\\\\") {
                        continue;
                    }
                    if let Err(e) = fs::metadata(&it.path) {
                        if e.kind() == ErrorKind::NotFound {
                            stale.push(it.path.clone());
                        }
                    }
                }
                if !stale.is_empty() {
                    let gone: std::collections::HashSet<&str> =
                        stale.iter().map(|p| p.as_str()).collect();
                    found.retain(|it| !gone.contains(it.path.as_str()));
                    g.paths.retain(|p| !gone.contains(p.as_str()));
                    g.dirty = true;
                }
            }
            let app_hits = search(&s.items, &q, limit);
            let doc_hits = match docs.lock() {
                Ok(g) => g.search(&q, limit),
                Err(_) => Vec::new(),
            };
            let mut merged = merge_results(app_hits, doc_hits, limit);
            merged = merge_results(merged, found, limit);
            merged
        };
        let arr: Vec<String> = items
            .iter()
            .map(|it| {
                format!(
                    "{{\"title\":\"{}\",\"path\":\"{}\",\"kind\":\"{}\",\"content\":\"{}\"}}",
                    json_escape(&it.title),
                    json_escape(&it.path),
                    json_escape(&it.kind),
                    json_escape(&it.content.chars().take(400).collect::<String>())
                )
            })
            .collect();
        let body = format!("{{\"items\":[{}]}}", arr.join(","));
        json_response(&mut stream, 200, &body);
        return;
    }

    if path.starts_with("/api/index/full/status") {
        let (count, building, scanned, elapsed, error, bytes) = {
            let g = full.lock().unwrap();
            (
                g.paths.len(),
                g.building,
                g.scanned,
                g.started.map(|t| t.elapsed().as_secs()).unwrap_or(0),
                g.error.clone(),
                fs::metadata(full_index_path()).map(|m| m.len()).unwrap_or(0),
            )
        };
        let body = format!(
            "{{\"count\":{},\"building\":{},\"scanned\":{},\"elapsed_s\":{},\"bytes\":{},\"error\":\"{}\"}}",
            count, building, scanned, elapsed, bytes, json_escape(&error)
        );
        json_response(&mut stream, 200, &body);
        return;
    }

    if path.starts_with("/api/index/full") {
        let already = {
            let mut g = full.lock().unwrap();
            if g.building { true } else {
                g.building = true;
                g.scanned = 0;
                g.started = Some(Instant::now());
                g.error.clear();
                false
            }
        };
        if already {
            json_response(&mut stream, 409, "{\"error\":\"build already running\"}");
            return;
        }
        let f = Arc::clone(full);
        thread::spawn(move || build_full_index(f));
        json_response(&mut stream, 200, "{\"ok\":true,\"started\":true}");
        return;
    }

    if path.starts_with("/api/index/docs/status") {
        let d = match docs.lock() {
            Ok(g) => g.status(),
            Err(_) => {
                json_response(&mut stream, 500, "{\"error\":\"doc index unavailable\"}");
                return;
            }
        };
        let body = format!(
            "{{\"count\":{},\"building\":{},\"scanned\":{},\"elapsed_s\":{},\"bytes\":{},\"error\":\"{}\"}}",
            d.count, d.building, d.scanned, d.elapsed_s, d.bytes, json_escape(&d.error)
        );
        json_response(&mut stream, 200, &body);
        return;
    }

    if path.starts_with("/api/index/docs") {
        if method != "POST" {
            json_response(&mut stream, 405, "{\"error\":\"use POST\"}");
            return;
        }
        let started = start_build(docs, true);
        if started {
            json_response(&mut stream, 200, "{\"ok\":true,\"started\":true}");
        } else {
            json_response(&mut stream, 409, "{\"error\":\"doc build already running\"}");
        }
        return;
    }

    if path.starts_with("/api/index/rebuild") {
        let items = build_index();
        save_index(&items);
        let count = items.len();
        if let Ok(mut s) = state.lock() {
            s.items = items;
        }
        json_response(&mut stream, 200, &format!("{{\"ok\":true,\"indexed\":{}}}", count));
        return;
    }

    if path.starts_with("/api/port/check") {
        let port = query_param(&path, "port")
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(0);
        if port == 0 {
            json_response(&mut stream, 400, "{\"error\":\"invalid port\"}");
            return;
        }
        let current = state.lock().unwrap().port;
        let self_port = port == current;
        let free = self_port || port_available(port);
        let body = format!(
            "{{\"port\":{},\"free\":{},\"self\":{},\"owner\":null,\"pid\":null}}",
            port, free, self_port
        );
        json_response(&mut stream, 200, &body);
        return;
    }

    if path.starts_with("/api/config/port") {
        let new_port = json_body(&req)
            .get("port")
            .and_then(|p| p.as_u64())
            .and_then(|p| u16::try_from(p).ok());
        let Some(port) = new_port else {
            json_response(&mut stream, 400, "{\"error\":\"invalid port\"}");
            return;
        };
        let current = state.lock().unwrap().port;
        if port != current && !port_available(port) {
            json_response(&mut stream, 409, "{\"error\":\"port in use\"}");
            return;
        }
        if !update_manifest_port(port) {
            json_response(&mut stream, 500, "{\"error\":\"failed to persist manifest\"}");
            return;
        }
        // Confirm on the old socket, then hand over to a fresh instance.
        json_response(&mut stream, 200, &format!("{{\"ok\":true,\"port\":{},\"restart\":true}}", port));

        if let Ok(exe) = std::env::current_exe() {
            let _ = Command::new(&exe)
                .arg("--serve")
                .arg("--port")
                .arg(port.to_string())
                .spawn();
        }
        thread::sleep(Duration::from_millis(250));
        std::process::exit(0);
    }

    if path.starts_with("/api/open") {
        let body = json_body(&req);
        let target = body
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let reveal = body
            .get("reveal")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Only the two verbs the panel actually uses are accepted.
        let verb = body
            .get("verb")
            .and_then(|v| v.as_str())
            .unwrap_or("open");
        let verb = if verb == "openas" { "openas" } else { "open" };
        if target.is_empty() || !Path::new(&target).exists() {
            json_response(&mut stream, 400, "{\"error\":\"path not found\"}");
            return;
        }
        // Launch on a background thread: ShellExecuteW can block for seconds
        // while an app (e.g. WPS) completes its DDE handshake. The HTTP reply
        // must return immediately so the panel never appears frozen.
        let launch_target = target.clone();
        let launch_verb = verb.to_string();
        thread::spawn(move || {
            if reveal {
                let _ = reveal_in_explorer(&launch_target);
            } else if launch_verb == "openas" {
                let _ = Command::new("rundll32.exe")
                    .arg("shell32.dll,OpenAs_RunDLL")
                    .arg(&launch_target)
                    .spawn();
            } else {
                let _ = shell_execute(&launch_target, "open");
            }
        });
        json_response(
            &mut stream,
            200,
            &format!("{{\"ok\":true,\"reveal\":{},\"verb\":\"{}\"}}", reveal, verb),
        );
        return;
    }

    if path.starts_with("/api/wake") {
        if let Ok(mut s) = state.lock() {
            s.last_request = Instant::now();
        }
        json_response(&mut stream, 200, "{\"ok\":true}");
        return;
    }

    json_response(&mut stream, 404, "{\"error\":\"not found\"}");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut port: u16 = manifest_port().unwrap_or(DEFAULT_PORT);
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--port" && i + 1 < args.len() {
            if let Ok(p) = args[i + 1].parse::<u16>() {
                port = p;
            }
            i += 2;
        } else {
            // "--serve" and unknown flags are accepted for manifest compatibility.
            i += 1;
        }
    }
    if port == 0 {
        port = manifest_port().unwrap_or(DEFAULT_PORT);
    }

    // Self-heal: if the manifest port is taken, jump to a random-looking
    // 5-digit free port and persist it into manifest.json. We intentionally
    // keep this same process instead of spawning a replacement: the host has
    // already recorded our PID, while the panel reads the new port from the
    // manifest on next load. A fresh child would leave the host tracking a
    // dead PID.
    if !port_available(port) {
        match pick_random_free_port(port) {
            Some(free) => {
                if update_manifest_port(free) {
                    eprintln!("port {} in use, self-healed to random port {}", port, free);
                    port = free;
                } else {
                    eprintln!(
                        "port {} in use, failed to persist random port {}",
                        port, free
                    );
                }
            }
            None => eprintln!(
                "port {} in use and no random 5-digit port is available",
                port
            ),
        }
    }

    let index = load_index();
    let state = Arc::new(Mutex::new(State {
        items: index.clone(),
        port,
        start: Instant::now(),
        last_request: Instant::now(),
    }));
    let full = Arc::new(Mutex::new(FullIndex {
        paths: load_full_index(),
        building: false,
        dirty: false,
        scanned: 0,
        started: None,
        error: String::new(),
    }));

    let saver = Arc::clone(&full);
    thread::spawn(move || save_dirty_loop(saver));

    let docs = Arc::new(Mutex::new(DocIndex::new()));

    // First launch builds indexes automatically: full-disk filenames first,
    // then body text (fulltext edition). Later launches only refresh.
    let boot_full = Arc::clone(&full);
    let boot_docs = Arc::clone(&docs);
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        let need_full = boot_full
            .lock()
            .map(|g| g.paths.is_empty())
            .unwrap_or(false);
        if need_full {
            if let Ok(mut g) = boot_full.lock() {
                g.building = true;
                g.started = Some(Instant::now());
                g.error.clear();
            }
            build_full_index(Arc::clone(&boot_full));
        } else {
            run_incremental(&boot_full);
        }
        let docs_empty = boot_docs
            .lock()
            .map(|g| g.status().count == 0)
            .unwrap_or(false);
        let _ = start_build(&boot_docs, docs_empty);
    });

    // Build index in the background on first launch if missing.
    if index.is_empty() {
        let st = Arc::clone(&state);
        thread::spawn(move || {
            let items = build_index();
            save_index(&items);
            if let Ok(mut s) = st.lock() {
                s.items = items;
            }
        });
    }

    // Retry briefly to absorb the hand-over gap after a port change.
    let listener = match bind_with_retry(port, 5) {
        Some(l) => l,
        None => {
            eprintln!("failed to bind port {} after retries", port);
            std::process::exit(1);
        }
    };

    for stream in listener.incoming() {
        if let Ok(stream) = stream {
            let st = Arc::clone(&state);
            let fl = Arc::clone(&full);
            let dc = Arc::clone(&docs);
            thread::spawn(move || handle_client(stream, &st, &fl, &dc));
        }
    }
}
