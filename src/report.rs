use crate::diagnostics;
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub const DEFAULT_ENDPOINT: &str = "https://kindle-reports.lzampier.com/v1/report";
pub const LOCAL_REPORT_PATH: &str = "/mnt/us/mapper-report.txt";

const MAPPER_LOG_PATH: &str = "/var/log/kindle-button-mapper.log";
const WAF_LOG_PATH: &str = "/var/log/kindle-button-mapper-waf.log";
const HID_LOG_PATH: &str = "/var/log/hid_passthrough.log";
const MAX_LOG_BYTES: usize = 20_000;
const MAX_EXTRA_LOG_BYTES: usize = 10_000;
const MAX_CURL_RESPONSE_BYTES: usize = 65_536;

const ALLOWED_ISSUE_URL_PREFIX: &str =
    "https://github.com/zampierilucas/kindle-button-mapper-rs/issues/";

const VALID_CATEGORIES: &[&str] = &["mapping", "no-input", "crash", "connect", "pairing", "other"];

static REPORT_LOCK: Mutex<()> = Mutex::new(());
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn endpoint() -> String {
    env::var("KINDLE_REPORT_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ENDPOINT.to_string())
}

pub fn validate_issue_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix(ALLOWED_ISSUE_URL_PREFIX)?;
    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
        Some(url.to_string())
    } else {
        None
    }
}

/// Strip ANSI CSI/OSC escapes, C0/C1/BiDi controls, serials, MACs, BLE IRK addr,
/// PINs, emails, IPs, URL credentials, tokens, and custom executed commands.
pub fn scrub_text(input: &str) -> String {
    let mut cleaned = strip_ansi_and_controls(input);
    cleaned = scrub_hci_and_custom_lines(&cleaned);
    cleaned = mask_labeled_patterns(&cleaned);
    cleaned = mask_inline_serials(&cleaned);
    cleaned = mask_mac_addresses(&cleaned);
    cleaned = mask_tokens_and_urls(&cleaned);
    cleaned = mask_emails(&cleaned);
    cleaned = mask_ipv4(&cleaned);
    cleaned
}

fn strip_ansi_and_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            if bytes[i + 1] == b'[' {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b']' {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        i += ch.len_utf8();
        let cp = ch as u32;
        if (cp < 0x20 && ch != '\n' && ch != '\t' && ch != '\r')
            || cp == 0x7f
            || (0x80..=0x9f).contains(&cp)
            || matches!(cp, 0x200e | 0x200f | 0x202a..=0x202e | 0x2066..=0x2069)
        {
            continue;
        }
        out.push(ch);
    }
    out
}

