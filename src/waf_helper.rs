use evdev::{Device, InputEventKind, Key};
use log::{error, info, warn};
use std::fs;
use std::cmp::Ordering;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const BIND_ADDR: &str = "127.0.0.1:8322";
const INPUT_DIR: &str = "/dev/input";
const INITCTL: &str = "/sbin/initctl";
const SERVICE: &str = "kindle-button-mapper";
const RELEASES_LATEST_URL: &str =
    "https://github.com/zampierilucas/kindle-button-mapper-rs/releases/latest";
const UPDATE_CACHE_OK_SECS: u64 = 3600;
const UPDATE_CACHE_ERR_SECS: u64 = 300;
const MAX_BODY_BYTES: usize = 65_536;
const MAX_HEADER_COUNT: usize = 64;
const MAX_HEADER_LINE_BYTES: usize = 4096;
const MAX_CONCURRENT_CONNS: usize = 16;

static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);

// (kind, id, label) — kind matches the tab in the WAF action picker and
// selects the script the binding is written against. "auto" routes at press
// time: KOReader when it is up, the native reader otherwise.
const ACTIONS: &[(&str, &str, &str)] = &[
    ("auto", "next_page", "Next page"),
    ("auto", "prev_page", "Previous page"),
    ("auto", "next_page_tap", "Next page (tap)"),
    ("auto", "prev_page_tap", "Previous page (tap)"),
    ("auto", "menu", "Menu / toolbar"),
    ("auto", "brightness 1", "Brightness +1"),
    ("auto", "brightness -1", "Brightness -1"),
    ("auto", "brightness 5", "Brightness +5"),
    ("auto", "brightness -5", "Brightness -5"),
    ("auto", "brightness_toggle", "Toggle frontlight"),
    ("auto", "dark_mode_toggle", "Toggle dark mode"),
    ("auto", "toggle_status_bar", "Toggle status bar"),
    ("kindle", "next_page", "Next page"),
    ("kindle", "prev_page", "Previous page"),
    ("kindle", "next_page_tap", "Next page (tap)"),
    ("kindle", "prev_page_tap", "Previous page (tap)"),
    ("kindle", "home", "Home screen"),
    ("kindle", "back", "Back"),
    ("kindle", "toolbar", "Toggle toolbar"),
    ("kindle", "scroll_down", "Scroll down"),
    ("kindle", "scroll_up", "Scroll up"),
    ("kindle", "toggle_status_bar", "Toggle status bar"),
    ("kindle", "brightness 1", "Brightness +1"),
    ("kindle", "brightness -1", "Brightness -1"),
    ("kindle", "brightness 5", "Brightness +5"),
    ("kindle", "brightness -5", "Brightness -5"),
    ("kindle", "brightness_toggle", "Toggle frontlight"),
    ("kindle", "dark_mode_toggle", "Toggle dark mode"),
    ("kindle", "suspend", "Sleep / screen off"),
    ("koreader", "next_page", "Next page"),
    ("koreader", "prev_page", "Previous page"),
    ("koreader", "brightness 1", "Brightness +1"),
    ("koreader", "brightness -1", "Brightness -1"),
    ("koreader", "brightness 10", "Brightness +10"),
    ("koreader", "brightness -10", "Brightness -10"),
    ("koreader", "brightness_toggle", "Toggle frontlight"),
    ("koreader", "warmth 1", "Warmth +1"),
    ("koreader", "warmth -1", "Warmth -1"),
    ("koreader", "warmth 5", "Warmth +5"),
    ("koreader", "warmth -5", "Warmth -5"),
    ("koreader", "night_mode", "Toggle night mode"),
    ("koreader", "font_up 1", "Font +1"),
    ("koreader", "font_down 1", "Font -1"),
    ("koreader", "menu", "Show menu"),
    ("koreader", "toggle_status_bar", "Toggle status bar"),
    ("koreader", "rotate", "Rotate screen"),
];

static CAPTURE_LOCK: Mutex<()> = Mutex::new(());
static UPDATE_CACHE: Mutex<Option<(Instant, bool, String)>> = Mutex::new(None);

// Clears the capture pause flag on every capture() exit path.
struct PauseGuard;
impl Drop for PauseGuard {
    fn drop(&mut self) {
        crate::pause::end();
    }
}

