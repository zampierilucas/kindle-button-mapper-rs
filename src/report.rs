use crate::diagnostics;
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

pub const DEFAULT_ENDPOINT: &str = "https://kindle-reports.lzampier.com/v1/report";
pub const LOCAL_REPORT_PATH: &str = "/mnt/us/mapper-report.txt";

const MAPPER_LOG_PATH: &str = "/var/log/kindle-button-mapper.log";
const WAF_LOG_PATH: &str = "/var/log/kindle-button-mapper-waf.log";
const HID_LOG_PATH: &str = "/var/log/hid_passthrough.log";
const MAX_LOG_BYTES: usize = 20_000;
const MAX_EXTRA_LOG_BYTES: usize = 10_000;

const VALID_CATEGORIES: &[&str] = &["mapping", "no-input", "crash", "connect", "pairing", "other"];

pub fn endpoint() -> String {
    env::var("KINDLE_REPORT_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ENDPOINT.to_string())
}

/// Strip ANSI escape codes, control bytes, and mask 16-char Kindle serials.
pub fn scrub_text(input: &str) -> String {
    let mut no_ansi = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        let b = bytes[i];
        if b < 0x20 && b != b'\n' && b != b'\t' && b != b'\r' {
            i += 1;
            continue;
        }
        if b == 0x7f {
            i += 1;
            continue;
        }
        // Safe UTF-8 pass-through for ASCII; handle multibyte via char iteration below.
        if b < 0x80 {
            no_ansi.push(b as char);
            i += 1;
        } else {
            let rest = &input[i..];
            if let Some(ch) = rest.chars().next() {
                no_ansi.push(ch);
                i += ch.len_utf8();
            } else {
                i += 1;
            }
        }
    }
    mask_inline_serials(&no_ansi)
}

fn is_crockford_b32(b: u8) -> bool {
    matches!(b, b'0'..=b'9' | b'A'..=b'H' | b'J'..=b'N' | b'P'..=b'X')
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn mask_inline_serials(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        let prev_ok = i == 0 || !is_word_byte(b[i - 1]);
        let next_ok = i + 16 == b.len() || (i + 16 < b.len() && !is_word_byte(b[i + 16]));
        if prev_ok && i + 16 <= b.len() && next_ok {
            let g_match = b[i] == b'G'
                && b[i + 1] == b'0'
                && b[i + 2..i + 16].iter().all(|&c| is_crockford_b32(c));
            let b_match = b[i] == b'B'
                && b[i + 1] == b'0'
                && b[i + 2..i + 16].iter().all(|&c| is_hex(c));
            if g_match || b_match {
                out.push_str(&s[i..i + 6]);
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
    let tmp = format!("{}.tmp", path);
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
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

/// Minimal flat JSON field extractors for our own request & relay response objects.
pub fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{}\"", key);
    let mut idx = 0;
    while let Some(pos) = json[idx..].find(&needle) {
        let after_key = idx + pos + needle.len();
        let rest = json[after_key..].trim_start();
        if let Some(after_colon) = rest.strip_prefix(':') {
            let val = after_colon.trim_start();
            if let Some(quoted) = val.strip_prefix('"') {
                let mut out = String::new();
                let mut chars = quoted.chars();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => return Some(out),
                        '\\' => match chars.next() {
                            Some('"') => out.push('"'),
                            Some('\\') => out.push('\\'),
                            Some('/') => out.push('/'),
                            Some('n') => out.push('\n'),
                            Some('r') => out.push('\r'),
                            Some('t') => out.push('\t'),
                            Some(other) => out.push(other),
                            None => break,
                        },
                        other => out.push(other),
                    }
                }
            }
        }
        idx = after_key;
    }
    None
}

pub fn extract_json_bool(json: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{}\"", key);
    let mut idx = 0;
    while let Some(pos) = json[idx..].find(&needle) {
        let after_key = idx + pos + needle.len();
        let rest = json[after_key..].trim_start();
        if let Some(after_colon) = rest.strip_prefix(':') {
            let val = after_colon.trim_start();
            if val.starts_with("true") {
                return Some(true);
            }
            if val.starts_with("false") {
                return Some(false);
            }
        }
        idx = after_key;
    }
    None
}