fn scrub_hci_and_custom_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let lower = line.to_ascii_lowercase();
        if (lower.contains("bumble.hci") && lower.contains("debug"))
            || lower.contains("hci_le_long_term_key")
            || lower.contains("link key")
            || lower.contains("<<< hci")
            || lower.contains(">>> hci")
        {
            out.push_str("[REDACTED_HCI_DEBUG_LINE]");
            continue;
        }
        // Redact Device powered on: <public_address> (BLE IRK derivation source)
        if let Some(pos) = lower.find("device powered on:") {
            let prefix_end = pos + "device powered on:".len();
            out.push_str(&line[..prefix_end]);
            out.push_str(" [REDACTED_BT_ADDR]");
            continue;
        }
        // Redact custom shell commands logged by mapper execution
        if let Some(marker) = ["executing command:", "executing:", "-> command "]
            .iter()
            .find_map(|m| lower.find(m).map(|p| (p, m.len())))
        {
            let rest = line[marker.0 + marker.1..].trim_start();
            if !rest.starts_with("/mnt/us/kindle-button-mapper/scripts/") {
                out.push_str(&line[..marker.0 + marker.1]);
                out.push_str(" [REDACTED_CUSTOM_CMD]");
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn mask_labeled_patterns(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let b = input.as_bytes();
    while i < b.len() {
        let lower_rest = input[i..].to_ascii_lowercase();
        // Labeled Kindle serials (usid, dsn, serialno, serial, pcbsn)
        let serial_labels = [
            "androidboot.serialno",
            "serial (usid)",
            "serialno",
            "serial",
            "usid",
            "dsn",
            "pcbsn",
        ];
        let mut matched = false;
        let prev_ok = i == 0 || !is_word_byte(b[i - 1]);
        if prev_ok {
            for lbl in serial_labels {
                if lower_rest.starts_with(lbl) {
                    let mut j = i + lbl.len();
                    while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                        j += 1;
                    }
                    if j < b.len() && (b[j] == b':' || b[j] == b'=') {
                        j += 1;
                        while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                            j += 1;
                        }
                        let val_start = j;
                        while j < b.len() && b[j].is_ascii_alphanumeric() {
                            j += 1;
                        }
                        let val_len = j - val_start;
                        if (12..=20).contains(&val_len) {
                            out.push_str(&input[i..val_start]);
                            out.push_str(&input[val_start..val_start + 6].to_ascii_uppercase());
                            out.push_str("**********");
                            i = j;
                            matched = true;
                            break;
                        }
                    }
                }
            }
        }
        if matched {
            continue;
        }

        // Key-value secrets (ssid, psk, passphrase, token, api_key, password, secret, cookie)
        let secret_labels = [
            "authorization",
            "set-cookie",
            "cookie",
            "passphrase",
            "wifi_password",
            "wifi_pass",
            "wpa_psk",
            "password",
            "passwd",
            "api_key",
            "api-key",
            "access_token",
            "auth_token",
            "bot_token",
            "secret",
            "token",
            "ssid",
            "psk",
        ];
        if prev_ok {
            for lbl in secret_labels {
                if lower_rest.starts_with(lbl) {
                    let mut j = i + lbl.len();
                    while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                        j += 1;
                    }
                    if j < b.len() && (b[j] == b':' || b[j] == b'=') {
                        j += 1;
                        while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                            j += 1;
                        }
                        let val_start = j;
                        if lbl == "cookie" || lbl == "set-cookie" || lbl == "authorization" {
                            while j < b.len() && b[j] != b'\n' && b[j] != b'\r' {
                                j += 1;
                            }
                        } else if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
                            let q = b[j];
                            j += 1;
                            while j < b.len() && b[j] != q && b[j] != b'\n' {
                                j += 1;
                            }
                            if j < b.len() && b[j] == q {
                                j += 1;
                            }
                        } else {
                            while j < b.len() && !b[j].is_ascii_whitespace() {
                                j += 1;
                            }
                        }
                        if j > val_start {
                            out.push_str(&input[i..val_start]);
                            out.push_str("[REDACTED]");
                            i = j;
                            matched = true;
                            break;
                        }
                    }
                }
            }
        }
        if matched {
            continue;
        }

        // Pairing PINs
        let pin_labels = ["display pin", "confirm number", "pairing pin", "pin"];
        if prev_ok {
            for lbl in pin_labels {
                if lower_rest.starts_with(lbl) {
                    let mut j = i + lbl.len();
                    while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                        j += 1;
                    }
                    if j < b.len() && (b[j] == b':' || b[j] == b'=') {
                        j += 1;
                        while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                            j += 1;
                        }
                        let val_start = j;
                        while j < b.len() && b[j].is_ascii_digit() {
                            j += 1;
                        }
                        if (4..=8).contains(&(j - val_start)) {
                            out.push_str(&input[i..val_start]);
                            out.push_str("[REDACTED_PIN]");
                            i = j;
                            matched = true;
                            break;
                        }
                    }
                }
            }
        }
        if matched {
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_b32_upper(b: u8) -> bool {
    let u = b.to_ascii_uppercase();
    matches!(u, b'0'..=b'9' | b'A'..=b'H' | b'J'..=b'N' | b'P'..=b'Z')
}

fn mask_inline_serials(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        let prev_ok = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        let next_ok = i + 16 == b.len() || (i + 16 < b.len() && !b[i + 16].is_ascii_alphanumeric());
        if prev_ok && i + 16 <= b.len() && next_ok {
            let c0 = b[i].to_ascii_uppercase();
            let c1 = b[i + 1].to_ascii_uppercase();
            let prefix_ok = (c0 == b'G' && matches!(c1, b'0' | b'8' | b'9' | b'N'))
                || (c0 == b'B' && c1 == b'0')
                || (c0 == b'9' && c1 == b'0');
            if prefix_ok && b[i + 2..i + 16].iter().all(|&c| is_b32_upper(c)) {
                out.push_str(&s[i..i + 6].to_ascii_uppercase());
                out.push_str("**********");
                i += 16;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn mask_mac_addresses(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        let prev_ok = i == 0 || !b[i - 1].is_ascii_hexdigit();
        let next_ok = i + 17 == b.len() || (i + 17 < b.len() && !b[i + 17].is_ascii_hexdigit());
        if prev_ok && i + 17 <= b.len() && next_ok {
            let is_mac = b[i].is_ascii_hexdigit()
                && b[i + 1].is_ascii_hexdigit()
                && b[i + 2] == b':'
                && b[i + 3].is_ascii_hexdigit()
                && b[i + 4].is_ascii_hexdigit()
                && b[i + 5] == b':'
                && b[i + 6].is_ascii_hexdigit()
                && b[i + 7].is_ascii_hexdigit()
                && b[i + 8] == b':'
                && b[i + 9].is_ascii_hexdigit()
                && b[i + 10].is_ascii_hexdigit()
                && b[i + 11] == b':'
                && b[i + 12].is_ascii_hexdigit()
                && b[i + 13].is_ascii_hexdigit()
                && b[i + 14] == b':'
                && b[i + 15].is_ascii_hexdigit()
                && b[i + 16].is_ascii_hexdigit();
            if is_mac {
                out.push_str(&s[i..i + 8].to_ascii_uppercase());
                out.push_str(":**:**:**");
                i += 17;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn mask_tokens_and_urls(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        // GitHub tokens: ghp_, gho_, ghu_, ghs_, ghr_, github_pat_
        let prev_ok = i == 0 || !is_word_byte(b[i - 1]);
        if prev_ok {
            let rest = &s[i..];
            let tok_prefix = ["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_"]
                .iter()
                .find(|p| rest.starts_with(**p));
            if let Some(p) = tok_prefix {
                let mut j = i + p.len();
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                if j - (i + p.len()) >= 20 {
                    out.push_str("[REDACTED_TOKEN]");
                    i = j;
                    continue;
                }
            }
        }
        // URL credentials: http(s)://user:pass@
        let lower_rest = s[i..].to_ascii_lowercase();
        if lower_rest.starts_with("http://") || lower_rest.starts_with("https://") {
            let scheme_len = if lower_rest.starts_with("https://") { 8 } else { 7 };
            let mut j = i + scheme_len;
            let mut colon_seen = false;
            let mut at_pos = None;
            while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'/' {
                if b[j] == b':' {
                    colon_seen = true;
                } else if b[j] == b'@' {
                    if colon_seen {
                        at_pos = Some(j);
                    }
                    break;
                }
                j += 1;
            }
            if let Some(at) = at_pos {
                out.push_str(&s[i..i + scheme_len]);
                out.push_str("[REDACTED]@");
                i = at + 1;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn mask_emails(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        let ch = s[i..].chars().next().unwrap();
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '%' | '+' | '-') {
            let start = i;
            let mut j = i;
            while j < b.len()
                && (b[j].is_ascii_alphanumeric() || matches!(b[j], b'.' | b'_' | b'%' | b'+' | b'-'))
            {
                j += 1;
            }
            if j > start && j < b.len() && b[j] == b'@' {
                let dom_start = j + 1;
                let mut k = dom_start;
                let mut dot_pos = None;
                while k < b.len()
                    && (b[k].is_ascii_alphanumeric() || b[k] == b'.' || b[k] == b'-')
                {
                    if b[k] == b'.' {
                        dot_pos = Some(k);
                    }
                    k += 1;
                }
                if let Some(dp) = dot_pos {
                    if dp > dom_start && k - dp >= 3 {
                        out.push_str("[REDACTED_EMAIL]");
                        i = k;
                        continue;
                    }
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn mask_ipv4(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        let prev_ok = i == 0
            || (!b[i - 1].is_ascii_digit()
                && b[i - 1] != b'.'
                && b[i - 1] != b'v'
                && b[i - 1] != b'V');
        if prev_ok && b[i].is_ascii_digit() {
            let mut j = i;
            let mut octets = 0;
            let mut valid = true;
            while octets < 4 {
                let seg_start = j;
                while j < b.len() && b[j].is_ascii_digit() && j - seg_start < 4 {
                    j += 1;
                }
                if j == seg_start || j - seg_start > 3 {
                    valid = false;
                    break;
                }
                let val: u16 = s[seg_start..j].parse().unwrap_or(999);
                if val > 255 {
                    valid = false;
                    break;
                }
                octets += 1;
                if octets < 4 {
                    if j < b.len() && b[j] == b'.' {
                        j += 1;
                    } else {
                        valid = false;
                        break;
                    }
                }
            }
            let next_ok = j == b.len() || (!b[j].is_ascii_digit() && b[j] != b'.');
            if valid && octets == 4 && next_ok {
                let ip = &s[i..j];
                if ip != "127.0.0.1" && ip != "0.0.0.0" {
                    out.push_str("[REDACTED_IP]");
                    i = j;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn tail_file(path: &str, max_bytes: usize) -> String {
    let data = match fs::read(path) {
        Ok(d) => d,
        Err(_) => return String::new(),
    };
    let start = data.len().saturating_sub(max_bytes);
    let mut text = String::from_utf8_lossy(&data[start..]).into_owned();
    if start > 0 {
        if let Some(nl) = text.find('\n') {
            text = text[nl + 1..].to_string();
        }
    }
    scrub_text(text.trim())
}

fn collect_extra_logs() -> String {
    let half = MAX_EXTRA_LOG_BYTES / 2;
    let mut parts = Vec::new();
    let waf = tail_file(WAF_LOG_PATH, half);
    if !waf.is_empty() {
        parts.push(format!("--- {} ---\n{}", WAF_LOG_PATH, waf));
    }
    let hid = tail_file(HID_LOG_PATH, half);
    if !hid.is_empty() {
        parts.push(format!("--- {} ---\n{}", HID_LOG_PATH, hid));
    }
    parts.join("\n\n")
}

fn esc_json(s: &str) -> String {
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

pub fn save_local_report(text: &str, path: &str) -> Result<String, String> {
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = format!("{}.{}.{}.tmp", path, std::process::id(), seq);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    if let Err(e) = file.write_all(text.as_bytes()) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    drop(file);
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(path.to_string())
}

fn format_local_report(
    meta: &diagnostics::SystemMeta,
    category: &str,
    summary: &str,
    diag: &str,
    logs: &str,
    extra: &str,
) -> String {
    let mut out = String::new();
    out.push_str("Kindle Button Mapper — Diagnostic Report\n");
    out.push_str(&format!("Model   : {}\n", meta.model));
    out.push_str(&format!("Firmware: {}\n", meta.firmware));
    out.push_str(&format!("Version : {}\n", meta.version));
    out.push_str(&format!("Category: {}\n", category));
    if !summary.is_empty() {
        out.push_str(&format!("Note    : {}\n", summary));
    }
    out.push_str("\n================ DIAGNOSTICS ================\n");
    out.push_str(diag);
    if !logs.is_empty() {
        out.push_str("\n\n================ MAPPER LOG ================\n");
        out.push_str(logs);
    }
    if !extra.is_empty() {
        out.push_str("\n\n============= WAF / HID LOGS =============\n");
        out.push_str(extra);
    }
    out.push('\n');
    out
}

// ---- Minimal strict RFC 8259 JSON parser (top-level object) ----

#[derive(Debug, Clone, PartialEq)]
pub enum JsonVal {
    Str(String),
    Bool(bool),
    Num(u64),
    Null,
    Other,
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("expected string".into());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err("unescaped control byte in string".into());
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos).ok_or("unterminated escape")?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if self.pos + 4 > self.bytes.len() {
                            return Err("short \\u escape".into());
                        }
                        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                            .map_err(|_| "bad utf8 in \\u")?;
                        let code =
                            u16::from_str_radix(hex, 16).map_err(|_| "bad hex in \\u")?;
                        self.pos += 4;
                        if let Some(ch) = char::from_u32(code as u32) {
                            out.push(ch);
                        }
                    }
                    _ => return Err("invalid escape".into()),
                }
            } else {
                let rest = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| "invalid utf8")?;
                let ch = rest.chars().next().ok_or("eof")?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated string".into())
    }

    fn skip_nested(&mut self, depth: usize) -> Result<(), String> {
        if depth > 16 {
            return Err("nesting too deep".into());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_ws();
                    let _ = self.parse_string()?;
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return Err("expected ':'".into());
                    }
                    self.pos += 1;
                    let _ = self.parse_value(depth + 1)?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("expected ',' or '}'".into()),
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    let _ = self.parse_value(depth + 1)?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("expected ',' or ']'".into()),
                    }
                }
            }
            _ => Err("expected container".into()),
        }
    }

    fn check_delim(&self) -> bool {
        match self.peek() {
            None => true,
            Some(b) => matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b',' | b'}' | b']'),
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonVal, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => Ok(JsonVal::Str(self.parse_string()?)),
            Some(b't') if self.bytes[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                if !self.check_delim() {
                    return Err("invalid literal".into());
                }
                Ok(JsonVal::Bool(true))
            }
            Some(b'f') if self.bytes[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                if !self.check_delim() {
                    return Err("invalid literal".into());
                }
                Ok(JsonVal::Bool(false))
            }
            Some(b'n') if self.bytes[self.pos..].starts_with(b"null") => {
                self.pos += 4;
                if !self.check_delim() {
                    return Err("invalid literal".into());
                }
                Ok(JsonVal::Null)
            }
            Some(b'{') | Some(b'[') => {
                self.skip_nested(depth)?;
                Ok(JsonVal::Other)
            }
            Some(b) if b == b'-' || b.is_ascii_digit() => {
                let start = self.pos;
                if self.peek() == Some(b'-') {
                    self.pos += 1;
                }
                while self.pos < self.bytes.len()
                    && matches!(
                        self.bytes[self.pos],
                        b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
                    )
                {
                    self.pos += 1;
                }
                if !self.check_delim() {
                    return Err("invalid number".into());
                }
                let raw = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| "bad number")?;
                match raw.parse::<u64>() {
                    Ok(n) => Ok(JsonVal::Num(n)),
                    Err(_) => Ok(JsonVal::Other),
                }
            }
            _ => Err("unexpected token".into()),
        }
    }
}

pub fn parse_json_object(s: &str) -> Result<HashMap<String, JsonVal>, String> {
    let mut p = JsonParser::new(s);
    p.skip_ws();
    if p.peek() != Some(b'{') {
        return Err("JSON body must be an object".into());
    }
    p.pos += 1;
    let mut map = HashMap::new();
    p.skip_ws();
    if p.peek() == Some(b'}') {
        p.pos += 1;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return Err("trailing characters".into());
        }
        return Ok(map);
    }
    loop {
        p.skip_ws();
        let key = p.parse_string()?;
        p.skip_ws();
        if p.peek() != Some(b':') {
            return Err("expected ':'".into());
        }
        p.pos += 1;
        let val = p.parse_value(1)?;
        map.insert(key, val);
        p.skip_ws();
        match p.peek() {
            Some(b',') => p.pos += 1,
            Some(b'}') => {
                p.pos += 1;
                break;
            }
            _ => return Err("expected ',' or '}'".into()),
        }
    }
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err("trailing characters".into());
    }
    Ok(map)
}

fn post_with_curl(payload_json: &str, url: &str) -> Result<(u16, String), String> {
    if !url.starts_with("https://") {
        return Err("Report endpoint must use HTTPS".to_string());
    }

    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--proto",
            "=https",
            "--connect-timeout",
            "10",
            "--max-time",
            "20",
            "--max-filesize",
            &MAX_CURL_RESPONSE_BYTES.to_string(),
            "-H",
            "Content-Type: application/json",
            "-X",
            "POST",
            "--data-binary",
            "@-",
            "-w",
            "\n%{http_code}",
            "--",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not run curl: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload_json.as_bytes());
    }

    let mut stdout_buf = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let _ = stdout
            .take((MAX_CURL_RESPONSE_BYTES + 128) as u64)
            .read_to_end(&mut stdout_buf);
    }
    let mut stderr_buf = Vec::new();
    if let Some(stderr) = child.stderr.take() {
        let _ = stderr.take(4096).read_to_end(&mut stderr_buf);
    }

    let status_exit = child
        .wait()
        .map_err(|e| format!("Could not wait for curl: {}", e))?;

    if !status_exit.success() {
        let code = status_exit.code().unwrap_or(-1);
        return Err(match code {
            6 | 7 => "No internet connection (is Airplane Mode on?)".to_string(),
            28 => "Upload timed out (check WiFi)".to_string(),
            35 | 51 | 60 => format!("HTTPS error (curl {})", code),
            _ => {
                let stderr = scrub_text(String::from_utf8_lossy(&stderr_buf).trim());
                if stderr.is_empty() {
                    format!("Upload failed (curl {})", code)
                } else {
                    stderr.chars().take(160).collect()
                }
            }
        });
    }

    let raw = String::from_utf8_lossy(&stdout_buf).into_owned();
    let (body, code_str) = match raw.rfind('\n') {
        Some(idx) => (&raw[..idx], raw[idx + 1..].trim()),
        None => ("", raw.trim()),
    };
    let status: u16 = code_str
        .parse()
        .map_err(|_| "Unexpected response from report relay".to_string())?;
    Ok((status, body.to_string()))
}

pub fn submit_report(config_path: &str, category: &str, summary: &str, upload: bool) -> String {
    submit_report_to(config_path, category, summary, upload, LOCAL_REPORT_PATH, &endpoint())
}

pub fn submit_report_to(
    config_path: &str,
    category: &str,
    summary: &str,
    upload: bool,
    local_path: &str,
    url: &str,
) -> String {
    let _guard = match REPORT_LOCK.try_lock() {
        Ok(g) => g,
        Err(_) => {
            return "{\"ok\":false,\"uploaded\":false,\"error\":\"A report is already in progress\"}"
                .to_string()
        }
    };

    let cat_lower = category.trim().to_ascii_lowercase();
    let cat = if VALID_CATEGORIES.contains(&cat_lower.as_str()) {
        cat_lower
    } else {
        "other".to_string()
    };

    let clean_summary: String = scrub_text(summary)
        .replace(['\r', '\n'], " ")
        .trim()
        .chars()
        .take(300)
        .collect();

    let meta = diagnostics::system_meta();
    let diag = scrub_text(&diagnostics::collect(config_path, true));
    let logs = tail_file(MAPPER_LOG_PATH, MAX_LOG_BYTES);
    let extra = collect_extra_logs();

    let local_text = format_local_report(&meta, &cat, &clean_summary, &diag, &logs, &extra);
    let saved = save_local_report(&local_text, local_path);
    let saved_path_json = match &saved {
        Ok(p) => format!("\"{}\"", esc_json(p)),
        Err(_) => "null".to_string(),
    };

    if !upload {
        return match saved {
            Ok(p) => format!(
                "{{\"ok\":true,\"uploaded\":false,\"saved_path\":\"{}\"}}",
                esc_json(&p)
            ),
            Err(e) => format!(
                "{{\"ok\":false,\"uploaded\":false,\"error\":\"Could not save report: {}\"}}",
                esc_json(&e)
            ),
        };
    }

    let payload = format!(
        "{{\"project\":\"mapper\",\"version\":\"{}\",\"category\":\"{}\",\"summary\":\"{}\",\"model\":\"{}\",\"firmware\":\"{}\",\"diagnostics\":\"{}\",\"logs\":\"{}\",\"extra_logs\":\"{}\"}}",
        esc_json(&meta.version),
        esc_json(&cat),
        esc_json(&clean_summary),
        esc_json(&meta.model),
        esc_json(&meta.firmware),
        esc_json(&diag),
        esc_json(&logs),
        esc_json(&extra),
    );

    match post_with_curl(&payload, url) {
        Ok((status, body)) => {
            let parsed = parse_json_object(&body).ok();
            let is_ok = parsed
                .as_ref()
                .and_then(|m| m.get("ok"))
                .is_some_and(|v| matches!(v, JsonVal::Bool(true)));
            if (status == 200 || status == 201) && is_ok {
                let map = parsed.unwrap();
                let issue_num = match map.get("issue_number") {
                    Some(JsonVal::Num(n)) => n.to_string(),
                    _ => "null".to_string(),
                };
                let issue_url = match map.get("url") {
                    Some(JsonVal::Str(u)) => match validate_issue_url(u) {
                        Some(valid) => format!("\"{}\"", esc_json(&valid)),
                        None => "null".to_string(),
                    },
                    _ => "null".to_string(),
                };
                let duplicate = matches!(map.get("duplicate"), Some(JsonVal::Bool(true)));
                format!(
                    "{{\"ok\":true,\"uploaded\":true,\"issue_number\":{},\"url\":{},\"duplicate\":{},\"saved_path\":{}}}",
                    issue_num, issue_url, duplicate, saved_path_json
                )
            } else {
                let err = parsed
                    .and_then(|m| match m.get("error") {
                        Some(JsonVal::Str(e)) => Some(scrub_text(e).chars().take(200).collect()),
                        _ => None,
                    })
                    .unwrap_or_else(|| format!("Relay returned HTTP {}", status));
                format!(
                    "{{\"ok\":false,\"uploaded\":false,\"error\":\"{}\",\"saved_path\":{}}}",
                    esc_json(&err),
                    saved_path_json
                )
            }
        }
        Err(err) => format!(
            "{{\"ok\":false,\"uploaded\":false,\"error\":\"{}\",\"saved_path\":{}}}",
            esc_json(&err),
            saved_path_json
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_json_object, scrub_text, submit_report_to, validate_issue_url, JsonVal};

    #[test]
    fn scrubs_serials_macs_ble_irk_ips_tokens_and_custom_cmds() {
        let raw = "\x1b[31mERR\x1b[0m \x1b]0;t\x1b\\ \u{202e}x\n\
serial (usid) : G001PX12345678YZ\n\
androidboot.serialno=g892ap123456789z\n\
Device powered on: AA:BB:CC:11:22:33/P\n\
peer 98:b9:ea:01:67:68 ip 192.168.1.42 fw 5.16.2.1.1 loop 127.0.0.1\n\
user@example.com ssid=\"HomeNet\" psk=secretpass ghp_abcdefghijklmnopqrstuvwxyz123456\n\
https://alice:hunter2@ha.local/api\n\
Executing command: /mnt/us/custom/notify.sh secret";
        let out = scrub_text(raw);
        for bad in [
            "12345678YZ",
            "123456789z",
            "11:22:33",
            "01:67:68",
            "192.168.1.42",
            "user@example.com",
            "HomeNet",
            "secretpass",
            "ghp_",
            "hunter2",
            "notify.sh",
            "\x1b",
            "\u{202e}",
        ] {
            assert!(!out.contains(bad), "leaked {} in {}", bad, out);
        }
        assert!(out.contains("G001PX**********"));
        assert!(out.contains("G892AP**********"));
        assert!(out.contains("98:B9:EA:**:**:**"));
        assert!(out.contains("Device powered on: [REDACTED_BT_ADDR]"));
        assert!(out.contains("5.16.2.1.1"));
        assert!(out.contains("127.0.0.1"));
    }

    #[test]
    fn json_parser_rejects_spoofed_escaped_keys_nested_shadowing_and_malformed_json() {
        let spoof = r#"{"x\"upload":true,"upload":false,"meta":{"ok":true},"ok":false}"#;
        let m = parse_json_object(spoof).expect("valid json");
        assert_eq!(m.get("upload"), Some(&JsonVal::Bool(false)));
        assert_eq!(m.get("ok"), Some(&JsonVal::Bool(false)));

        let uni = r#"{"summary":"a\u003cb","issue_number":42}"#;
        let m2 = parse_json_object(uni).expect("valid unicode escape");
        assert_eq!(m2.get("summary"), Some(&JsonVal::Str("a<b".into())));
        assert_eq!(m2.get("issue_number"), Some(&JsonVal::Num(42)));

        assert!(parse_json_object(r#"{"ok":true_ish}"#).is_err());
        assert!(parse_json_object("not json").is_err());
    }

    #[test]
    fn validates_github_issue_url_allowlist() {
        assert!(validate_issue_url(
            "https://github.com/zampierilucas/kindle-button-mapper-rs/issues/112"
        )
        .is_some());
        assert!(validate_issue_url("https://evil.example/phish").is_none());
        assert!(validate_issue_url(
            "https://github.com/zampierilucas/kindle-button-mapper-rs/issues/112?x=1"
        )
        .is_none());
    }

    #[test]
    fn save_only_writes_local_report_file() {
        let tmp = format!("/tmp/kbm-test-report-{}.txt", std::process::id());
        let resp = submit_report_to(
            "config.ini",
            "mapping",
            "D-pad left doesn't fire",
            false,
            &tmp,
            "https://example.invalid/v1/report",
        );
        let parsed = parse_json_object(&resp).expect("valid response json");
        assert_eq!(parsed.get("ok"), Some(&JsonVal::Bool(true)));
        assert_eq!(parsed.get("uploaded"), Some(&JsonVal::Bool(false)));
        let content = std::fs::read_to_string(&tmp).expect("report file written");
        assert!(content.contains("D-pad left doesn't fire"));
        assert!(content.contains("Kindle Button Mapper diagnostics"));
        let _ = std::fs::remove_file(&tmp);
    }
}
