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
    let (front, _, cwd) = shell.program();
    let launch = panes.launch_of(c.id);
    let name = ended_by_close(
        launch.as_ref().and_then(|a| a.first()).map(String::as_str),
        front.as_deref(),
        c.program,
    )?;
    Some(busy_label(Some(&name), &cwd.unwrap_or_default(), home))
}

/// The program a close would end, "" when there is one without a name, None
/// at an idle prompt. `launch` is the command the pane was started with
/// (None: the login shell), `front` the program in front of it.
fn ended_by_close(launch: Option<&str>, front: Option<&str>, program: bool) -> Option<String> {
    let own = launch.map(rsz_term::clean_name);
    if let Some(f) = front {
        // Git for Windows' bash.exe is a starter that runs the real bash as
        // its child: that is the shell itself, not a program in it.
        if cfg!(windows) && own.as_deref().is_some_and(|o| o.eq_ignore_ascii_case(f)) {
            return None;
        }
        return Some(f.to_string());
    }
    if program {
        return Some(String::new());
    }
    // A pane whose own command is no shell (`claude`, `ssh host`) is that
    // program for as long as it lives.
    own.filter(|o| !is_shell(o))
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
    use super::ended_by_close as ends;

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
    fn git_bash_running_its_real_bash_is_idle() {
        let git = Some("C:\\Program Files\\Git\\bin\\bash.exe");
        assert_eq!(ends(git, Some("bash"), false), None);
        assert_eq!(ends(git, Some("node"), false).as_deref(), Some("node"));
    }
}
