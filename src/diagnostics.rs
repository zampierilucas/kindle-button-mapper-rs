use evdev::Device;
use std::fs;
use std::path::Path;
use std::process::Command;

const USID_PATH: &str = "/proc/usid";
const VERSION_TXT_PATH: &str = "/etc/version.txt";
const KERNEL_RELEASE_PATH: &str = "/proc/sys/kernel/osrelease";
const UPTIME_PATH: &str = "/proc/uptime";
const INPUT_DIR: &str = "/dev/input";
const MAPPER_LOG_PATH: &str = "/var/log/kindle-button-mapper.log";
const WAF_LOG_PATH: &str = "/var/log/kindle-button-mapper-waf.log";
const KOREADER_SETTINGS_PATH: &str = "/mnt/us/koreader/settings.reader.lua";
const KOPLUGIN_EVENTSERVER_PATH: &str =
    "/mnt/us/koreader/plugins/hidpassthrough.koplugin/eventserver.lua";

pub struct SystemMeta {
    pub model: String,
    pub firmware: String,
    pub version: String,
}

pub fn mask_serial(serial: &str) -> String {
    let trimmed = serial.trim();
    if trimmed.is_empty() {
        return "<unreadable>".to_string();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 6 {
        return trimmed.to_string();
    }
    let head: String = chars[..6].iter().collect();
    let stars = "*".repeat(chars.len() - 6);
    format!("{}{}", head, stars)
}

fn read_trimmed(path: &str) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

pub fn system_meta() -> SystemMeta {
    let serial = read_trimmed(USID_PATH).unwrap_or_default();
    let prefix: String = serial.chars().take(6).collect();
    let model = if prefix.chars().count() == 6 {
        format!("Kindle ({})", prefix)
    } else {
        "Kindle".to_string()
    };
    let firmware = read_trimmed(VERSION_TXT_PATH)
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown".to_string());
    let version = format!("{}-{}", env!("CARGO_PKG_VERSION"), env!("BUILD_SHA"));
    SystemMeta {
        model,
        firmware,
        version,
    }
}

fn cmd_output(prog: &str, args: &[&str]) -> String {
    match Command::new(prog).args(args).output() {
        Ok(out) => {
            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
            if !out.stderr.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            let trimmed = combined.trim().to_string();
            if trimmed.is_empty() {
                "<none>".to_string()
            } else {
                trimmed
            }
        }
        Err(e) => format!("<{}>", e.kind()),
    }
}

fn tail_lines(path: &str, n: usize) -> String {
    match fs::read_to_string(path) {
        Ok(s) => {
            let lines: Vec<&str> = s.lines().collect();
            let start = lines.len().saturating_sub(n);
            let joined = lines[start..].join("\n");
            if joined.trim().is_empty() {
                "<empty>".to_string()
            } else {
                joined
            }
        }
        Err(_) => "<no log file>".to_string(),
    }
}

fn kv(out: &mut String, key: &str, val: &str) {
    out.push_str(&format!("{:<22}: {}\n", key, val));
}

fn hdr(out: &mut String, title: &str) {
    out.push_str(&format!("\n===== {} =====\n", title));
}

fn is_safe_builtin_action(val: &str) -> bool {
    let t = val.trim();
    if t.is_empty() {
        return true;
    }
    if t.starts_with("/mnt/us/kindle-button-mapper/scripts/")
        && !t.contains(';')
        && !t.contains('|')
        && !t.contains('&')
        && !t.contains('`')
        && !t.contains("$(")
    {
        return true;
    }
    // Plain key names, numbers, booleans, layouts, repeat specs, gesture coordinates
    !t.contains('/') && !t.contains("://") && !t.contains(' ') && !t.contains('\t')
}

/// Redact custom user shell commands (on_connect/on_disconnect/custom actions)
/// in config.ini so webhook URLs, API tokens, or private scripts never leak.
pub fn sanitize_config(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut section = String::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed[1..trimmed.len() - 1].to_ascii_lowercase();
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key_lc = k.trim().to_ascii_lowercase();
            let val = v.trim();
            let is_hook = key_lc == "on_connect" || key_lc == "on_disconnect";
            let is_mapping_sec = section.ends_with(".buttons")
                || section.ends_with(".longpress")
                || section.ends_with(".dpad")
                || section.ends_with(".dpad_longpress")
                || section.ends_with(".triggers")
                || section.ends_with(".triggers_longpress")
                || section.ends_with(".stick_left")
                || section.ends_with(".stick_right")
                || section.ends_with(".gestures")
                || section == "buttons"
                || section == "longpress"
                || section == "dpad"
                || section == "triggers";
            if (is_hook || is_mapping_sec) && !is_safe_builtin_action(val) {
                out.push_str(k.trim_end());
                out.push_str(" = <custom command redacted>\n");
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let cut = s
        .char_indices()
        .map(|(i, _)| i)
        .take_while(|&i| i <= max_bytes)
        .last()
        .unwrap_or(0);
    &s[..cut]
}

pub fn collect(config_path: &str, redact_serial: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Kindle Button Mapper diagnostics  v{} (build {})\n",
        env!("CARGO_PKG_VERSION"),
        env!("BUILD_SHA")
    ));

    hdr(&mut out, "System");
    let raw_serial = read_trimmed(USID_PATH).unwrap_or_default();
    let shown_serial = if redact_serial {
        mask_serial(&raw_serial)
    } else if raw_serial.is_empty() {
        "<unreadable>".to_string()
    } else {
        raw_serial
    };
    kv(&mut out, "serial (usid)", &shown_serial);
    kv(
        &mut out,
        "kernel",
        &read_trimmed(KERNEL_RELEASE_PATH).unwrap_or_else(|| "<unreadable>".to_string()),
    );
    let fw = read_trimmed(VERSION_TXT_PATH)
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
        .unwrap_or_else(|| "<none>".to_string());
    kv(&mut out, "version.txt", &fw);
    let uptime = read_trimmed(UPTIME_PATH)
        .and_then(|s| s.split_whitespace().next().map(|u| format!("{}s", u)))
        .unwrap_or_else(|| "<unreadable>".to_string());
    kv(&mut out, "uptime", &uptime);

    hdr(&mut out, "Daemon");
    kv(&mut out, "config path", config_path);
    kv(
        &mut out,
        "initctl status",
        &cmd_output("/sbin/initctl", &["status", "kindle-button-mapper"]),
    );
    kv(
        &mut out,
        "/dev/uinput",
        if Path::new("/dev/uinput").exists() {
            "present"
        } else {
            "missing"
        },
    );

    hdr(&mut out, "Input devices (/dev/input)");
    let mut rows = Vec::new();
    if let Ok(dir) = fs::read_dir(INPUT_DIR) {
        for entry in dir.flatten() {
            let path = entry.path();
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !fname.starts_with("event") {
                continue;
            }
            let detail = match Device::open(&path) {
                Ok(dev) => {
                    let name = dev.name().unwrap_or("<unnamed>");
                    let uniq = dev.unique_name().unwrap_or("");
                    let keys = crate::input::mappable_keys(dev.supported_keys(), false);
                    let pos = crate::input::reports_position(dev.supported_absolute_axes());
                    format!(
                        "{} | name={:?} uniq={:?} keys={} pos={}",
                        path.display(),
                        name,
                        uniq,
                        keys,
                        pos
                    )
                }
                Err(e) => format!("{} | <open error: {}>", path.display(), e),
            };
            rows.push(detail);
        }
    }
    rows.sort();
    if rows.is_empty() {
        out.push_str("<none>\n");
    } else {
        for r in rows {
            out.push_str(&r);
            out.push('\n');
        }
    }

    hdr(&mut out, "KOReader");
    kv(
        &mut out,
        "hidpassthrough plugin",
        if Path::new(KOPLUGIN_EVENTSERVER_PATH).exists() {
            "installed"
        } else {
            "not found"
        },
    );
    let httpinspector = fs::read_to_string(KOREADER_SETTINGS_PATH)
        .map(|s| {
            s.split_once("[\"httpinspector\"]")
                .and_then(|(_, rest)| rest.split_once('}'))
                .is_some_and(|(table, _)| table.contains("[\"autostart\"] = true"))
        })
        .unwrap_or(false);
    kv(
        &mut out,
        "httpinspector autostart",
        if httpinspector {
            "true"
        } else {
            "false/unknown"
        },
    );

    hdr(&mut out, "Config");
    match fs::read_to_string(config_path) {
        Ok(cfg) => {
            let prepared = if redact_serial {
                sanitize_config(&cfg)
            } else {
                cfg
            };
            let trimmed = prepared.trim();
            if trimmed.len() > 6000 {
                out.push_str(truncate_utf8(trimmed, 6000));
                out.push_str("\n...[truncated]...\n");
            } else if trimmed.is_empty() {
                out.push_str("<empty>\n");
            } else {
                out.push_str(trimmed);
                out.push('\n');
            }
        }
        Err(e) => out.push_str(&format!("<cannot read {}: {}>\n", config_path, e)),
    }

    hdr(&mut out, "Mapper log tail");
    out.push_str(&tail_lines(MAPPER_LOG_PATH, 40));
    out.push('\n');

    hdr(&mut out, "WAF helper log tail");
    out.push_str(&tail_lines(WAF_LOG_PATH, 30));
    out.push('\n');

    if redact_serial {
        crate::report::scrub_text(&out)
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::{mask_serial, sanitize_config, truncate_utf8};

    #[test]
    fn masks_serial_preserving_hardware_prefix() {
        assert_eq!(mask_serial("G001PX123456789A"), "G001PX**********");
        assert_eq!(mask_serial("B0170123456789AB"), "B01701**********");
        assert_eq!(mask_serial(""), "<unreadable>");
    }

    #[test]
    fn truncates_utf8_on_char_boundary() {
        let s = "a".repeat(5999) + "é" + "b";
        let cut = truncate_utf8(&s, 6000);
        assert_eq!(cut.len(), 5999);
    }

    #[test]
    fn redacts_custom_shell_commands_but_keeps_builtin_scripts() {
        let cfg = "\
[settings]
on_connect = curl -H 'Authorization: Bearer secret' https://ha.local/api
[device.pad.buttons]
BTN_SOUTH = /mnt/us/kindle-button-mapper/scripts/auto.sh next_page
BTN_NORTH = /mnt/us/my-scripts/notify.sh mytoken
BTN_EAST = /mnt/us/kindle-button-mapper/scripts/auto.sh next_page; curl evil
";
        let cleaned = sanitize_config(cfg);
        assert!(cleaned.contains("on_connect = <custom command redacted>"));
        assert!(cleaned.contains("BTN_SOUTH = /mnt/us/kindle-button-mapper/scripts/auto.sh next_page"));
        assert!(cleaned.contains("BTN_NORTH = <custom command redacted>"));
        assert!(cleaned.contains("BTN_EAST = <custom command redacted>"));
        assert!(!cleaned.contains("mytoken"));
        assert!(!cleaned.contains("secret"));
    }
}