pub fn run(config_path: String) -> Result<(), String> {
    let listener = TcpListener::bind(BIND_ADDR)
        .map_err(|e| format!("Cannot bind {}: {}", BIND_ADDR, e))?;
    info!("WAF helper listening on {}", BIND_ADDR);

    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                if ACTIVE_CONNS.fetch_add(1, AtomicOrdering::SeqCst) >= MAX_CONCURRENT_CONNS {
                    ACTIVE_CONNS.fetch_sub(1, AtomicOrdering::SeqCst);
                    continue;
                }
                let cfg = config_path.clone();
                std::thread::spawn(move || {
                    struct ConnGuard;
                    impl Drop for ConnGuard {
                        fn drop(&mut self) {
                            ACTIVE_CONNS.fetch_sub(1, AtomicOrdering::SeqCst);
                        }
                    }
                    let _g = ConnGuard;
                    if let Err(e) = handle(s, &cfg) {
                        warn!("Request error: {}", e);
                    }
                });
            }
            Err(e) => warn!("Accept failed: {}", e),
        }
    }
    Ok(())
}

struct ParsedRequest {
    method: String,
    path: String,
    body: String,
    host: Option<String>,
    origin: Option<String>,
    content_type: Option<String>,
    app_header: Option<String>,
}

fn is_allowed_host(host: Option<&str>) -> bool {
    match host {
        None => true,
        Some(h) => {
            let lc = h.trim().to_ascii_lowercase();
            lc.is_empty()
                || lc == "localhost:8322"
                || lc == "127.0.0.1:8322"
                || lc == "localhost"
                || lc == "127.0.0.1"
        }
    }
}

fn is_allowed_origin(origin: Option<&str>) -> bool {
    match origin {
        None => true,
        Some(o) => matches!(o.trim(), "null" | "file://"),
    }
}

fn handle(mut stream: TcpStream, config_path: &str) -> Result<(), String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .ok();

    let req = match read_request(&mut stream) {
        Ok(r) => r,
        Err((status, msg)) => {
            write_response(&mut stream, status, &json_err(&msg), None);
            return Ok(());
        }
    };
    info!("{} {}", req.method, req.path);

    let acao_origin = match req.origin.as_deref().map(str::trim) {
        Some("null") => Some("null"),
        Some("file://") => Some("file://"),
        _ => None,
    };

    if !is_allowed_host(req.host.as_deref()) {
        write_response(&mut stream, 403, &json_err("forbidden host"), None);
        return Ok(());
    }
    if !is_allowed_origin(req.origin.as_deref()) {
        write_response(&mut stream, 403, &json_err("forbidden origin"), None);
        return Ok(());
    }

    let (status, body_text) = route(&req, config_path);
    write_response(&mut stream, status, &body_text, acao_origin);
    Ok(())
}

fn route(req: &ParsedRequest, config_path: &str) -> (u16, String) {
    let method = req.method.as_str();
    let path = req.path.as_str();
    let body = req.body.as_str();
    let (route, query) = split_query(path);

    if method == "OPTIONS" {
        return (204, String::new());
    }

    if method == "POST" {
        let app_ok = req
            .app_header
            .as_deref()
            .map(str::trim)
            == Some("mappermanager");
        if !app_ok {
            return (403, json_err("missing X-Kindle-App header"));
        }
    }

    match (method, route) {
        ("GET", "/") | ("GET", "/health") => (200, json_ok()),
        ("GET", "/status") => (200, status_json(config_path)),
        ("GET", "/update-check") => (200, update_check_json(&query)),
        ("GET", "/koreader/status") => (200, koreader_status_json()),
        ("GET", "/logs") => (200, logs_text()),
        ("GET", "/diagnostics") => (200, diagnostics_json(config_path)),
        ("POST", "/report") => handle_report(req, config_path),
        ("GET", "/config") => match fs::read_to_string(config_path) {
            Ok(s) => (200, s),
            Err(_) => (200, String::new()),
        },
        ("POST", "/config") => match fs::write(config_path, body) {
            Ok(_) => (200, json_ok()),
            Err(e) => (500, json_err(&format!("write failed: {}", e))),
        },
        ("GET", "/devices") => (200, devices_json()),
        ("GET", "/resolve") => resolve(&query),
        ("GET", "/actions") => (200, actions_json()),
        ("GET", "/layouts") => (200, layouts_json()),
        ("GET", "/capture") => capture(&query, config_path),
        ("GET", "/record-gesture") => record_gesture(&query),
        ("POST", "/reload") => reload_daemon(),
        ("POST", "/stop") => stop_daemon(),
        ("POST", "/start") => start_daemon(),
        ("POST", "/quit") => {
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                let _ = Command::new("lipc-set-prop")
                    .args([
                        "com.lab126.appmgrd",
                        "stop",
                        "app://com.lzampier.mappermanager",
                    ])
                    .status();
                std::process::exit(0);
            });
            (200, json_ok())
        }
        ("POST", "/exit-app") => {
            let _ = Command::new("lipc-set-prop")
                .args([
                    "com.lab126.appmgrd",
                    "start",
                    "app://com.lab126.booklet.home",
                ])
                .status();
            (200, json_ok())
        }
        _ => (404, json_err("not found")),
    }
}

