//! Shell integration for the input bar (#285), ported from Go suzuri
//! (internal/host/session_unix.go, session_windows.go, ui/term_protocols.go).
//!
//! The shell is started with a small bootstrap that:
//! - blanks its prompt (the input bar owns the command line);
//! - reports the working directory at every prompt: `OSC 7878;cwd=<path> BEL`;
//! - marks a command starting (`OSC 7879;start BEL`, from preexec) and
//!   finishing (`OSC 7879;done;<exit>;<base64 command> BEL`, from precmd);
//! - on PowerShell, marks its line editor handing over a line (`OSC
//!   7879;took BEL`), and says before a prompt's cwd mark that it will
//!   (`OSC 7879;takes BEL`): keys sent before that would be the editor's;
//! - after a command, hands the bar what was typed while it ran and nothing
//!   read: `OSC 7878;typeahead=<base64> BEL`, before the cwd mark. The hook
//!   reads it out of the tty, so the shell's line editor never gets it.
//!
//! [`OscFilter`] takes those sequences out of the PTY stream before the VT
//! engine sees it, and turns them into [`ShellEvent`]s.
//!
//! A pane shell with its own integration instead (fish, starship, VS Code's,
//! or `ssh host` as the pane's command) sends FinalTerm OSC 133 or VS Code
//! OSC 633 marks: A/B (prompt), C (command running), E (its command line),
//! D (done, with the exit). Those give [`ShellEvent::Foreign`] and the same
//! done event, but never a prompt (Cwd): the bar needs suzuri's blank prompt,
//! so it stays off for them. Once suzuri's own marks are seen, 133/633 are
//! dropped silently so nothing counts twice.
//!
//! A shell's own folder report, OSC 7 (`file://host/path`) or ConEmu's
//! OSC 9;9 (`9;9;C:\dir`, often quoted), as oh-my-posh sends from a custom
//! prompt (and starship once [`PWSH_STARSHIP_REPORT`] gives it the hook), gives [`ShellEvent::Reported`] (hearth#1028): the
//! folder a plain (unhooked) shell is in, which Windows cannot ask the OS
//! for. Both are taken out of the stream (a 9;9 would otherwise read as an
//! OSC 9 notice).

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEvent {
    /// The prompt is back, in this directory.
    Cwd(String),
    /// A command started (preexec): a program owns the keyboard until the
    /// next prompt.
    Start,
    /// PowerShell's line editor has read a line and reads no further: keys
    /// sent from now on go to the command.
    TookLine,
    /// The prompt coming now will send TookLine.
    TakesLines,
    /// A command finished, with its exit status and command line when known.
    Done { exit: Option<i32>, command: String },
    /// A shell with its own marks (133/633) started a command (true) or
    /// showed its prompt (false). For the UI only: a C with no D (`exit` in
    /// a remote fish, a dropped ssh) must not hold the pane busy.
    Foreign(bool),
    /// Keys typed while a command ran that it never read, taken out of the
    /// tty by the prompt hook, as typed: for the bar, through
    /// [`clean_typeahead`].
    Typeahead(Vec<u8>),
    /// The shell reported its folder (OSC 7 or OSC 9;9), as a local path.
    /// Not a prompt: the bar stays as it is.
    Reported(String),
}

/// Removes suzuri's private OSCs (7878, 7879) from a byte stream. Other
/// escape sequences pass through untouched. A sequence split across reads is
/// held back until it is complete.
#[derive(Default)]
pub struct OscFilter {
    /// Bytes of a possible suzuri OSC not yet resolved: starts with ESC.
    pending: Vec<u8>,
    /// suzuri's own marks (7878/7879) have been seen.
    own: bool,
    /// The command line from a 633;E, for the next D.
    command: String,
}

/// Longest OSC payload held back before it is given up on and passed through.
const MAX_OSC: usize = 64 * 1024;

/// Only these forms are ours. `7879;image=` (inline images, #288) and any
/// other 7879 kind pass through to the next filter.
const PREFIXES: [&[u8]; 10] = [
    b"\x1b]7878;cwd=",
    b"\x1b]7878;typeahead=",
    b"\x1b]7879;start",
    b"\x1b]7879;done",
    b"\x1b]7879;took",
    b"\x1b]7879;takes",
    b"\x1b]133;",
    b"\x1b]633;",
    b"\x1b]7;",
    b"\x1b]9;9;",
];

impl OscFilter {
    /// Filter `input`, appending the bytes for the VT engine to `out` and
    /// any shell events to `events`.
    pub fn feed(&mut self, input: &[u8], out: &mut Vec<u8>, events: &mut Vec<ShellEvent>) {
        if self.pending.is_empty() {
            self.feed_from(input, 0, out, events);
        } else {
            let mut joined = std::mem::take(&mut self.pending);
            joined.extend_from_slice(input);
            self.feed_from(&joined, 0, out, events);
        }
    }

    fn feed_from(
        &mut self,
        buf: &[u8],
        mut i: usize,
        out: &mut Vec<u8>,
        events: &mut Vec<ShellEvent>,
    ) {
        while i < buf.len() {
            let Some(k) = memchr_esc(&buf[i..]) else {
                out.extend_from_slice(&buf[i..]);
                return;
            };
            out.extend_from_slice(&buf[i..i + k]);
            i += k;
            let rest = &buf[i..];
            // Could this be one of ours? Compare as much of the prefix as we have.
            let ours = PREFIXES.iter().any(|p| {
                let n = p.len().min(rest.len());
                rest[..n] == p[..n]
            });
            if !ours {
                out.push(0x1b);
                i += 1;
                continue;
            }
            // Not yet long enough to know: hold it.
            if PREFIXES.iter().all(|p| rest.len() < p.len()) {
                self.pending.extend_from_slice(rest);
                return;
            }
            // Find the terminator: BEL or ESC \.
            let body = &rest[2..];
            let end = body.iter().enumerate().find_map(|(j, &b)| match b {
                0x07 => Some((j, 1)),
                0x1b if body.get(j + 1) == Some(&b'\\') => Some((j, 2)),
                _ => None,
            });
            match end {
                Some((j, term)) => {
                    if let Some(ev) = self.parse(&body[..j]) {
                        events.push(ev);
                    }
                    i += 2 + j + term;
                }
                None if rest.len() > MAX_OSC => {
                    // Never terminated: not ours after all.
                    out.extend_from_slice(rest);
                    return;
                }
                None => {
                    self.pending.extend_from_slice(rest);
                    return;
                }
            }
        }
    }
}

