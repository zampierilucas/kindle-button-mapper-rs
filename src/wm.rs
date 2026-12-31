//! Whether the window manager is stopped.
//!
//! `koreader.sh` SIGSTOPs awesome for as long as KOReader runs. X hands every
//! button press to awesome first and holds the pointer until it answers, so a
//! click sent meanwhile freezes the pointer.

use std::fs;

const NAME: &str = "awesome";

#[derive(Default)]
pub struct WindowManager {
    pid: Option<u32>,
}

impl WindowManager {
    /// False when it is not running at all, nothing holds a click up then.
    pub fn stopped(&mut self) -> bool {
        let state = self.pid.and_then(state_of).or_else(|| {
            let (pid, state) = find()?;
            self.pid = Some(pid);
            Some(state)
        });
        state == Some('T')
    }
}

fn find() -> Option<(u32, char)> {
    fs::read_dir("/proc").ok()?.flatten().find_map(|entry| {
        let pid = entry.file_name().to_str()?.parse().ok()?;
        Some((pid, state_of(pid)?))
    })
}

/// None when the pid is gone or belongs to something else by now.
fn state_of(pid: u32) -> Option<char> {
    parse_state(&fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?)
}

fn parse_state(stat: &str) -> Option<char> {
    let (head, tail) = stat.rsplit_once(')')?;
    let (_, name) = head.split_once('(')?;
    (name == NAME).then(|| tail.trim_start().chars().next())?
}

#[cfg(test)]
mod tests {
    use super::parse_state;

    #[test]
    fn only_the_window_manager_has_a_state() {
        assert_eq!(parse_state("3023 (awesome) S 2984 3023"), Some('S'));
        assert_eq!(parse_state("3023 (awesome) T 2984 3023"), Some('T'));
        assert_eq!(parse_state("3023 (awesome-client) T 2984"), None);
        assert_eq!(parse_state("3023 (a) b) T 2984"), None);
        assert_eq!(parse_state(""), None);
    }
}