// ---- request parsing ----

fn read_bounded_line(reader: &mut BufReader<TcpStream>, max_bytes: usize) -> Result<String, (u16, String)> {
    let mut buf = Vec::new();
    let mut limited = reader.take((max_bytes + 1) as u64);
    limited
        .read_until(b'\n', &mut buf)
        .map_err(|e| (400, format!("read error: {}", e)))?;
    if buf.len() > max_bytes {
        return Err((431, "header line too large".to_string()));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn read_request(stream: &mut TcpStream) -> Result<ParsedRequest, (u16, String)> {
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|e| (500, e.to_string()))?,
    );
    let line = read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES)?;

    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 2 {
        return Err((400, "bad request line".to_string()));
    }
    let method = parts[0].to_string();
    let path = parts[1].to_string();

    let mut content_length = 0usize;
    let mut host = None;
    let mut origin = None;
    let mut content_type = None;
    let mut app_header = None;
    let mut header_count = 0usize;

    loop {
        let h = read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES)?;
        if h == "\r\n" || h == "\n" || h.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > MAX_HEADER_COUNT {
            return Err((431, "too many headers".to_string()));
        }
        if let Some((k, v)) = h.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            match key.as_str() {
                "content-length" => {
                    content_length = val
                        .parse::<usize>()
                        .map_err(|_| (400, "invalid Content-Length".to_string()))?;
                    if content_length > MAX_BODY_BYTES {
                        return Err((413, "request body too large".to_string()));
                    }
                }
                "host" => host = Some(val),
                "origin" => origin = Some(val),
                "content-type" => content_type = Some(val),
                "x-kindle-app" => app_header = Some(val),
                _ => {}
            }
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader
            .read_exact(&mut body)
            .map_err(|e| (400, format!("read body: {}", e)))?;
    }
    let body = String::from_utf8_lossy(&body).into_owned();
    Ok(ParsedRequest {
        method,
        path,
        body,
        host,
        origin,
        content_type,
        app_header,
    })
}

fn write_response(stream: &mut TcpStream, status: u16, body: &str, acao_origin: Option<&str>) {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let cors = match acao_origin {
        Some(origin) => format!(
            "Access-Control-Allow-Origin: {}\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, X-Kindle-App\r\n",
            origin
        ),
        None => String::new(),
    };
    let resp = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n{}",
        status,
        reason,
        body.len(),
        cors,
        body
    );
    let _ = stream.write_all(resp.as_bytes());
}

fn split_query(path: &str) -> (&str, std::collections::HashMap<String, String>) {
    let mut map = std::collections::HashMap::new();
    let (route, q) = match path.find('?') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (path, ""),
    };
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let mut it = pair.splitn(2, '=');
        let k = url_decode(it.next().unwrap_or(""));
        let v = url_decode(it.next().unwrap_or(""));
        map.insert(k, v);
    }
    (route, map)
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---- handlers ----

type Node = (String, String, String, usize);

fn sort_nodes(nodes: &mut [Node]) {
    nodes.sort_by(|a, b| {
        let (left, right) = (crate::input::bare_addr(&a.2), crate::input::bare_addr(&b.2));
        left.cmp(&right)
            .then_with(|| if left.is_empty() { Ordering::Equal } else { b.3.cmp(&a.3) })
            .then_with(|| a.0.cmp(&b.0))
    });
}

fn devices_json() -> String {
    let mut entries = Vec::new();
    if let Ok(dir) = fs::read_dir(INPUT_DIR) {
        for entry in dir.flatten() {
            let path = entry.path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            if !name.starts_with("event") {
                continue;
            }
            let (dev_name, dev_uniq, keys) = Device::open(&path)
                .ok()
                .map(|d| {
                    let n = d.name().unwrap_or("").to_string();
                    let u = d.unique_name().unwrap_or("").to_string();
                    (n, u, crate::input::mappable_keys(d.supported_keys(), false))
                })
                .unwrap_or_default();
            if dev_name.starts_with("kindle-button-mapper") {
                continue;
            }
            entries.push((path.display().to_string(), dev_name, dev_uniq, keys));
        }
    }
    sort_nodes(&mut entries);
    let items: Vec<String> = entries
        .iter()
        .map(|(p, n, u, _)| format!("{{\"path\":\"{}\",\"name\":\"{}\",\"uniq\":\"{}\"}}", esc(p), esc(n), esc(u)))
        .collect();
    format!("{{\"ok\":true,\"devices\":[{}]}}", items.join(","))
}

