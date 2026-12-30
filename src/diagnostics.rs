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
    let model = if serial.len() >= 6 {
        format!("Kindle ({})", &serial[..6])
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
    kv(&mut out, "/dev/uinput", if Path::new("/dev/uinput").exists() { "present" } else { "missing" });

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
                    format!("{} | name={:?} uniq={:?} keys={} pos={}", path.display(), name, uniq, keys, pos)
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
        if httpinspector { "true" } else { "false/unknown" },
    );

    hdr(&mut out, "Config");
    match fs::read_to_string(config_path) {
        Ok(cfg) => {
            let trimmed = cfg.trim();
            if trimmed.len() > 6000 {
                out.push_str(&trimmed[..6000]);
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

    out
}

#[cfg(test)]
mod tests {
    use super::mask_serial;

    #[test]
    fn masks_serial_preserving_hardware_prefix() {
        assert_eq!(mask_serial("G001PX123456789A"), "G001PX**********");
        assert_eq!(mask_serial("B0170123456789AB"), "B01701**********");
        assert_eq!(mask_serial(""), "<unreadable>");
    }
}