fn memchr_esc(b: &[u8]) -> Option<usize> {
    b.iter().position(|&c| c == 0x1b)
}

impl OscFilter {
    fn parse(&mut self, payload: &[u8]) -> Option<ShellEvent> {
        let s = String::from_utf8_lossy(payload);
        if let Some(uri) = s.strip_prefix("7;") {
            return crate::cwd::osc7_path(uri)
                .filter(|p| !p.is_empty())
                .map(ShellEvent::Reported);
        }
        if let Some(dir) = s.strip_prefix("9;9;") {
            return crate::cwd::osc99_path(dir).map(ShellEvent::Reported);
        }
        let Some(mark) = s.strip_prefix("133;").or_else(|| s.strip_prefix("633;")) else {
            self.own = true;
            return parse(&s);
        };
        if self.own {
            return None;
        }
        let mut parts = mark.splitn(3, ';');
        match parts.next()? {
            "A" | "B" => Some(ShellEvent::Foreign(false)),
            "C" => Some(ShellEvent::Foreign(true)),
            "E" => {
                self.command = unescape_633(parts.next().unwrap_or_default());
                None
            }
            "D" => {
                let exit = parts.next().and_then(|e| e.trim().parse().ok());
                Some(ShellEvent::Done {
                    exit,
                    command: std::mem::take(&mut self.command),
                })
            }
            _ => None,
        }
    }
}