fn resolve(query: &std::collections::HashMap<String, String>) -> (u16, String) {
    match resolve_handler(query).node_paths() {
        Ok(paths) if paths.is_empty() => (200, json_err("Device not connected")),
        Ok(paths) => (
            200,
            format!(
                "{{\"ok\":true,\"paths\":[{paths}]}}",
                paths = paths
                    .iter()
                    .map(|path| format!("\"{path}\"", path = esc(&path.display().to_string())))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        ),
        Err(e) => (200, json_err(&e)),
    }
}

fn resolve_handler(
    query: &std::collections::HashMap<String, String>,
) -> crate::input::InputHandler {
    let param = |key: &str| query.get(key).filter(|value| !value.is_empty()).cloned();
    crate::input::InputHandler::new(param("name"), param("uniq"), false, false)
}

fn actions_json() -> String {
    let items: Vec<String> = ACTIONS
        .iter()
        .map(|(kind, id, label)| {
            format!(
                "{{\"kind\":\"{}\",\"id\":\"{}\",\"label\":\"{}\"}}",
                esc(kind),
                esc(id),
                esc(label)
            )
        })
        .collect();
    format!("{{\"ok\":true,\"actions\":[{}]}}", items.join(","))
}

const XKB_RULES_LST: &str = "/usr/share/X11/xkb/rules/evdev.lst";

fn layouts_json() -> String {
    let content = fs::read_to_string(XKB_RULES_LST).unwrap_or_default();
    let mut in_section = false;
    let mut items: Vec<String> = Vec::new();
    for line in content.lines() {
        let header = line.trim();
        if header.starts_with('!') {
            in_section = header == "! layout";
            continue;
        }
        if !in_section || header.is_empty() {
            continue;
        }
        let mut parts = header.splitn(2, char::is_whitespace);
        let code = parts.next().unwrap_or("").trim();
        let name = parts.next().unwrap_or("").trim();
        if code.is_empty() {
            continue;
        }
        items.push(format!("{{\"code\":\"{}\",\"name\":\"{}\"}}", esc(code), esc(name)));
    }
    format!("{{\"ok\":true,\"layouts\":[{}]}}", items.join(","))
}

fn status_json(config_path: &str) -> String {
    let (running, pid) = daemon_status();
    format!(
        "{{\"ok\":true,\"running\":{},\"pid\":{},\"config\":\"{}\",\"version\":\"{}\",\"build\":\"{}\"}}",
        running,
        pid,
        esc(config_path),
        env!("CARGO_PKG_VERSION"),
        env!("BUILD_SHA")
    )
}

fn parse_semver(version: &str) -> Option<Vec<u32>> {
    let s = version.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next().unwrap_or("").trim();
    if core.is_empty() {
        return None;
    }
    let mut nums = Vec::new();
    for part in core.split('.') {
        nums.push(part.parse::<u32>().ok()?);
    }
    Some(nums)
}

fn is_newer_version(latest: &str, current: &str) -> bool {
    let (Some(mut lv), Some(mut cv)) = (parse_semver(latest), parse_semver(current)) else {
        return false;
    };
    let width = lv.len().max(cv.len());
    lv.resize(width, 0);
    cv.resize(width, 0);
    lv > cv
}

fn extract_tag_from_headers(headers: &str) -> Option<(String, String)> {
    const MARKER: &str = "/releases/tag/";
    for line in headers.lines() {
        if let Some((name, rest)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("location") {
                let url = rest.trim();
                if let Some(idx) = url.find(MARKER) {
                    let after = &url[idx + MARKER.len()..];
                    let tag = after
                        .split(['?', '#'])
                        .next()
                        .unwrap_or("")
                        .trim_matches('/');
                    if !tag.is_empty() {
                        return Some((tag.to_string(), url.to_string()));
                    }
                }
            }
        }
    }
    None
}

fn update_check_json(query: &std::collections::HashMap<String, String>) -> String {
    let force = query
        .get("force")
        .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);

    if !force {
        if let Ok(guard) = UPDATE_CACHE.lock() {
            if let Some((checked_at, ok, ref cached)) = *guard {
                let ttl = if ok {
                    Duration::from_secs(UPDATE_CACHE_OK_SECS)
                } else {
                    Duration::from_secs(UPDATE_CACHE_ERR_SECS)
                };
                if checked_at.elapsed() < ttl {
                    return cached.clone();
                }
            }
        }
    }

    let current = env!("CARGO_PKG_VERSION");
    let (ok, json) = match Command::new("curl")
        .args([
            "-sS",
            "-I",
            "--connect-timeout",
            "5",
            "--max-time",
            "8",
            RELEASES_LATEST_URL,
        ])
        .output()
    {
        Ok(out) if out.status.success() => {
            let headers = String::from_utf8_lossy(&out.stdout);
            if let Some((tag, url)) = extract_tag_from_headers(&headers) {
                let latest = tag.trim_start_matches(['v', 'V']);
                let update_available = is_newer_version(latest, current);
                (
                    true,
                    format!(
                        "{{\"ok\":true,\"current\":\"{}\",\"latest\":\"{}\",\"update_available\":{},\"url\":\"{}\"}}",
                        esc(current),
                        esc(latest),
                        update_available,
                        esc(&url)
                    ),
                )
            } else {
                (
                    false,
                    format!(
                        "{{\"ok\":false,\"current\":\"{}\",\"update_available\":false,\"error\":\"no release tag found\"}}",
                        esc(current)
                    ),
                )
            }
        }
        Ok(out) => (
            false,
            format!(
                "{{\"ok\":false,\"current\":\"{}\",\"update_available\":false,\"error\":\"offline (curl {})\"}}",
                esc(current),
                out.status.code().unwrap_or(-1)
            ),
        ),
        Err(e) => (
            false,
            format!(
                "{{\"ok\":false,\"current\":\"{}\",\"update_available\":false,\"error\":\"{}\"}}",
                esc(current),
                esc(&e.to_string())
            ),
        ),
    };

    if let Ok(mut guard) = UPDATE_CACHE.lock() {
        *guard = Some((Instant::now(), ok, json.clone()));
    }
    json
}