pub fn extract_json_u64(json: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{}\"", key);
    let mut idx = 0;
    while let Some(pos) = json[idx..].find(&needle) {
        let after_key = idx + pos + needle.len();
        let rest = json[after_key..].trim_start();
        if let Some(after_colon) = rest.strip_prefix(':') {
            let val = after_colon.trim_start();
            let digits: String = val.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<u64>() {
                return Some(n);
            }
        }
        idx = after_key;
    }
    None
}

fn post_with_curl(payload_json: &str, url: &str) -> Result<(u16, String), String> {
    let tmp = format!("/tmp/kbm-report-{}.json", std::process::id());
    fs::write(&tmp, payload_json).map_err(|e| format!("write temp payload: {}", e))?;

    let output = Command::new("curl")
        .args([
            "-sS",
            "--connect-timeout",
            "10",
            "--max-time",
            "20",
            "-H",
            "Content-Type: application/json",
            "-X",
            "POST",
            "--data-binary",
            &format!("@{}", tmp),
            "-w",
            "\n%{http_code}",
            url,
        ])
        .output();

    let _ = fs::remove_file(&tmp);

    let out = match output {
        Ok(o) => o,
        Err(e) => return Err(format!("Could not run curl: {}", e)),
    };

    if !out.status.success() {
        let code = out.status.code().unwrap_or(-1);
        return Err(match code {
            6 | 7 => "No internet connection (is Airplane Mode on?)".to_string(),
            28 => "Upload timed out (check WiFi)".to_string(),
            35 | 51 | 60 => format!("HTTPS error (curl {})", code),
            _ => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                if stderr.is_empty() {
                    format!("Upload failed (curl {})", code)
                } else {
                    stderr.chars().take(160).collect()
                }
            }
        });
    }

    let raw = String::from_utf8_lossy(&out.stdout).into_owned();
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
        Ok((status, body))
            if (status == 200 || status == 201) && extract_json_bool(&body, "ok") == Some(true) =>
        {
            let issue_num = extract_json_u64(&body, "issue_number")
                .map(|n| n.to_string())
                .unwrap_or_else(|| "null".to_string());
            let issue_url = extract_json_string(&body, "url")
                .map(|u| format!("\"{}\"", esc_json(&u)))
                .unwrap_or_else(|| "null".to_string());
            let duplicate = extract_json_bool(&body, "duplicate").unwrap_or(false);
            format!(
                "{{\"ok\":true,\"uploaded\":true,\"issue_number\":{},\"url\":{},\"duplicate\":{},\"saved_path\":{}}}",
                issue_num, issue_url, duplicate, saved_path_json
            )
        }
        Ok((status, body)) => {
            let err = extract_json_string(&body, "error")
                .unwrap_or_else(|| format!("Relay returned HTTP {}", status));
            format!(
                "{{\"ok\":false,\"uploaded\":false,\"error\":\"{}\",\"saved_path\":{}}}",
                esc_json(&err),
                saved_path_json
            )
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
    use super::{
        extract_json_bool, extract_json_string, extract_json_u64, scrub_text, submit_report_to,
    };

    #[test]
    fn scrubs_ansi_and_inline_serials() {
        let raw = "\x1b[31mERR\x1b[0m serial G001PX123456789A and B0170123456789AB";
        let out = scrub_text(raw);
        assert_eq!(out, "ERR serial G001PX********** and B01701**********");
    }

    #[test]
    fn parses_flat_json_fields() {
        let j = r#"{"ok":true,"issue_number":42,"url":"https://github.com/a/b/issues/42","duplicate":false}"#;
        assert_eq!(extract_json_bool(j, "ok"), Some(true));
        assert_eq!(extract_json_bool(j, "duplicate"), Some(false));
        assert_eq!(extract_json_u64(j, "issue_number"), Some(42));
        assert_eq!(
            extract_json_string(j, "url").as_deref(),
            Some("https://github.com/a/b/issues/42")
        );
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
        assert_eq!(extract_json_bool(&resp, "ok"), Some(true));
        assert_eq!(extract_json_bool(&resp, "uploaded"), Some(false));
        let content = std::fs::read_to_string(&tmp).expect("report file written");
        assert!(content.contains("D-pad left doesn't fire"));
        assert!(content.contains("Kindle Button Mapper diagnostics"));
        let _ = std::fs::remove_file(&tmp);
    }
}