/// 633;E escapes `\` as `\\` and bytes like `;` as `\x3b`.
fn unescape_633(s: &str) -> String {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && b.get(i + 1) == Some(&b'\\') {
            out.push(b'\\');
            i += 2;
        } else if b[i] == b'\\' && b.get(i + 1) == Some(&b'x') {
            match s
                .get(i + 2..i + 4)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                Some(v) => {
                    out.push(v);
                    i += 4;
                }
                None => {
                    out.push(b[i]);
                    i += 1;
                }
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse(s: &str) -> Option<ShellEvent> {
    if let Some(path) = s.strip_prefix("7878;cwd=") {
        return Some(ShellEvent::Cwd(path.to_string()));
    }
    if let Some(b64) = s.strip_prefix("7878;typeahead=") {
        return Some(ShellEvent::Typeahead(decode_b64_bytes(b64)));
    }
    let rest = s.strip_prefix("7879;")?;
    let mut parts = rest.splitn(3, ';');
    match parts.next()? {
        "start" => Some(ShellEvent::Start),
        "took" => Some(ShellEvent::TookLine),
        "takes" => Some(ShellEvent::TakesLines),
        "done" => {
            let exit = parts.next().and_then(|e| e.trim().parse().ok());
            let command = parts.next().map(decode_b64).unwrap_or_default();
            Some(ShellEvent::Done { exit, command })
        }
        _ => None,
    }
}

fn decode_b64(s: &str) -> String {
    String::from_utf8_lossy(&decode_b64_bytes(s)).into_owned()
}

/// Typed-ahead bytes as text for the bar: escape sequences (arrow keys,
/// focus reports, terminal replies, bracketed-paste marks) and control
/// characters are dropped, a CR or CR LF is a newline, and trailing newlines
/// go (an Enter typed ahead never runs the line: the bar shows it, editable).
pub fn clean_typeahead(b: &[u8]) -> String {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            0x1b => {
                i += 1;
                match b.get(i) {
                    // CSI: parameters, then one final byte 0x40..=0x7e.
                    Some(b'[') => {
                        i += 1;
                        while i < b.len() && !(0x40..=0x7e).contains(&b[i]) {
                            i += 1;
                        }
                        i += 1;
                    }
                    // OSC, DCS, APC, PM, SOS: up to BEL or ESC \.
                    Some(b']' | b'P' | b'_' | b'^' | b'X') => {
                        i += 1;
                        while i < b.len()
                            && b[i] != 0x07
                            && !(b[i] == 0x1b && b.get(i + 1) == Some(&b'\\'))
                        {
                            i += 1;
                        }
                        i += if b.get(i) == Some(&0x07) { 1 } else { 2 };
                    }
                    // SS3 (ESC O A) and the like: one more byte.
                    Some(b'O') => i += 2,
                    // Alt+key: ESC then the key.
                    Some(_) => i += 1,
                    None => {}
                }
            }
            b'\r' => {
                out.push(b'\n');
                i += if b.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
            }
            b'\n' | b'\t' => {
                out.push(b[i]);
                i += 1;
            }
            c if c < 0x20 || c == 0x7f => i += 1,
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    while out.last() == Some(&b'\n') {
        out.pop();
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_b64_bytes(s: &str) -> Vec<u8> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let Some(v) = T.iter().position(|&t| t == c) else {
            continue;
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

/// PowerShell: the file of old text a restored pane prints at its start.
pub const PREAMBLE_ENV: &str = "RSZ_PREAMBLE";

/// Writes a restored pane's old text for the shell to print (Windows
/// PowerShell, see PWSH_PROMPT, and [`print_preamble`]): a temp folder of
/// this user's, removed with the shell, and the file in it (PowerShell also
/// deletes it once printed).
pub fn preamble_file(bytes: &[u8]) -> Option<(PathBuf, PathBuf)> {
    let dir = temp_dir("rsz-restore")?;
    let file = dir.join("restored.txt");
    std::fs::write(&file, bytes).ok()?;
    Some((dir, file))
}

/// cmd.exe: the env var holding the command that prints a restored pane's
/// old text (see [`print_preamble`]).
pub const PREAMBLE_CMD_ENV: &str = "RSZ_PREAMBLE_CMD";

/// PowerShell with no Suzuri hooks (the plain-shell setting, or a profile
/// that starts PowerShell): print the old text, then drop the file and the
/// env var. The same lines the hooked start runs after its Clear-Host.
const PWSH_PRINT: &str = "if ($env:RSZ_PREAMBLE) { try { $Host.UI.Write([IO.File]::ReadAllText($env:RSZ_PREAMBLE, [Text.Encoding]::UTF8)); Remove-Item -LiteralPath $env:RSZ_PREAMBLE -ErrorAction SilentlyContinue } catch {}; Remove-Item Env:RSZ_PREAMBLE -ErrorAction SilentlyContinue }";

/// PowerShell with no Suzuri hooks, running starship's prompt (hearth#1031):
/// stock starship never reports its folder, so a restored pane could not
/// start where the shell was. This defines starship's own pre-prompt hook,
/// `Invoke-Starship-PreCommand`, to send ConEmu's OSC 9;9 (the recipe
/// Windows Terminal documents), which [`OscFilter`] reads as
/// [`ShellEvent::Reported`]. A hook the profile already defines still runs,
/// after the report. Nothing happens when the prompt is not starship's.
/// Runs after the profile (a `-Command` start), so starship is set up by then.
/// No double quotes: the line goes through the MSVC argv quoting.
pub const PWSH_STARSHIP_REPORT: &str = "if ((Test-Path function:prompt) -and (Get-Item function:prompt).ScriptBlock.ToString().Contains('Invoke-Starship-PreCommand')) { $global:__rsz_starship_pre = if (Test-Path function:Invoke-Starship-PreCommand) { (Get-Item function:Invoke-Starship-PreCommand).ScriptBlock } else { $null }; function global:Invoke-Starship-PreCommand { $l = $executionContext.SessionState.Path.CurrentLocation; if ($l.Provider.Name -eq 'FileSystem') { $Host.UI.Write([string][char]27 + ']9;9;' + [char]34 + $l.ProviderPath + [char]34 + [char]27 + [char]92) }; if ($global:__rsz_starship_pre) { & $global:__rsz_starship_pre } } }";

/// PowerShell's own run-this args (-c, -com, -e, -ec, -enc, -f, -cwa...,
/// in any short form it takes), or a script as the first arg. `rest` is
/// lower-cased.
fn pwsh_runs(rest: &[String]) -> bool {
    let flag = |a: &str| {
        a.strip_prefix('-')
            .or_else(|| a.strip_prefix('/'))
            .map(|f| f.split(':').next().unwrap_or(f).to_string())
    };
    rest.first().is_some_and(|a| flag(a).is_none())
        || rest.iter().filter_map(|a| flag(a)).any(|f| {
            !f.is_empty()
                && (["command", "encodedcommand", "file", "commandwithargs"]
                    .iter()
                    .any(|w| w.starts_with(f.as_str()))
                    || f == "ec"
                    || f == "cwa")
        })
}

/// An unhooked PowerShell started with no command of its own: `argv` with
/// `-NoExit -Command <line>` added. None for anything else.
fn pwsh_start(argv: &[String], line: &str) -> Option<Vec<String>> {
    let exe = argv.first()?;
    let base = exe.rsplit(['/', '\\']).next().unwrap_or(exe).to_lowercase();
    if !matches!(
        base.strip_suffix(".exe").unwrap_or(&base),
        "pwsh" | "powershell"
    ) {
        return None;
    }
    let rest: Vec<String> = argv[1..].iter().map(|a| a.to_lowercase()).collect();
    if pwsh_runs(&rest) {
        return None;
    }
    let mut a = argv.to_vec();
    if !rest.iter().any(|x| x == "-noexit" || x == "/noexit") {
        a.push("-NoExit".into());
    }
    a.extend(["-Command".into(), line.into()]);
    Some(a)
}

/// An unhooked PowerShell (the plain-shell setting, or a profile that
/// starts PowerShell) with no command of its own: the start that adds
/// [`PWSH_STARSHIP_REPORT`]. None for anything else.
pub fn starship_report(argv: &[String]) -> Option<Vec<String>> {
    pwsh_start(argv, PWSH_STARSHIP_REPORT)
}

/// How a shell without Suzuri's hooks prints a restored pane's old text
/// itself (Windows: ConPTY starts each shell from a blank screen and paints
/// over text put on ours first, hearth#950/#972).
#[derive(Debug, PartialEq)]
pub struct PrintPreamble {
    /// The shell's argv with the printing start added.
    pub argv: Vec<String>,
    /// Env to set: (name, value); a `{file}` in a value is the file's path.
    pub env: Vec<(String, String)>,
    /// The file's bytes.
    pub bytes: Vec<u8>,
}

/// For an unhooked PowerShell or cmd.exe started with no command of its
/// own: the start that prints `text` (a restored pane's old text) as the
/// shell's first output. None for anything else (the text is fed to the
/// screen as before).
///
/// - PowerShell: `-NoExit -Command` with [`PWSH_PRINT`] (then
///   [`PWSH_STARSHIP_REPORT`]), the file UTF-8.
/// - cmd.exe: `/k %RSZ_PREAMBLE_CMD%`, the var holding
///   `type "<file>"`. cmd expands the var before it parses the line, so
///   the quotes around a path with spaces reach cmd as typed (an argv
///   with a space or a quote would be wrapped and backslash-escaped for
///   MSVC rules, which cmd does not read). The file is UTF-16LE with a
///   BOM, which `type` prints whatever the code page; the dim restored
///   line's ESC[2m is read by cmd's console (VT processing on).
pub fn print_preamble(argv: &[String], text: &str) -> Option<PrintPreamble> {
    let exe = argv.first()?;
    let base = exe.rsplit(['/', '\\']).next().unwrap_or(exe).to_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    let rest: Vec<String> = argv[1..].iter().map(|a| a.to_lowercase()).collect();
    match base {
        "pwsh" | "powershell" => {
            // The print, then starship's folder report ([`starship_report`]).
            let a = pwsh_start(argv, &format!("{PWSH_PRINT}; {PWSH_STARSHIP_REPORT}"))?;
            Some(PrintPreamble {
                argv: a,
                env: vec![(PREAMBLE_ENV.into(), "{file}".into())],
                bytes: text.as_bytes().to_vec(),
            })
        }
        "cmd" => {
            if rest
                .iter()
                .any(|a| a.starts_with("/c") || a.starts_with("/k") || a.starts_with("/r"))
            {
                return None;
            }
            let mut a = argv.to_vec();
            a.extend(["/k".into(), format!("%{PREAMBLE_CMD_ENV}%")]);
            // Unset first, so a cmd started from this one never prints it again.
            let line = format!("set \"{PREAMBLE_CMD_ENV}=\" & type \"{{file}}\"");
            let mut bytes = vec![0xff, 0xfe];
            bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
            Some(PrintPreamble {
                argv: a,
                env: vec![(PREAMBLE_CMD_ENV.into(), line)],
                bytes,
            })
        }
        _ => None,
    }
}

/// How a shell is started with the bootstrap: extra args, env, and a temp
/// dir to remove when the pane closes.
pub struct Bootstrap {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub temp_dir: Option<PathBuf>,
}

/// Wrap `argv` (the user's shell) with the bootstrap, when it is a shell we
/// know (zsh, bash, PowerShell) started without its own `-c` or rc file.
/// Anything else (a custom command, fish, cmd.exe) runs as is, and the bar
/// stays off for it: without the prompt marks there is no telling when a
/// program owns the keyboard.
pub fn bootstrap(argv: &[String]) -> Option<Bootstrap> {
    bootstrap_with(argv, false)
}

/// [`bootstrap`], optionally keeping the person's own prompt (S-9 of
/// Irori's inline-terminals design: an embedder with no input bar). The
/// marks are the same either way; with `keep_prompt` the prompt is left as
/// the user's files set it, and PowerShell's is wrapped instead of replaced.
pub fn bootstrap_with(argv: &[String], keep_prompt: bool) -> Option<Bootstrap> {
    let keep = || {
        if keep_prompt {
            vec![("RSZ_KEEP_PROMPT".to_string(), "1".to_string())]
        } else {
            vec![]
        }
    };
    let exe = argv.first()?;
    let base = Path::new(exe).file_name()?.to_string_lossy().to_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base).to_string();
    let rest: Vec<String> = argv[1..].iter().map(|a| a.to_lowercase()).collect();
    let custom = rest.iter().any(|a| {
        a == "-c"
            || a == "-command"
            || a.contains("rcfile")
            || a.contains("norc")
            || a.contains("noprofile")
            || a == "-file"
    });
    if custom {
        return None;
    }
    match base.as_str() {
        "zsh" => {
            let dir = temp_dir("rsz-zdot")?;
            std::fs::write(dir.join(".zshrc"), ZSHRC).ok()?;
            std::fs::write(dir.join(".zshenv"), "# suzuri\n").ok()?;
            let user = std::env::var("ZDOTDIR")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(home)
                .unwrap_or_default();
            Some(Bootstrap {
                argv: argv.to_vec(),
                env: [
                    ("ZDOTDIR".to_string(), dir.to_string_lossy().into_owned()),
                    ("RSZ_USER_ZDOTDIR".into(), user),
                ]
                .into_iter()
                .chain(keep())
                .collect(),
                temp_dir: Some(dir),
            })
        }
        "bash" => {
            let dir = temp_dir("rsz-bash")?;
            let rc = dir.join("bashrc");
            std::fs::write(&rc, BASHRC).ok()?;
            // --rcfile is ignored by a login shell, so run interactive and let
            // the rc file load the user's login files itself.
            let mut a = vec![
                exe.clone(),
                "--rcfile".into(),
                rc.to_string_lossy().into_owned(),
                "-i".into(),
            ];
            a.extend(
                argv[1..]
                    .iter()
                    .filter(|x| *x != "-l" && *x != "--login")
                    .cloned(),
            );
            Some(Bootstrap {
                argv: a,
                env: keep(),
                temp_dir: Some(dir),
            })
        }
        "pwsh" | "powershell" => {
            let mut a = argv.to_vec();
            let script = if keep_prompt {
                PWSH_PROMPT
                    .replacen("function global:prompt {", PWSH_KEEP, 1)
                    .replace(" ' ' };", " & $global:RszUserPrompt };")
            } else {
                PWSH_PROMPT.into()
            };
            a.extend(["-NoExit".into(), "-Command".into(), script]);
            Some(Bootstrap {
                argv: a,
                env: vec![],
                temp_dir: None,
            })
        }
        _ => None,
    }
}

fn home() -> Option<String> {
    std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok())
}

fn temp_dir(prefix: &str) -> Option<PathBuf> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// zsh: load the user's own files from their ZDOTDIR, then blank the prompt
/// from a precmd hook that runs last, so themes cannot repaint one.
const ZSHRC: &str = r#"# suzuri bootstrap: the input bar owns the command line.
_rsz_home=${RSZ_USER_ZDOTDIR:-$HOME}
ZDOTDIR=$_rsz_home
[[ -f "$_rsz_home/.zshenv" ]] && source "$_rsz_home/.zshenv"
[[ -o login && -f "$_rsz_home/.zprofile" ]] && source "$_rsz_home/.zprofile"
[[ -f "$_rsz_home/.zshrc" ]] && source "$_rsz_home/.zshrc"
[[ -o login && -f "$_rsz_home/.zlogin" ]] && source "$_rsz_home/.zlogin"
unset RSZ_USER_ZDOTDIR
_rsz_keep=${RSZ_KEEP_PROMPT:-}
unset RSZ_KEEP_PROMPT
_rsz_quiet_prompt() {
  if [[ -z $_rsz_keep ]]; then
    PROMPT=' '
    RPROMPT=''
    PS1=' '
    unset RPS1
    PROMPT_EOL_MARK=''
  fi
  printf '\033]7878;cwd=%s\007' "$PWD"
}
_rsz_preexec() {
  [[ ${_rsz_depth:-0} != 0 ]] && return 0
  _rsz_cmd=$1
  _rsz_ran=1
  printf '\033]7879;start\007'
}
# Keys typed while the command ran that it never read wait in the tty for
# zle. Read them out (read -k puts the tty in raw mode, so a line with no
# Enter comes too) and hand them to the bar instead. Only after a command:
# at the first prompt a line typed with Enter is meant to run. Not with the
# person's own prompt kept (an embedder with no bar): the keys stay theirs.
_rsz_typeahead() {
  [[ -n ${_rsz_ran:-} ]] || return 0
  _rsz_ran=
  [[ -z $_rsz_keep && -t 0 ]] || return 0
  local c buf=
  while read -s -k 1 -t 0 c 2>/dev/null; do buf+=$c; done
  [[ -n $buf ]] || return 0
  printf '\033]7878;typeahead=%s\007' "$(printf '%s' "$buf" | command base64 | tr -d '\n')"
}
_rsz_precmd() {
  local ec=$?
  [[ ${_rsz_depth:-0} != 0 ]] && return 0
  _rsz_depth=1
  if [[ -n ${_rsz_cmd:-} ]]; then
    local b64
    b64=$(printf '%s' "$_rsz_cmd" | command base64 | tr -d '\n')
    printf '\033]7879;done;%s;%s\007' "$ec" "$b64"
    _rsz_cmd=
  fi
  _rsz_typeahead
  _rsz_quiet_prompt
  _rsz_depth=0
}
precmd_functions+=(_rsz_precmd)
preexec_functions+=(_rsz_preexec)
"#;

const BASHRC: &str = r#"# suzuri bootstrap: the input bar owns the command line.
# The shell was asked for as a login shell; --rcfile needs -i instead, so
# load the login files here. ~/.bash_profile conventionally sources ~/.bashrc.
if [[ -f "$HOME/.bash_profile" ]]; then source "$HOME/.bash_profile"
elif [[ -f "$HOME/.bash_login" ]]; then source "$HOME/.bash_login"
else
  [[ -f "$HOME/.profile" ]] && source "$HOME/.profile"
  [[ -f "$HOME/.bashrc" ]] && source "$HOME/.bashrc"
fi
_rsz_cmd=
_rsz_ec=0
_rsz_keep=${RSZ_KEEP_PROMPT:-}
unset RSZ_KEEP_PROMPT
_rsz_prompt() {
  _rsz_in_prompt=1
  [[ -z $_rsz_keep ]] && PS1=' '
  if [[ -n ${_rsz_cmd:-} ]]; then
    local b64
    b64=$(printf '%s' "$_rsz_cmd" | command base64 | tr -d '\n')
    printf '\033]7879;done;%s;%s\007' "$_rsz_ec" "$b64"
    _rsz_cmd=
    _rsz_typeahead
  fi
  printf '\033]7878;cwd=%s\007' "$PWD"
  _rsz_in_prompt=
}
# Keys typed while the command ran that it never read wait in the tty for
# readline: read them out and hand them to the bar instead. bash 3.2 (the
# Mac's) has no read -t 0, so the tty is put in non-canonical mode with no
# wait (min 0 time 0) and dd takes what is there.
_rsz_typeahead() {
  [[ -z $_rsz_keep && -t 0 ]] || return 0
  local old b64
  old=$(command stty -g 2>/dev/null) || return 0
  command stty -icanon -echo min 0 time 0 2>/dev/null
  b64=$(command dd bs=65536 count=1 2>/dev/null | command base64 | tr -d '\n')
  command stty "$old" 2>/dev/null
  [[ -n $b64 ]] && printf '\033]7878;typeahead=%s\007' "$b64"
}
_rsz_debug() {
  [[ -n ${_rsz_in_prompt:-} ]] && return
  case $BASH_COMMAND in
    _rsz_*) return ;;
  esac
  [[ -n ${_rsz_cmd:-} ]] && return
  _rsz_cmd=$BASH_COMMAND
  printf '\033]7879;start\007'
}
PROMPT_COMMAND='_rsz_ec=$?; _rsz_prompt'
trap _rsz_debug DEBUG
"#;

/// keep_prompt on PowerShell: the user's prompt (their profile's, or
/// oh-my-posh's) is kept and called after the marks are written.
const PWSH_KEEP: &str = "$global:RszUserPrompt = $function:prompt; function global:prompt {";

/// PowerShell: a prompt function that reports the last command and the cwd
/// and prints a blank prompt. PowerShell has no preexec, so a command start
/// is known from the bar's own Enter and from child processes.
///
/// After a command (a new history entry), keys typed while it ran that it
/// never read wait in the console input buffer for PSReadLine, which only
/// reads once the prompt returns: they are read out here and handed to the
/// bar (Enter comes as CR; keys with no character, like arrows, are
/// dropped). Not with the person's own prompt kept (`RszUserPrompt` set):
/// the keys stay theirs.
///
/// PSConsoleHostReadLine, the function PowerShell calls for each line
/// (PSReadLine's), is wrapped to say when it returns (`took`): only then
/// are keys safe from PSReadLine, which reads ahead (horton#1934). Looked at
/// before every prompt, since a module loaded again brings its own back.
/// Its call stays first in the wrapper: PSReadLine looks at `$?`.
///
/// A restored pane's old text (hearth#916, #950) is printed by the shell
/// itself after Clear-Host, from the file [`PREAMBLE_ENV`] names: ConPTY
/// starts from a blank screen and draws by absolute row, so text put on
/// our screen before it would be painted over.
const PWSH_PROMPT: &str = "function global:prompt { $ok=$?; $native=$global:LASTEXITCODE; try { $h=Get-History -Count 1 -ErrorAction SilentlyContinue; if ($h -and $h.Id -ne $global:RszHist) { $global:RszHist=$h.Id; $ec=0; if (-not $ok) { if ($native) { $ec=[int]$native } else { $ec=1 } }; $b64=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes([string]$h.CommandLine)); $e=[char]27; $b=[char]7; [Console]::Out.Write(('{0}]7879;done;{1};{2}{3}' -f $e,$ec,$b64,$b)); if (-not $global:RszUserPrompt) { try { $t=''; while ([Console]::KeyAvailable) { $k=[Console]::ReadKey($true); if ($k.KeyChar -ne [char]0) { $t+=$k.KeyChar } }; if ($t) { [Console]::Out.Write(($e+']7878;typeahead='+[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($t))+$b)) } } catch {} } }; if (-not $global:RszUserPrompt) { try { $f=$function:PSConsoleHostReadLine; if ($f) { if (-not $f.ToString().Contains('RszReadLine')) { $global:RszReadLine=$f; function global:PSConsoleHostReadLine { [System.Diagnostics.DebuggerHidden()] param() & $global:RszReadLine; [Console]::Out.Write(([char]27+']7879;took'+[char]7)) } }; [Console]::Out.Write(([char]27+']7879;takes'+[char]7)) } } catch {} }; $p=(Get-Location).ProviderPath; if(-not $p){$p=(Get-Location).Path}; $e=[char]27; $b=[char]7; [Console]::Out.Write(($e+']7878;cwd='+$p+$b)) } catch {}; ' ' }; Clear-Host; if ($env:RSZ_PREAMBLE) { try { $Host.UI.Write([IO.File]::ReadAllText($env:RSZ_PREAMBLE, [Text.Encoding]::UTF8)); Remove-Item -LiteralPath $env:RSZ_PREAMBLE -ErrorAction SilentlyContinue } catch {}; Remove-Item Env:RSZ_PREAMBLE -ErrorAction SilentlyContinue }";

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&[u8]]) -> (Vec<u8>, Vec<ShellEvent>) {
        let mut f = OscFilter::default();
        let (mut out, mut ev) = (Vec::new(), Vec::new());
        for c in chunks {
            f.feed(c, &mut out, &mut ev);
        }
        (out, ev)
    }

    #[test]
    fn strips_ours_and_keeps_the_rest() {
        let (out, ev) =
            run(&[b"a\x1b]7878;cwd=/tmp/x y\x07b\x1b[31mc\x1b]0;title\x07d\x1b]7879;start\x1b\\e"]);
        assert_eq!(out, b"ab\x1b[31mc\x1b]0;title\x07de");
        assert_eq!(
            ev,
            vec![ShellEvent::Cwd("/tmp/x y".into()), ShellEvent::Start]
        );
    }

    #[test]
    fn powershell_line_marks() {
        let whole: &[u8] = b"a\x1b]7879;takes\x07\x1b]7878;cwd=C:\\x\x07b\x1b]7879;took\x07c";
        for cut in 0..whole.len() {
            let (out, ev) = run(&[&whole[..cut], &whole[cut..]]);
            assert_eq!(out, b"abc", "cut at {cut}");
            assert_eq!(
                ev,
                vec![
                    ShellEvent::TakesLines,
                    ShellEvent::Cwd("C:\\x".into()),
                    ShellEvent::TookLine
                ],
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn folder_reports_from_custom_prompts() {
        // starship / oh-my-posh: OSC 7 and ConEmu's OSC 9;9, BEL or ST, next
        // to their 133 marks; an OSC 9 notice still passes.
        let (out, ev) = run(&[b"\x1b]133;A\x07a\x1b]7;file://box/tmp/My%20Dir\x1b\\b\x1b]9;9;\"C:\\Users\\me\"\x07c\x1b]9;hi\x07"]);
        assert_eq!(out, b"abc\x1b]9;hi\x07");
        assert_eq!(
            ev,
            vec![
                ShellEvent::Foreign(false),
                ShellEvent::Reported("/tmp/My Dir".into()),
                ShellEvent::Reported("C:\\Users\\me".into())
            ]
        );
        // They do not count as suzuri's own marks: later 133s still count.
        let (_, ev) = run(&[b"\x1b]9;9;D:\\x\x07\x1b]133;C\x07"]);
        assert_eq!(
            ev,
            vec![
                ShellEvent::Reported("D:\\x".into()),
                ShellEvent::Foreign(true)
            ]
        );
        // Not a file URI, or empty: dropped with no event.
        let (out, ev) = run(&[b"a\x1b]7;http://x/y\x07\x1b]9;9;\x07b"]);
        assert_eq!((out.as_slice(), ev.len()), (&b"ab"[..], 0));
        // Split anywhere.
        let whole: &[u8] = b"x\x1b]9;9;C:\\a\x1b\\y\x1b]7;file:///b\x07z";
        for cut in 0..whole.len() {
            let (out, ev) = run(&[&whole[..cut], &whole[cut..]]);
            assert_eq!(out, b"xyz", "cut at {cut}");
            assert_eq!(
                ev,
                vec![
                    ShellEvent::Reported("C:\\a".into()),
                    ShellEvent::Reported("/b".into())
                ],
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn other_7879_kinds_pass_through() {
        let (out, ev) = run(&[
            b"a\x1b]7879;image=/tmp/a.png\x07b",
            b"\x1b]7879;sta",
            b"rt\x07",
        ]);
        assert_eq!(out, b"a\x1b]7879;image=/tmp/a.png\x07b");
        assert_eq!(ev, vec![ShellEvent::Start]);
    }

    #[test]
    fn foreign_marks_start_and_finish_commands() {
        // fish / VS Code: A, B, E, C, output, D;exit. No prompt (Cwd) event.
        let (out, ev) = run(&[
            b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;ls\\x3b echo a\\\\b;nonce\x07\x1b]133;C\x07hi\n",
            b"\x1b]133;D;1\x07\x1b]1337;SetMark\x07",
        ]);
        assert_eq!(out, b"$ hi\n\x1b]1337;SetMark\x07");
        assert_eq!(
            ev,
            vec![
                ShellEvent::Foreign(false),
                ShellEvent::Foreign(false),
                ShellEvent::Foreign(true),
                ShellEvent::Done {
                    exit: Some(1),
                    command: "ls; echo a\\b".into()
                }
            ]
        );
        // A D with no command (the first prompt) has no exit.
        let (_, ev) = run(&[b"\x1b]133;D\x07"]);
        assert_eq!(
            ev,
            vec![ShellEvent::Done {
                exit: None,
                command: String::new()
            }]
        );
    }

    #[test]
    fn foreign_marks_are_dropped_once_ours_are_seen() {
        let (out, ev) = run(&[b"\x1b]7879;start\x07\x1b]133;C\x07x\x1b]133;D;0\x07"]);
        assert_eq!(out, b"x");
        assert_eq!(ev, vec![ShellEvent::Start]);
    }

    #[test]
    fn done_decodes_exit_and_command() {
        // "ls -la" in base64 is bHMgLWxh
        let (out, ev) = run(&[b"\x1b]7879;done;2;bHMgLWxh\x07"]);
        assert!(out.is_empty());
        assert_eq!(
            ev,
            vec![ShellEvent::Done {
                exit: Some(2),
                command: "ls -la".into()
            }]
        );
    }

    #[test]
    fn split_across_reads_anywhere() {
        let whole: &[u8] = b"x\x1b]7878;cwd=/a\x07y\x1b]7879;start\x07z";
        for cut in 0..whole.len() {
            let (out, ev) = run(&[&whole[..cut], &whole[cut..]]);
            assert_eq!(out, b"xyz", "cut at {cut}");
            assert_eq!(
                ev,
                vec![ShellEvent::Cwd("/a".into()), ShellEvent::Start],
                "cut at {cut}"
            );
        }
        // A lone ESC at the end of a read that turns out to be CSI.
        let (out, _) = run(&[b"a\x1b", b"[2Jb"]);
        assert_eq!(out, b"a\x1b[2Jb");
    }

    #[test]
    fn typeahead_mark_split_anywhere() {
        // "ls\rpwd" in base64 is bHMNcHdk
        let whole: &[u8] = b"x\x1b]7878;typeahead=bHMNcHdk\x07\x1b]7878;cwd=/a\x07y";
        for cut in 0..whole.len() {
            let (out, ev) = run(&[&whole[..cut], &whole[cut..]]);
            assert_eq!(out, b"xy", "cut at {cut}");
            assert_eq!(
                ev,
                vec![
                    ShellEvent::Typeahead(b"ls\rpwd".to_vec()),
                    ShellEvent::Cwd("/a".into())
                ],
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn typeahead_is_cleaned_for_the_bar() {
        let c = |b: &[u8]| clean_typeahead(b);
        assert_eq!(c(b"abc def"), "abc def");
        assert_eq!(
            c(b"ls\npwd\r\n"),
            "ls\npwd",
            "Enter is a newline, trailing ones go"
        );
        assert_eq!(
            c(b"a\x1b[Ab\x1bOBc\x1b[1;5Dd"),
            "abcd",
            "arrow keys are dropped"
        );
        assert_eq!(
            c(b"\x1b[I\x1b[?1;2cx\x1b]11;rgb:0/0/0\x07y\x1b]10;?\x1b\\z"),
            "xyz",
            "focus and terminal replies are dropped"
        );
        assert_eq!(
            c(b"\x1b[200~p\nq\x1b[201~"),
            "p\nq",
            "a paste keeps its text"
        );
        assert_eq!(
            c(b"a\x7f\x03\x1bb\tc"),
            "a\tc",
            "controls and Alt+key go, Tab stays"
        );
        assert_eq!(
            c("日本\x1b[".as_bytes()),
            "日本",
            "UTF-8 kept, a cut sequence dropped"
        );
    }

    #[test]
    fn bootstrap_only_for_known_shells_without_custom_args() {
        assert!(bootstrap(&["/bin/zsh".into(), "-l".into()]).is_some());
        assert!(
            bootstrap(&["/bin/bash".into(), "-l".into()])
                .unwrap()
                .argv
                .contains(&"--rcfile".to_string())
        );
        assert!(bootstrap(&["pwsh.exe".into(), "-NoLogo".into()]).is_some());
        assert!(bootstrap(&["/bin/zsh".into(), "-c".into(), "ls".into()]).is_none());
        assert!(bootstrap(&["/usr/bin/fish".into()]).is_none());
        assert!(bootstrap(&["claude".into()]).is_none());
    }

    #[test]
    fn unhooked_powershell_and_cmd_print_the_restored_text() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let text = "old\r\n日本\r\n\x1b[2m─── restored · saved ───\x1b[0m\r\n";
        let both = format!("{PWSH_PRINT}; {PWSH_STARSHIP_REPORT}");
        // PowerShell: the print runs as its start command, UTF-8, then starship's report.
        for exe in [
            "pwsh.exe",
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            "powershell",
            "PowerShell.EXE",
        ] {
            let p = print_preamble(&v(&[exe, "-NoLogo"]), text).unwrap();
            assert_eq!(p.argv, v(&[exe, "-NoLogo", "-NoExit", "-Command", &both]));
            assert_eq!(
                p.env,
                vec![(PREAMBLE_ENV.to_string(), "{file}".to_string())]
            );
            assert_eq!(p.bytes, text.as_bytes());
        }
        assert!(
            PWSH_PROMPT.ends_with(&format!("Clear-Host; {PWSH_PRINT}")),
            "the same print as the hooked start"
        );
        for a in [
            &["pwsh", "-NoProfile", "-ExecutionPolicy", "Bypass"][..],
            &["pwsh", "-nop", "-noni"],
        ] {
            assert!(print_preamble(&v(a), text).is_some(), "{a:?}");
        }
        assert_eq!(
            print_preamble(&v(&["pwsh", "-NoExit"]), text).unwrap().argv,
            v(&["pwsh", "-NoExit", "-Command", &both]),
            "one -NoExit"
        );
        for a in [
            &["pwsh", "-c", "ls"][..],
            &["pwsh", "-Command", "ls"],
            &["pwsh", "-NoLogo", "-com", "ls"],
            &["pwsh", "-e", "AAAA"],
            &["pwsh", "-ec", "AAAA"],
            &["pwsh", "-EncodedCommand", "AAAA"],
            &["pwsh", "-f", "x.ps1"],
            &["powershell", "/File", "x.ps1"],
            &["pwsh", "-cwa", "x"],
            &["pwsh", "x.ps1"],
        ] {
            assert!(print_preamble(&v(a), text).is_none(), "{a:?}");
        }
        // cmd.exe: no space or quote in its argv (they would be escaped for
        // MSVC rules); the quoted path comes from the env var.
        for exe in ["cmd.exe", r"C:\Windows\System32\cmd.exe", "CMD"] {
            let p = print_preamble(&v(&[exe]), text).unwrap();
            assert_eq!(p.argv, v(&[exe, "/k", "%RSZ_PREAMBLE_CMD%"]));
            assert!(
                p.argv[1..].iter().all(|a| !a.contains([' ', '"'])),
                "{:?}",
                p.argv
            );
            assert_eq!(
                p.env,
                vec![(
                    PREAMBLE_CMD_ENV.to_string(),
                    r#"set "RSZ_PREAMBLE_CMD=" & type "{file}""#.to_string()
                )]
            );
            assert_eq!(&p.bytes[..2], &[0xff, 0xfe], "UTF-16LE BOM");
            let back: Vec<u16> = p.bytes[2..]
                .chunks(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            assert_eq!(String::from_utf16(&back).unwrap(), text);
        }
        assert!(print_preamble(&v(&["cmd.exe", "/d", "/q"]), text).is_some());
        for a in [
            &["cmd", "/c", "dir"][..],
            &["cmd.exe", "/K", "echo hi"],
            &["cmd", "/s", "/c", "x"],
        ] {
            assert!(print_preamble(&v(a), text).is_none(), "{a:?}");
        }
        // Anything else is fed to the screen as before.
        for a in [&["wsl.exe"][..], &["bash.exe", "-l"], &["nu"], &["claude"]] {
            assert!(print_preamble(&v(a), text).is_none(), "{a:?}");
        }
    }

    /// hearth#1031: an unhooked PowerShell with no command of its own gets
    /// starship's folder report as its start command; nothing else does.
    #[test]
    fn unhooked_powershell_gets_the_starship_report() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for exe in [
            "powershell",
            r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe",
            "pwsh.exe",
        ] {
            assert_eq!(
                starship_report(&v(&[exe, "-NoLogo"])).unwrap(),
                v(&[exe, "-NoLogo", "-NoExit", "-Command", PWSH_STARSHIP_REPORT])
            );
        }
        assert_eq!(
            starship_report(&v(&["pwsh", "-NoExit"])).unwrap(),
            v(&["pwsh", "-NoExit", "-Command", PWSH_STARSHIP_REPORT]),
            "one -NoExit"
        );
        for a in [
            &["pwsh", "-c", "ls"][..],
            &["pwsh", "-File", "x.ps1"],
            &["pwsh", "x.ps1"],
            &["cmd.exe"],
            &["claude"],
            &["/bin/zsh"],
        ] {
            assert!(starship_report(&v(a)).is_none(), "{a:?}");
        }
        // It survives the MSVC argv quoting as one arg, and sends OSC 9;9
        // with the folder quoted, ended by ST.
        assert!(!PWSH_STARSHIP_REPORT.contains('"'));
        assert!(PWSH_STARSHIP_REPORT.contains(
            "[char]27 + ']9;9;' + [char]34 + $l.ProviderPath + [char]34 + [char]27 + [char]92"
        ));
        // A restored pane: the print, then the report, in one start command.
        let p = print_preamble(&v(&["powershell"]), "x").unwrap();
        assert_eq!(p.argv[3], format!("{PWSH_PRINT}; {PWSH_STARSHIP_REPORT}"));
        assert!(starship_report(&p.argv).is_none(), "never added twice");
    }

    #[test]
    fn keep_prompt_keeps_the_marks_and_the_users_prompt() {
        let env = |b: &Bootstrap| {
            b.env
                .iter()
                .any(|(k, v)| k == "RSZ_KEEP_PROMPT" && v == "1")
        };
        let z = bootstrap_with(&["/bin/zsh".into()], true).unwrap();
        assert!(env(&z));
        assert!(!env(&bootstrap(&["/bin/zsh".into()]).unwrap()));
        assert!(env(&bootstrap_with(&["/bin/bash".into()], true).unwrap()));
        let script = |b: Bootstrap| b.argv.last().unwrap().clone();
        let kept = script(bootstrap_with(&["pwsh.exe".into()], true).unwrap());
        assert!(
            kept.starts_with("$global:RszUserPrompt = $function:prompt; function global:prompt {"),
            "{kept}"
        );
        assert!(
            kept.contains("]7878;cwd=")
                && kept.contains("]7879;done;")
                && kept.contains("& $global:RszUserPrompt };"),
            "{kept}"
        );
        assert!(!kept.contains(" ' ' };"), "{kept}");
        // A restored pane's old text is printed after the clear, either way.
        for s in [&kept, PWSH_PROMPT] {
            assert!(s.contains("Clear-Host; if ($env:RSZ_PREAMBLE) {"), "{s}");
        }
        // The typeahead drain is skipped when the person's prompt is kept.
        assert!(PWSH_PROMPT.contains(
            "if (-not $global:RszUserPrompt) { try { $t=''; while ([Console]::KeyAvailable)"
        ));
        assert_eq!(
            script(bootstrap(&["pwsh.exe".into()]).unwrap()),
            PWSH_PROMPT
        );
        for z in [ZSHRC, BASHRC] {
            assert!(
                z.contains("unset RSZ_KEEP_PROMPT"),
                "the flag must not reach child shells"
            );
        }
    }
}