const KOREADER_SETTINGS_PATH: &str = "/mnt/us/koreader/settings.reader.lua";

const KOPLUGIN_EVENTSERVER_PATH: &str =
    "/mnt/us/koreader/plugins/hidpassthrough.koplugin/eventserver.lua";

fn koreader_status_json() -> String {
    let autostart = fs::read_to_string(KOREADER_SETTINGS_PATH)
        .map(|s| httpinspector_autostart_enabled(&s))
        .unwrap_or(false);
    let plugin = std::path::Path::new(KOPLUGIN_EVENTSERVER_PATH).exists();
    format!(
        "{{\"ok\":true,\"autostart\":{},\"plugin\":{}}}",
        autostart, plugin
    )
}

fn httpinspector_autostart_enabled(lua: &str) -> bool {
    lua.split_once("[\"httpinspector\"]")
        .and_then(|(_, rest)| rest.split_once('}'))
        .is_some_and(|(table, _)| table.contains("[\"autostart\"] = true"))
}

fn logs_text() -> String {
    const LOG_PATH: &str = "/var/log/kindle-button-mapper.log";
    match fs::read_to_string(LOG_PATH) {
        Ok(s) => {
            let lines: Vec<&str> = s.lines().collect();
            let start = lines.len().saturating_sub(200);
            lines[start..].join("\n")
        }
        Err(e) => format!("cannot read {}: {}", LOG_PATH, e),
    }
}

fn diagnostics_json(config_path: &str) -> String {
    let diag = crate::diagnostics::collect(config_path, true);
    let meta = crate::diagnostics::system_meta();
    format!(
        "{{\"ok\":true,\"model\":\"{}\",\"firmware\":\"{}\",\"version\":\"{}\",\"diagnostics\":\"{}\"}}",
        esc(&meta.model),
        esc(&meta.firmware),
        esc(&meta.version),
        esc(&diag)
    )
}

fn handle_report(req: &ParsedRequest, config_path: &str) -> (u16, String) {
    let ct = req
        .content_type
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    if !ct.starts_with("application/json") {
        return (415, json_err("Content-Type must be application/json"));
    }
    if req.body.len() > 8192 {
        return (413, json_err("report request body too large"));
    }
    let map = match crate::report::parse_json_object(&req.body) {
        Ok(m) => m,
        Err(e) => return (400, json_err(&format!("invalid JSON: {}", e))),
    };
    let category = match map.get("category") {
        Some(crate::report::JsonVal::Str(s)) => s.as_str(),
        None => "mapping",
        _ => return (400, json_err("invalid category field")),
    };
    let summary = match map.get("summary") {
        Some(crate::report::JsonVal::Str(s)) => s.as_str(),
        None => "",
        _ => return (400, json_err("invalid summary field")),
    };
    let upload = matches!(map.get("upload"), Some(crate::report::JsonVal::Bool(true)));
    (
        200,
        crate::report::submit_report(config_path, category, summary, upload),
    )
}

