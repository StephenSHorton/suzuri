//! What closing a tab would end: the programs running in its panes, for the
//! "Close this tab?" box (ui/close_ask.js). The OS is asked live: the
//! `program` flag the page holds is only kept up for a shell with suzuri's
//! hooks, so a Cmd tab or a `-NoProfile` PowerShell never sets it.

use std::sync::Arc;

use tauri::State;

use crate::Panes;
use crate::update::busy_label;

/// A pane the page wants to close, with the shell status it last heard.
#[derive(serde::Deserialize)]
pub struct Closing {
    id: u32,
    /// ShellStatus::program: the only sign of a shell builtin or a loop,
    /// which has no process of its own.
    program: bool,
}

/// The programs closing these panes would end, as "claude in suzuri", in the
/// order asked. Empty: only idle prompts. Off the main thread: a kept
/// shell's host is asked over its socket, all of them at once.
#[tauri::command(async)]
pub fn panes_running(panes: State<'_, Arc<Panes>>, closing: Vec<Closing>) -> Vec<String> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    let (panes, home) = (&**panes, home.as_str());
    std::thread::scope(|s| {
        let asks: Vec<_> = closing
            .iter()
            .map(|c| s.spawn(move || running_in(panes, c, home)))
            .collect();
        asks.into_iter()
            .filter_map(|t| t.join().ok().flatten())
            .collect()
    })
}

fn running_in(panes: &Panes, c: &Closing, home: &str) -> Option<String> {
    // Another program's shell (Hearth's): closing its pane only lets go.
    if panes.borrowed.lock().contains(&c.id) {
        return None;
    }
    let shell = panes.get(c.id)?;
    let (mut front, pid, cwd) = shell.program();
    let launch = panes.launch_of(c.id);
    let launch = launch.as_ref().and_then(|a| a.first()).map(String::as_str);
    if front.as_deref().is_some_and(|f| starts_itself(launch, f)) {
        front = pid.and_then(rsz_term::program_behind);
    }
    let name = ended_by_close(launch, front.as_deref(), c.program)?;
    Some(busy_label(Some(&name), &cwd.unwrap_or_default(), home))
}

/// Whether `front` is the pane's own shell again, not a program in it: on
/// Windows, Git's bash.exe (and wsl.exe) run the real one as their child.
fn starts_itself(launch: Option<&str>, front: &str) -> bool {
    cfg!(windows)
        && launch
            .map(rsz_term::clean_name)
            .is_some_and(|o| is_shell(&o) && o.eq_ignore_ascii_case(front))
}

/// The program a close would end, "" when there is one without a name, None
/// at an idle prompt. `launch` is the command the pane was started with
/// (None: the login shell), `front` the program in front of it.
fn ended_by_close(launch: Option<&str>, front: Option<&str>, program: bool) -> Option<String> {
    if let Some(f) = front {
        return Some(f.to_string());
    }
    if program {
        return Some(String::new());
    }
    // A pane whose own command is no shell (`claude`, `ssh host`) is that
    // program for as long as it lives.
    launch.map(rsz_term::clean_name).filter(|o| !is_shell(o))
}

fn is_shell(name: &str) -> bool {
    const SHELLS: [&str; 16] = [
        "ash",
        "bash",
        "cmd",
        "csh",
        "dash",
        "elvish",
        "fish",
        "ksh",
        "nu",
        "powershell",
        "pwsh",
        "sh",
        "tcsh",
        "wsl",
        "xonsh",
        "zsh",
    ];
    SHELLS.iter().any(|s| s.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::{ended_by_close as ends, starts_itself};

    #[test]
    fn an_idle_shell_ends_nothing() {
        assert_eq!(ends(None, None, false), None);
        assert_eq!(ends(Some("cmd.exe"), None, false), None);
        assert_eq!(ends(Some("/opt/homebrew/bin/fish"), None, false), None);
        assert_eq!(ends(Some("C:\\x\\PowerShell.EXE"), None, false), None);
    }

    #[test]
    fn a_program_in_front_is_named() {
        assert_eq!(ends(None, Some("claude"), true).as_deref(), Some("claude"));
        // A shell without hooks: the page's flag never comes up.
        assert_eq!(
            ends(Some("cmd.exe"), Some("claude"), false).as_deref(),
            Some("claude")
        );
    }

    #[test]
    fn a_builtin_counts_without_a_name() {
        assert_eq!(ends(None, None, true).as_deref(), Some(""));
    }

    #[test]
    fn a_pane_started_as_a_program_is_that_program() {
        assert_eq!(
            ends(Some("/usr/bin/ssh"), None, false).as_deref(),
            Some("ssh")
        );
    }

    #[cfg(windows)]
    #[test]
    fn only_a_shell_starts_itself() {
        let git = Some("C:\\Program Files\\Git\\bin\\bash.exe");
        assert!(starts_itself(git, "bash"));
        assert!(!starts_itself(git, "node"));
        assert!(!starts_itself(Some("python.exe"), "python"));
        assert!(!starts_itself(None, "pwsh"));
    }
}
