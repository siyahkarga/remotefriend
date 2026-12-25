//! The name other people see: in the question before a connection, the list of connected
//! devices, and the recent computers of whoever connected here.

use std::sync::{OnceLock, RwLock};

/// Longest name a user can choose.
const MAX: usize = 28;

fn saved() -> &'static RwLock<String> {
    static NAME: OnceLock<RwLock<String>> = OnceLock::new();
    NAME.get_or_init(|| RwLock::new(clean(&remote_friend_common::identity::load_host_settings().nickname)))
}

fn clean(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).take(MAX).collect();
    name.trim().to_string()
}

/// The user's name, empty if none is set.
pub fn nickname() -> String {
    saved().read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Save the user's name (empty: only the computer's name is shown). Also remembers that the
/// user was asked. Applies to connections from now on.
pub fn set_nickname(name: &str) {
    let name = clean(name);
    let mut s = remote_friend_common::identity::load_host_settings();
    s.nickname = name.clone();
    s.nickname_asked = true;
    remote_friend_common::identity::save_host_settings(&s);
    *saved().write().unwrap_or_else(|e| e.into_inner()) = name;
}

/// How this computer introduces itself: "Deniz (mizur)", or the computer's name alone.
pub fn public_name() -> String {
    introduce(&nickname(), crate::host_name())
}

fn introduce(nickname: &str, computer: &str) -> String {
    let computer: String = computer.trim().chars().take(MAX).collect();
    if nickname.is_empty() {
        computer
    } else if computer.is_empty() {
        nickname.to_string()
    } else if computer.to_lowercase().contains(&nickname.to_lowercase()) {
        // "Ali's MacBook Air" already says who it is.
        computer
    } else {
        format!("{nickname} ({computer})")
    }
}

/// The computer's name without the network suffix some systems add ("mac-mini.local").
pub(crate) fn computer_name() -> String {
    #[cfg(target_os = "macos")]
    if let Some(name) = crate::mac::computer_name() {
        return name;
    }
    let name = hostname::get().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let short = name.trim().trim_end_matches(".local").trim_end_matches(".lan").to_string();
    if short.is_empty() { "computer".into() } else { short }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn people_and_computers_are_both_named() {
        assert_eq!(introduce("Deniz", "mizur"), "Deniz (mizur)");
        assert_eq!(introduce("", "mizur"), "mizur");
        assert_eq!(introduce("ali", "Ali's MacBook Air"), "Ali's MacBook Air");
        // Fits the 60 characters a session keeps of a name.
        assert!(introduce(&"x".repeat(MAX), &"y".repeat(200)).chars().count() <= 60);
        assert_eq!(clean("  De\nniz\t "), "Deniz");
    }
}