fn record_gesture(query: &std::collections::HashMap<String, String>) -> (u16, String) {
    let lock = match CAPTURE_LOCK.try_lock() {
        Ok(g) => g,
        Err(_) => return (200, json_err("capture already running")),
    };
    let paths = match query.get("device") {
        Some(p) if !p.is_empty() => p.clone(),
        _ => return (200, json_err("missing device param")),
    };
    let timeout_ms: u64 = query
        .get("timeout")
        .and_then(|s| s.parse().ok())
        .unwrap_or(10000)
        .min(20000);

    let _pause = PauseGuard;
    let _ = crate::pause::begin();
    std::thread::sleep(Duration::from_millis(300));

    let mut nodes = match open_nodes(&paths) {
        Ok(nodes) => nodes,
        Err(e) => {
            drop(lock);
            return (200, json_err(&e));
        }
    };

    let ranges: Vec<_> = nodes.iter().map(crate::stick_ranges).collect();

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut strokes: Vec<crate::gesture::Stroke> = nodes
        .iter()
        .map(|_| crate::gesture::Stroke::default())
        .collect();

    while Instant::now() < deadline {
        let events = match fetch_all(&mut nodes) {
            Ok(events) if events.is_empty() => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Ok(events) => events,
            Err(e) => {
                drop(lock);
                return (200, json_err(&format!("read: {}", e)));
            }
        };
        for (node, ev) in events {
            match ev.kind() {
                InputEventKind::Synchronization(_) => strokes[node].sync(),
                InputEventKind::Key(k) if k.code() == 330 => {
                    if ev.value() == 1 {
                        strokes[node].press();
                    } else if let Some(path) = strokes[node].release() {
                        if crate::gesture::travel(&path) >= 10.0 {
                            let pts = crate::gesture::normalize(&path);
                            drop(lock);
                            return (
                                200,
                                format!(
                                    "{{\"ok\":true,\"points\":\"{}\"}}",
                                    crate::gesture::to_string(&pts)
                                ),
                            );
                        }
                    }
                }
                InputEventKind::AbsAxis(axis) => {
                    let code = axis.0;
                    if code == 0 || code == 53 {
                        strokes[node]
                            .axis(true, crate::stick_percent(&ranges[node], code, ev.value()));
                    } else if code == 1 || code == 54 {
                        strokes[node]
                            .axis(false, crate::stick_percent(&ranges[node], code, ev.value()));
                    }
                }
                _ => {}
            }
        }
    }
    drop(lock);
    (200, json_err("timeout"))
}

fn capture(query: &std::collections::HashMap<String, String>, config_path: &str) -> (u16, String) {
    let lock = match CAPTURE_LOCK.try_lock() {
        Ok(g) => g,
        Err(_) => return (200, json_err("capture already running")),
    };
    let paths = match query.get("device") {
        Some(p) if !p.is_empty() => p.clone(),
        _ => return (200, json_err("missing device param")),
    };
    // Capped to stay within the pause-flag freshness window.
    let timeout_ms: u64 = query
        .get("timeout")
        .and_then(|s| s.parse().ok())
        .unwrap_or(8000)
        .min(15000);

    // Make the daemon drop its grab, then let its workers ungrab before reading.
    let _pause = PauseGuard;
    let _ = crate::pause::begin();
    std::thread::sleep(Duration::from_millis(300));

    let mut nodes = match open_nodes(&paths) {
        Ok(nodes) => nodes,
        Err(e) => return (200, json_err(&e)),
    };
    let ranges: Vec<_> = nodes.iter().map(crate::stick_ranges).collect();
    let contacts: Vec<bool> = nodes.iter().map(crate::input::reports_contacts).collect();
    let mut touching = vec![false; nodes.len()];
    let deadzone = crate::config::Config::load(config_path).map_or(50, |c| c.stick_deadzone);

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        let events = match fetch_all(&mut nodes) {
            Ok(events) if events.is_empty() => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            Ok(events) => events,
            Err(e) => {
                drop(lock);
                return (200, json_err(&format!("read: {}", e)));
            }
        };
        for (node, ev) in events {
            match ev.kind() {
                InputEventKind::Key(Key::BTN_TOUCH) if contacts[node] => {
                    touching[node] = ev.value() != 0;
                }
                InputEventKind::Key(k) if contacts[node] && (touching[node] || is_tool(k)) => {}
                InputEventKind::Key(k) => {
                    if ev.value() != 1 {
                        continue;
                    }
                    drop(lock);
                    return (
                        200,
                        format!("{{\"ok\":true,\"kind\":\"key\",\"code\":{}}}", k.code()),
                    );
                }
                InputEventKind::AbsAxis(axis) => {
                    let code = axis.0;
                    let kind = match code {
                        16 | 17 => "dpad",
                        9 | 10 => "trigger",
                        0 | 1 | 3 | 4 => "stick",
                        _ => continue,
                    };
                    let v = if kind == "stick" {
                        crate::stick_percent(&ranges[node], code, ev.value())
                    } else {
                        ev.value()
                    };
                    let idle = if kind == "stick" { v.abs() < deadzone } else { v == 0 };
                    if idle {
                        continue;
                    }
                    drop(lock);
                    return (
                        200,
                        format!(
                            "{{\"ok\":true,\"kind\":\"{}\",\"code\":{},\"value\":{}}}",
                            kind, code, v
                        ),
                    );
                }
                _ => {}
            }
        }
    }
    drop(lock);
    (200, json_err("timeout"))
}

fn is_tool(key: Key) -> bool {
    matches!(
        key,
        Key::BTN_TOOL_PEN
            | Key::BTN_TOOL_RUBBER
            | Key::BTN_TOOL_BRUSH
            | Key::BTN_TOOL_PENCIL
            | Key::BTN_TOOL_AIRBRUSH
            | Key::BTN_TOOL_FINGER
            | Key::BTN_TOOL_MOUSE
            | Key::BTN_TOOL_LENS
            | Key::BTN_TOOL_QUINTTAP
            | Key::BTN_TOOL_DOUBLETAP
            | Key::BTN_TOOL_TRIPLETAP
            | Key::BTN_TOOL_QUADTAP
    )
}

fn is_valid_input_event_path(path: &str) -> bool {
    match path.strip_prefix("/dev/input/event") {
        Some(num) => !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

// Non-blocking so the deadline check actually fires when the device
// is idle. Without this the read parks forever, holding CAPTURE_LOCK.
fn open_nodes(paths: &str) -> Result<Vec<Device>, String> {
    use std::os::unix::io::AsRawFd;
    let nodes: Vec<Device> = paths
        .split(',')
        .filter(|p| is_valid_input_event_path(p))
        .filter_map(|path| {
            Device::open(path)
                .inspect_err(|e| warn!("Capture skips {path}: {e}"))
                .ok()
        })
        .inspect(|device| crate::set_nonblocking(device.as_raw_fd()))
        .collect();
    (!nodes.is_empty())
        .then_some(nodes)
        .ok_or_else(|| format!("cannot open {paths}"))
}

fn fetch_all(nodes: &mut [Device]) -> std::io::Result<Vec<(usize, evdev::InputEvent)>> {
    nodes
        .iter_mut()
        .enumerate()
        .try_fold(Vec::new(), |mut events, (node, device)| {
            match device.fetch_events() {
                Ok(fetched) => events.extend(fetched.map(|event| (node, event))),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            Ok(events)
        })
}

// The daemon runs as an upstart service, which — unlike the old SysV init
// script — writes no pidfile. Ask upstart directly instead of stat-ing a
// pidfile that never gets created.
fn daemon_status() -> (bool, u32) {
    let output = match Command::new(INITCTL).args(["status", SERVICE]).output() {
        Ok(o) => o,
        Err(_) => return (false, 0),
    };
    let text = String::from_utf8_lossy(&output.stdout);
    // e.g. "kindle-button-mapper start/running, process 1234"
    let running = text.contains("start/running");
    if !running {
        return (false, 0);
    }
    let pid = text
        .rsplit("process ")
        .next()
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
    (true, pid)
}

fn run_initctl(action: &str) -> (u16, String) {
    match Command::new(INITCTL).args([action, SERVICE]).status() {
        Ok(s) if s.success() => (200, json_ok()),
        Ok(s) => (
            500,
            json_err(&format!("{} exited with {}", action, s.code().unwrap_or(-1))),
        ),
        Err(e) => {
            error!("initctl {}: {}", action, e);
            (500, json_err(&format!("initctl: {}", e)))
        }
    }
}

/// SIGHUP rather than a restart: restarting drops the uinput keyboard, and
/// anything holding that node open (KOReader) sees its input device vanish and
/// rebuilds its UI, throwing the user out of the menu they were editing from.
/// Falls back to a restart for a daemon too old to handle the signal.
fn reload_daemon() -> (u16, String) {
    let (running, pid) = daemon_status();
    if running && pid > 0 {
        let target = Pid::from_raw(pid as i32);
        match kill(target, Signal::SIGHUP) {
            Ok(()) => {
                info!("Asked the daemon to reload its config in place");
                return (200, json_ok());
            }
            Err(e) => warn!("SIGHUP to {} failed: {}, restarting instead", pid, e),
        }
    }
    restart_daemon()
}

fn restart_daemon() -> (u16, String) {
    run_initctl("restart")
}

fn stop_daemon() -> (u16, String) {
    run_initctl("stop")
}

fn start_daemon() -> (u16, String) {
    run_initctl("start")
}

// ---- JSON helpers ----

fn json_ok() -> String {
    "{\"ok\":true}".to_string()
}

fn json_err(msg: &str) -> String {
    format!("{{\"ok\":false,\"error\":\"{}\"}}", esc(msg))
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        is_allowed_host, is_allowed_origin, is_valid_input_event_path, resolve_handler, sort_nodes,
        split_query,
    };
    use crate::input::InputHandler;

    #[test]
    fn enforces_host_origin_and_event_path_allowlists() {
        assert!(is_allowed_host(Some("localhost:8322")));
        assert!(is_allowed_host(Some("127.0.0.1:8322")));
        assert!(!is_allowed_host(Some("evil.example:8322")));

        assert!(is_allowed_origin(None));
        assert!(is_allowed_origin(Some("null")));
        assert!(!is_allowed_origin(Some("https://evil.example")));

        assert!(is_valid_input_event_path("/dev/input/event0"));
        assert!(is_valid_input_event_path("/dev/input/event12"));
        assert!(!is_valid_input_event_path("/dev/input/../mem"));
        assert!(!is_valid_input_event_path("/etc/passwd"));
        assert!(!is_valid_input_event_path("/dev/input/event"));
    }

    #[test]
    fn resolve_reads_a_section_the_way_mapper_manager_sends_it() {
        // resolveDevicePath's query, encoded by encodeURIComponent.
        let resolved = |url| resolve_handler(&split_query(url).1);

        assert_eq!(
            resolved("/resolve?name=F3%20Touchscreen&uniq=EB%3A80%3A03%3A88%3A70%3A8B"),
            InputHandler::new(
                Some("F3 Touchscreen".to_string()),
                Some("EB:80:03:88:70:8B".to_string()),
                false,
                false,
            )
        );
        // An unset field is no identity at all, so node_paths refuses it
        // rather than listing every node.
        assert_eq!(
            resolved("/resolve?name=&uniq="),
            InputHandler::new(None, None, false, false)
        );
    }

    #[test]
    fn a_stick_that_centres_off_zero_still_names_both_directions() {
        let ranges = std::collections::HashMap::from([(0u16, (128, 127))]);
        assert_eq!(crate::stick_percent(&ranges, 0, 0), -100);
        assert_eq!(crate::stick_percent(&ranges, 0, 255), 100);
        assert_eq!(crate::stick_percent(&ranges, 0, 128), 0);
    }

    fn node(path: &str, name: &str, uniq: &str, keys: usize) -> super::Node {
        (path.into(), name.into(), uniq.into(), keys)
    }

    #[test]
    fn nodes_of_one_address_lead_with_the_keys_the_rest_keep_path_order() {
        let mut nodes = vec![
            node("/dev/input/event3", "Smart 1-P Consumer Control", "E0:F6:B5:BC:1C:7F/P", 20),
            node("/dev/input/event1", "goodix-ts", "", 4),
            node("/dev/input/event4", "Smart 1-P Keyboard", "e0:f6:b5:bc:1c:7f", 120),
            node("/dev/input/event0", "bd71828-pwrkey", "", 1),
        ];
        sort_nodes(&mut nodes);
        let paths: Vec<&str> = nodes.iter().map(|n| n.0.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/dev/input/event0",
                "/dev/input/event1",
                "/dev/input/event4",
                "/dev/input/event3"
            ]
        );
    }

    #[test]
    fn semver_comparison_handles_tags_and_dev_suffixes() {
        assert!(super::is_newer_version("v1.9.0", "1.8.2"));
        assert!(super::is_newer_version("1.8.3", "1.8.2-9f56eb4"));
        assert!(!super::is_newer_version("v1.8.2", "1.8.2-9f56eb4"));
        assert!(!super::is_newer_version("v1.8.1", "1.8.2"));
        assert!(super::is_newer_version("v2.0", "1.8.2"));
        assert!(!super::is_newer_version("bad", "1.8.2"));
    }

    #[test]
    fn extract_tag_reads_github_redirect_location() {
        let headers = "HTTP/2 302 \r\nLocation: https://github.com/zampierilucas/kindle-button-mapper-rs/releases/tag/v1.9.0\r\n";
        let (tag, url) = super::extract_tag_from_headers(headers).expect("tag found");
        assert_eq!(tag, "v1.9.0");
        assert_eq!(
            url,
            "https://github.com/zampierilucas/kindle-button-mapper-rs/releases/tag/v1.9.0"
        );
        assert!(super::extract_tag_from_headers("HTTP/2 200\r\n").is_none());
    }
}
