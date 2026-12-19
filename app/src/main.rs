// suzuri: the Tauri shell around rsz-term. The webview is the UI: it
// lays out panes, encodes keys and paints frames. Each pane's frames reach
// it as raw bytes over its own Channel, never as JSON events.
#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use parking_lot::Mutex;

mod activity;
mod altmenu;
mod applog;
mod bridge;
mod caffeine;
mod cli;
mod clip;
mod complete;
mod config;
mod gpu;
mod hang;
mod keeper;
mod notes;
mod notices;
mod notify;
mod paste;
mod restore;
mod running;
mod sidecar;
mod toast_look;
mod update;
mod window;
mod window_state;
mod ws;
use keeper::Shell;
use rsz_term::{Link, MouseEvent, MouseKind, Out, Pane, PaneConfig, SelectKind, Sink};
use serde::{Deserialize, Serialize};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{Manager, State};

#[derive(Default)]
pub(crate) struct Panes {
    next: AtomicU32,
    pub(crate) map: Mutex<HashMap<u32, Arc<Shell>>>,
    /// Last OSC title per pane, and the focused pane (for the agent bridge).
    pub(crate) titles: Mutex<HashMap<u32, String>>,
    /// Last size per pane (cols, rows), for the bridge snapshot.
    pub(crate) sizes: Mutex<HashMap<u32, (u16, u16)>>,
    /// The command each pane runs, when not the default shell: a split
    /// runs the same one (Go's tabOpts{shell: focus.shell}).
    launch: Mutex<HashMap<u32, Vec<String>>>,
    pub(crate) focused: AtomicU32,
    /// Set when RSZ_TRANSPORT=ws: frames go over the socket, not the Channel.
    bus: Option<ws::FrameBus>,
    /// Kept shells (keeper.rs): new panes' shells run in their own host
    /// processes in this folder. None: in this process, as before.
    keeper: Option<std::path::PathBuf>,
    /// This build's version, which each host it starts reports.
    version: String,
    /// Panes on a shell another program keeps (Hearth's open_kept): closing
    /// one lets go of the shell, it never ends it.
    borrowed: Mutex<std::collections::HashSet<u32>>,
    /// Native painting: each pane still opening (its painter hook is set,
    /// its shell not yet in `map`), with the latest ack the painter gave it
    /// meanwhile (its first frame can be painted while its shell is still
    /// starting); `insert` hands it over. An id is here only while it
    /// opens: an ack for one that is neither here nor in `map` (a late
    /// report after the pane went) is dropped. Locked only under `map`.
    early_acks: Mutex<HashMap<u32, Option<u32>>>,
}

impl Panes {
    /// Pane `id`'s shell is up: into the map, with any ack that came first.
    fn insert(&self, id: u32, shell: Shell) {
        let shell = Arc::new(shell);
        if let Some(seq) = insert_taking_held(&self.map, &self.early_acks, id, Arc::clone(&shell)) {
            shell.ack(seq);
        }
    }

    /// Pane `id` is opening with a painter hook: acks may come before it is
    /// in the map (ack_or_hold holds them for insert). Its open failing
    /// must call `forget` or `not_opening`.
    fn opening(&self, id: u32) {
        let _map = self.map.lock();
        self.early_acks.lock().insert(id, None);
    }

    /// Pane `id` did not open after all: nothing held for it.
    fn not_opening(&self, id: u32) {
        let _map = self.map.lock();
        self.early_acks.lock().remove(&id);
    }

    /// Ack pane `id`'s frames up to `seq`, or hold the ack until the pane
    /// is in the map (insert) while it opens.
    fn ack_or_hold(&self, id: u32, seq: u32) {
        if let Some(p) = get_or_hold(&self.map, &self.early_acks, id, seq) {
            p.ack(seq);
        }
    }

    /// Pane `id` is gone: everything kept for it.
    fn forget(&self, id: u32) {
        {
            let mut map = self.map.lock();
            map.remove(&id);
            self.early_acks.lock().remove(&id);
        }
        self.titles.lock().remove(&id);
        self.sizes.lock().remove(&id);
        self.launch.lock().remove(&id);
    }

    /// A pane id no kept shell has (another window's may be in the folder).
    fn new_id(&self) -> u32 {
        loop {
            let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
            match &self.keeper {
                Some(dir) if rsz_keeper::dir::has(dir, id) => continue,
                _ => return id,
            }
        }
    }

    pub(crate) fn get(&self, id: u32) -> Option<Arc<Shell>> {
        self.map.lock().get(&id).cloned()
    }

    /// The command pane `id` was started with, when not the login shell (a
    /// profile's shell, RSZ_CMD): the restore save keeps it (restore.rs).
    pub(crate) fn launch_of(&self, id: u32) -> Option<Vec<String>> {
        self.launch.lock().get(&id).cloned()
    }
}

/// Put `v` in `map` and take the ack held for `id`, under `map`'s lock;
/// `id` is opening no more.
fn insert_taking_held<V>(
    map: &Mutex<HashMap<u32, V>>,
    held: &Mutex<HashMap<u32, Option<u32>>>,
    id: u32,
    v: V,
) -> Option<u32> {
    let mut m = map.lock();
    m.insert(id, v);
    held.lock().remove(&id).flatten()
}

/// `id`'s entry, to ack outside the lock; else, while `id` is opening
/// (in `held`), hold `seq` (the latest wins) for insert_taking_held. An id
/// in neither is gone: its ack is dropped, so nothing is kept for it. One
/// `map` lock spans the look and the hold, so an ack is never lost between
/// them.
fn get_or_hold<V: Clone>(
    map: &Mutex<HashMap<u32, V>>,
    held: &Mutex<HashMap<u32, Option<u32>>>,
    id: u32,
    seq: u32,
) -> Option<V> {
    let m = map.lock();
    match m.get(&id) {
        Some(v) => Some(v.clone()),
        None => {
            if let Some(h) = held.lock().get_mut(&id) {
                *h = Some(seq);
            }
            None
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "t")]
enum Msg<'a> {
    #[serde(rename = "title")]
    Title { title: &'a str },
    #[serde(rename = "bell")]
    Bell,
    #[serde(rename = "clip")]
    Clipboard { text: &'a str },
    #[serde(rename = "exit")]
    Exit { code: Option<u32> },
    /// The input bar's view of the shell (#285).
    #[serde(rename = "shell")]
    Shell {
        integrated: bool,
        cwd: &'a str,
        program: bool,
        prompts: u64,
        pending: bool,
    },
    #[serde(rename = "done")]
    CommandDone { exit: Option<i32>, command: &'a str },
    /// Text typed while a command ran, for the bar (crates/term shell.rs).
    #[serde(rename = "typeahead")]
    Typeahead { text: &'a str },
    // Card #288. An image's bytes (base64), once, before it is placed.
    #[serde(rename = "img")]
    Image {
        id: u32,
        name: &'a str,
        path: Option<&'a str>,
        format: u32,
        w: u32,
        h: u32,
        z: bool,
        data: String,
    },
    #[serde(rename = "imgdrop")]
    ImageDrop { ids: &'a [u32] },
    /// Images on screen: [image, row, col, cols, rows, z, inline, crop x, y, w, h].
    #[serde(rename = "imgpos")]
    Placements { list: Vec<[i64; 11]> },
    #[serde(rename = "progress")]
    Progress { state: u8, percent: u8 },
    /// The program posted a notification (ui/activity.js: it may want you).
    #[serde(rename = "notice")]
    Notified,
}

fn json(m: &Msg) -> InvokeResponseBody {
    InvokeResponseBody::Json(serde_json::to_string(m).unwrap_or_default())
}

// A Tauri command: its arguments are the fields the UI sends.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn pane_open(
    panes: State<'_, Arc<Panes>>,
    bridge: State<'_, Option<Arc<bridge::Bridge>>>,
    notes: State<'_, notices::Notices>,
    painters: State<'_, gpu::Painters>,
    webview: tauri::Webview,
    app: tauri::AppHandle,
    cols: u16,
    rows: u16,
    command: Option<Vec<String>>,
    from: Option<u32>,
    profile: Option<String>,
    // A pane brought back after a reboot (restore.rs): its old folder, and
    // its old text to show above the new shell.
    cwd: Option<String>,
    preamble: Option<String>,
    on_frame: Channel<InvokeResponseBody>,
) -> Result<u32, String> {
    let id = panes.new_id();
    let settings = config::load();
    // A Settings profile (or the default one) gives the shell and folder;
    // RSZ_CMD still wins for the bench.
    let (prof_cmd, prof_cwd) = config::profile_launch(&settings, profile.as_deref());
    let inherited = from.and_then(|f| panes.launch.lock().get(&f).cloned());
    let env_cmd = std::env::var("RSZ_CMD")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| config::split_args(&s));
    let command = launch_command(command, env_cmd, profile.is_some(), inherited, prof_cmd);
    let paint = gpu_hook(&panes, &painters, &webview, id, &on_frame);
    let sink = pane_sink(
        Arc::clone(&panes),
        id,
        on_frame,
        app,
        notes.inner().clone(),
        paint.clone(),
    );
    // The shell did not start: the painter lets go of the pane.
    let fail = |e: String| {
        if let Some(p) = &paint {
            p.remove(&painters);
        }
        panes.not_opening(id);
        e
    };
    // A pane split from another starts in that pane's cwd (Go suzuri's cwd.go).
    let restored_cwd = cwd.filter(|d| std::path::Path::new(d).is_dir());
    let cwd = restored_cwd.or_else(|| {
        from.and_then(|f| panes.get(f))
            .and_then(|p| p.cwd())
            .filter(|d| std::path::Path::new(d).is_dir())
            .or_else(|| std::env::var("RSZ_CWD").ok().filter(|s| !s.is_empty()))
            .or(prof_cwd)
    });
    // RSZ_NO_BAR=1: the plain shell with its own prompt, no input bar.
    let plain_shell = std::env::var_os("RSZ_NO_BAR").is_some();
    let cursor = config::cursor_code(&settings);
    panes.sizes.lock().insert(id, (cols, rows));
    let mut cfg = PaneConfig {
        cols,
        rows,
        command,
        cwd,
        plain_shell,
        cursor,
        preamble,
        ..Default::default()
    };
    if let Some(b) = bridge.as_ref() {
        cfg.env.extend(b.pane_env(id));
    }
    if let Some(n) = std::env::var("RSZ_SCROLLBACK")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        cfg.scrollback = n;
    }
    let launched = cfg.command.clone();
    let shell = match &panes.keeper {
        Some(dir) => {
            let kept = keeper::spawn(
                dir,
                keeper::Spawn {
                    id,
                    cfg: &cfg,
                    palette: rsz_term::palette::active().pal,
                    version: &panes.version,
                },
            )
            .and_then(|()| keeper::Kept::attach(dir, id, sink.clone()));
            match kept {
                Ok(k) => Shell::Kept(k),
                // The keeper failed: this pane's shell lives in the app.
                Err(e) => {
                    log::warn!("keeper: shell {id} in the app instead: {e}");
                    Shell::Local(Pane::spawn(cfg, sink).map_err(|e| fail(e.to_string()))?)
                }
            }
        }
        None => Shell::Local(Pane::spawn(cfg, sink).map_err(|e| fail(e.to_string()))?),
    };
    panes.insert(id, shell);
    if let Some(c) = launched {
        panes.launch.lock().insert(id, c);
    }
    Ok(id)
}

/// The kept shells nobody shows (left by an app that quit, updated or
/// crashed), and the tabs and splits it last saved, for the UI to put back.
#[tauri::command]
fn kept_list(panes: State<'_, Arc<Panes>>) -> serde_json::Value {
    let Some(dir) = &panes.keeper else {
        return serde_json::json!({ "shells": [], "layouts": [] });
    };
    let open = panes
        .map
        .lock()
        .keys()
        .copied()
        .collect::<std::collections::HashSet<_>>();
    let shells: Vec<_> = keeper::live(dir)
        .into_iter()
        .filter(|(id, h)| {
            !open.contains(id) && h["viewers"].as_u64() == Some(0) && h["exited"].is_null()
        })
        .map(|(_, h)| h)
        .collect();
    serde_json::json!({ "shells": shells, "layouts": keeper::take_layouts(dir) })
}

/// Show kept shell `id` in this window: its screen, scrollback and state
/// come over from its host. Returns its size.
#[tauri::command]
fn pane_attach(
    panes: State<'_, Arc<Panes>>,
    notes: State<'_, notices::Notices>,
    painters: State<'_, gpu::Painters>,
    webview: tauri::Webview,
    app: tauri::AppHandle,
    id: u32,
    on_frame: Channel<InvokeResponseBody>,
) -> Result<(u16, u16), String> {
    let dir = panes.keeper.clone().ok_or("kept shells are off")?;
    if panes.map.lock().contains_key(&id) {
        return Err(format!("pane {id} is open already"));
    }
    panes.next.fetch_max(id, Ordering::Relaxed);
    let paint = gpu_hook(&panes, &painters, &webview, id, &on_frame);
    let sink = pane_sink(
        Arc::clone(&panes),
        id,
        on_frame,
        app,
        notes.inner().clone(),
        paint.clone(),
    );
    // The shell did not start: the painter lets go of the pane.
    let fail = |e: String| {
        if let Some(p) = &paint {
            p.remove(&painters);
        }
        panes.not_opening(id);
        e
    };
    let k = keeper::Kept::attach(&dir, id, sink).map_err(|e| fail(e.to_string()))?;
    let size = (
        k.hello["cols"].as_u64().unwrap_or(80) as u16,
        k.hello["rows"].as_u64().unwrap_or(24) as u16,
    );
    if let Some(c) = k.hello["command"].as_array() {
        panes.launch.lock().insert(
            id,
            c.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect(),
        );
    }
    let shell = Shell::Kept(k);
    shell.palette_changed(&rsz_term::palette::active().pal);
    shell.set_default_cursor(config::cursor_code(&config::load()));
    panes.sizes.lock().insert(id, size);
    panes.insert(id, shell);
    Ok(size)
}

/// Show the shell another program keeps on `socket` (Hearth's Open in
/// Suzuri, the open_kept tool) in this window, under a pane id of this
/// app's own (the host's id is the other program's and may be one of ours).
/// Closing the pane, or quitting, only lets go: the shell is the other
/// program's. Returns the id and the host's size.
#[tauri::command]
fn pane_borrow(
    panes: State<'_, Arc<Panes>>,
    notes: State<'_, notices::Notices>,
    painters: State<'_, gpu::Painters>,
    webview: tauri::Webview,
    app: tauri::AppHandle,
    socket: String,
    on_frame: Channel<InvokeResponseBody>,
) -> Result<(u32, u16, u16), String> {
    let sock = keeper::foreign_sock(std::path::Path::new(&socket)).map_err(|e| e.to_string())?;
    let id = panes.new_id();
    let paint = gpu_hook(&panes, &painters, &webview, id, &on_frame);
    let sink = pane_sink(
        Arc::clone(&panes),
        id,
        on_frame,
        app,
        notes.inner().clone(),
        paint.clone(),
    );
    // The shell did not start: the painter lets go of the pane.
    let fail = |e: String| {
        if let Some(p) = &paint {
            p.remove(&painters);
        }
        panes.not_opening(id);
        e
    };
    let mut k = keeper::Kept::attach_sock(&sock, sink).map_err(|e| fail(e.to_string()))?;
    k.borrowed = true;
    let (cols, rows) = (
        k.hello["cols"].as_u64().unwrap_or(80) as u16,
        k.hello["rows"].as_u64().unwrap_or(24) as u16,
    );
    log::info!(
        "keeper: pane {id} shows {} (host {})",
        sock.display(),
        k.hello["pid"]
    );
    let shell = Shell::Kept(k);
    shell.palette_changed(&rsz_term::palette::active().pal);
    shell.set_default_cursor(config::cursor_code(&config::load()));
    panes.sizes.lock().insert(id, (cols, rows));
    panes.borrowed.lock().insert(id);
    panes.insert(id, shell);
    Ok((id, cols, rows))
}

/// The UI's tabs and splits, by pane id, saved on every change so a crash
/// loses none of it.
#[tauri::command]
fn layout_save(panes: State<'_, Arc<Panes>>, layout: serde_json::Value) {
    if let Some(r) = restore::get() {
        r.set_layout(layout.clone());
    }
    if let Some(dir) = &panes.keeper
        && let Err(e) = keeper::save_layout(dir, &layout)
    {
        log::warn!("keeper: layout not saved: {e}");
    }
}

/// The tabs, splits, folders and text the last run saved (restore.rs), for
/// a start with no kept shell to put back (after a reboot or a logout).
#[tauri::command]
fn restore_take() -> Option<serde_json::Value> {
    restore::take()
}

/// Kept shells came back in this window: save its session now, then take
/// and drop the sessions saved by the windows that left those shells (they
/// describe the same shells), so a reboot from here brings each tab back
/// once, with no moment when nothing is saved (hearth#971).
#[tauri::command]
fn restore_adopt(layout: serde_json::Value) {
    if let Some(r) = restore::get() {
        r.set_layout(layout);
        r.save();
    }
    let _ = restore::take();
}

/// The person closed the last pane on purpose: the next start is fresh.
#[tauri::command]
fn restore_forget() {
    if let Some(r) = restore::get() {
        r.forget();
    }
}

/// Native painting: pane `id`'s hook into its window's painter, if the
/// window has one. Its acks go through Panes::ack_or_hold, as the first can
/// come before the pane is in the map.
fn gpu_hook(
    panes: &Arc<Panes>,
    painters: &gpu::Painters,
    webview: &tauri::Webview,
    id: u32,
    on_frame: &Channel<InvokeResponseBody>,
) -> Option<Arc<gpu::PanePaint>> {
    let pr = Arc::clone(panes);
    // Opening first: the painter may ack the pane's first frame at once.
    panes.opening(id);
    let paint = painters
        .pane(
            webview.label(),
            id,
            on_frame,
            Arc::new(move |seq| pr.ack_or_hold(id, seq)),
        )
        .map(Arc::new);
    if paint.is_none() {
        panes.not_opening(id);
    }
    paint
}

/// Where a pane's events go: frames to the socket (or its Channel), the
/// rest to its Channel, notices to the desktop cards.
fn pane_sink(
    panes_ref: Arc<Panes>,
    id: u32,
    on_frame: Channel<InvokeResponseBody>,
    app: tauri::AppHandle,
    notes: notices::Notices,
    paint: Option<Arc<gpu::PanePaint>>,
) -> Sink {
    Arc::new(move |o| {
        if matches!(o, Out::Frame(_)) {
            gpu::trace_out(id);
        }
        // Native painting: frames go to this window's painter, which acks each
        // one to the pane once it is on screen and tells the page (gpu.rs);
        // once a failed painter has handed back, to the page as usual.
        let o = match (o, &paint) {
            (Out::Frame(b), Some(p)) => match p.frame(&b) {
                gpu::Routed::Painter => return,
                gpu::Routed::Refused(e) => {
                    log::warn!("pane {id}: the painter refused a frame: {e}");
                    if let Some(p) = panes_ref.get(id) {
                        p.redraw();
                    }
                    return;
                }
                gpu::Routed::Page => Out::Frame(b),
            },
            (o, _) => o,
        };
        let _ = match o {
            Out::Frame(b) => match &panes_ref.bus {
                Some(bus) => {
                    bus.send(id, b);
                    Ok(())
                }
                None => on_frame.send(InvokeResponseBody::Raw(b)),
            },
            Out::Title(t) => {
                panes_ref.titles.lock().insert(id, t.clone());
                on_frame.send(json(&Msg::Title { title: &t }))
            }
            Out::Bell => on_frame.send(json(&Msg::Bell)),
            // OSC 52: the app copies. Straight to the system clipboard, so it
            // works without a user gesture in the webview.
            Out::Clipboard(s) => {
                if clip_write(&s).is_err() {
                    let _ = on_frame.send(json(&Msg::Clipboard { text: &s }));
                }
                Ok(())
            }
            Out::Shell(st) => on_frame.send(json(&Msg::Shell {
                integrated: st.integrated,
                cwd: &st.cwd,
                program: st.program,
                prompts: st.prompts,
                pending: st.pending,
            })),
            Out::CommandDone { exit, command } => on_frame.send(json(&Msg::CommandDone {
                exit,
                command: &command,
            })),
            Out::Typeahead(text) => on_frame.send(json(&Msg::Typeahead { text: &text })),
            Out::Exit(code) => {
                // No exit code: its host was killed (a logout or shutdown
                // ending everything), not a shell that ended itself.
                // Another program's shell ending says nothing about ours.
                let borrowed = panes_ref.borrowed.lock().remove(&id);
                if code.is_none()
                    && !borrowed
                    && let Some(r) = restore::get()
                {
                    r.shell_lost();
                }
                // Out of the painter first: an ack it still gives is
                // for an id `forget` then drops (Panes::ack_or_hold).
                if let Some(p) = &paint {
                    p.remove(&app.state::<gpu::Painters>());
                }
                panes_ref.forget(id);
                on_frame.send(json(&Msg::Exit { code }))
            }
            Out::Notice(n) => {
                let _ = on_frame.send(json(&Msg::Notified));
                notice_effects(&app, notes.post(Some(id), n));
                Ok(())
            }
            Out::NoticeClose(nid) => {
                notes.close(id, &nid);
                Ok(())
            }
            Out::NoticeAlive(nid) => {
                if let Some(p) = panes_ref.get(id) {
                    p.reply(notes.alive_reply(id, &nid));
                }
                Ok(())
            }
            Out::Progress { state, percent } => {
                on_frame.send(json(&Msg::Progress { state, percent }))
            }
            Out::ImageData(d) => {
                use base64::Engine as _;
                let data = base64::engine::general_purpose::STANDARD.encode(&d.data);
                on_frame.send(json(&Msg::Image {
                    id: d.id,
                    name: &d.name,
                    path: d.path.as_deref(),
                    format: d.format,
                    w: d.width,
                    h: d.height,
                    z: d.compressed,
                    data,
                }))
            }
            Out::ImageDrop(ids) => on_frame.send(json(&Msg::ImageDrop { ids: &ids })),
            Out::Placements(list) => {
                let list = list
                    .iter()
                    .map(|p| {
                        let (cx, cy, cw, ch) = p.crop;
                        [
                            p.image as i64,
                            p.row as i64,
                            p.col as i64,
                            p.cols as i64,
                            p.rows as i64,
                            p.z as i64,
                            p.inline as i64,
                            cx as i64,
                            cy as i64,
                            cw as i64,
                            ch as i64,
                        ]
                    })
                    .collect();
                on_frame.send(json(&Msg::Placements { list }))
            }
        };
    })
}

/// What a new pane runs: an explicit command, then RSZ_CMD (the bench), then
/// a profile the caller named, then the program of the pane it splits from,
/// then the active profile's shell. None: the login shell.
fn launch_command(
    explicit: Option<Vec<String>>,
    env: Option<Vec<String>>,
    named_profile: bool,
    inherited: Option<Vec<String>>,
    profile: Option<Vec<String>>,
) -> Option<Vec<String>> {
    let first = explicit.or(env);
    if named_profile {
        return first.or(profile);
    }
    first.or(inherited).or(profile)
}

/// Enter in the input bar (#296): a command block and the line, or a place
/// in the queue while the shell is busy. Returns {kind: "sent" | "blank" |
/// "queued", n: queue length}.
#[tauri::command]
fn pane_submit(panes: State<'_, Arc<Panes>>, id: u32, line: String) -> serde_json::Value {
    let Some(p) = panes.get(id) else {
        return serde_json::Value::Null;
    };
    match p.submit(&line) {
        rsz_term::Submit::Sent => serde_json::json!({ "kind": "sent", "n": 0 }),
        rsz_term::Submit::Blank => serde_json::json!({ "kind": "blank", "n": 0 }),
        rsz_term::Submit::Queued(n) => serde_json::json!({ "kind": "queued", "n": n }),
        rsz_term::Submit::Busy => serde_json::json!({ "kind": "busy", "n": 0 }),
    }
}

/// Run the pane's next queued line if the shell is idle: how many are left,
/// or null when nothing ran (busy, or the queue is empty).
#[tauri::command]
fn pane_queue_flush(panes: State<'_, Arc<Panes>>, id: u32) -> Option<usize> {
    panes.get(id)?.flush_queue()
}

/// Drop the pane's queued lines; how many there were.
#[tauri::command]
fn pane_queue_clear(panes: State<'_, Arc<Panes>>, id: u32) -> usize {
    panes.get(id).map_or(0, |p| p.clear_queue())
}

#[tauri::command]
fn pane_write(panes: State<'_, Arc<Panes>>, id: u32, data: String) {
    gpu::trace_write(id, data.len());
    if let Some(p) = panes.get(id) {
        p.write(data.into_bytes());
    }
}

/// Bytes that answer the program rather than type into it (focus reports):
/// the view stays put and a shell's wait for its first prompt goes on.
#[tauri::command]
fn pane_reply(panes: State<'_, Arc<Panes>>, id: u32, data: String) {
    if let Some(p) = panes.get(id) {
        p.reply(data.into_bytes());
    }
}

#[tauri::command]
fn pane_resize(panes: State<'_, Arc<Panes>>, id: u32, cols: u16, rows: u16) {
    if let Some(p) = panes.get(id) {
        panes.sizes.lock().insert(id, (cols, rows));
        p.resize(cols, rows);
    }
}

#[tauri::command]
fn pane_scroll(panes: State<'_, Arc<Panes>>, id: u32, delta: i32) {
    if let Some(p) = panes.get(id) {
        p.scroll(delta);
    }
}

/// The UI painted this pane's frames up to `seq` (Channel transport; the
/// socket carries its own acks).
#[tauri::command]
fn pane_ack(panes: State<'_, Arc<Panes>>, id: u32, seq: u32) {
    if let Some(p) = panes.get(id) {
        p.ack(seq);
    }
}

#[tauri::command]
fn pane_focus(panes: State<'_, Arc<Panes>>, id: u32, focused: bool) {
    if focused {
        panes.focused.store(id, Ordering::Relaxed);
    }
    if let Some(p) = panes.get(id) {
        p.set_focused(focused);
        // A kept shell may be shown in another window too (Hearth): the
        // one that takes the keys sets its size.
        if focused
            && matches!(*p, Shell::Kept(_))
            && let Some(&(cols, rows)) = panes.sizes.lock().get(&id)
        {
            p.resize(cols, rows);
        }
    }
}

#[tauri::command]
fn pane_redraw(panes: State<'_, Arc<Panes>>, id: u32) {
    if let Some(p) = panes.get(id) {
        p.redraw();
    }
}

/// The UI's cell size in pixels (inline images are sized in cells).
#[tauri::command]
fn pane_cell_px(panes: State<'_, Arc<Panes>>, id: u32, w: u16, h: u16) {
    if let Some(p) = panes.get(id) {
        p.set_cell_px(w, h);
    }
}

// Card #288: notices post on the desktop (rust-toast, notices.rs); the
// window keeps the history under the bell.
/// A host message from the UI as a notice card (Notices::toast).
#[tauri::command]
fn notice_toast(notes: State<'_, notices::Notices>, text: String) {
    notes.toast(&text);
}

#[derive(Serialize)]
struct NoticeHistory {
    items: Vec<notices::Played>,
    unread: usize,
}

#[tauri::command]
fn notice_history(notes: State<'_, notices::Notices>) -> NoticeHistory {
    let (items, unread) = notes.history();
    NoticeHistory { items, unread }
}

#[tauri::command]
fn notice_read(notes: State<'_, notices::Notices>) {
    notes.mark_read();
}

/// Carry out what a notice click or close asks: write back to the pane, or
/// bring the window up on the pane.
pub fn notice_effects(app: &tauri::AppHandle, effects: Vec<notices::Effect>) {
    use tauri::{Emitter, Manager};
    for e in effects {
        match e {
            notices::Effect::Reply(pane, bytes) => {
                if let Some(p) = app.try_state::<Arc<Panes>>().and_then(|ps| ps.get(pane)) {
                    p.reply(bytes);
                }
            }
            notices::Effect::Focus(pane) => {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.unminimize();
                    let _ = w.set_focus();
                }
                if let Some(pane) = pane {
                    let _ = app.emit_to("main", "notice-focus", pane);
                }
            }
        }
    }
}

#[tauri::command]
fn pane_close(panes: State<'_, Arc<Panes>>, painters: State<'_, gpu::Painters>, id: u32) {
    if let Some(p) = panes.get(id) {
        // Another program's shell (Shell::close only lets go of it): the
        // pane goes now, as no exit will come for it.
        p.close();
        if panes.borrowed.lock().remove(&id) {
            painters.forget_pane(id);
            panes.forget(id);
        }
    }
}

/// The settings file (config.rs), normalized.
#[tauri::command]
fn config_get() -> serde_json::Value {
    config::load()
}

/// Merge `patch` into the settings file and save it; returns the result.
/// Live parts reach running panes here (the cursor); the UI applies the rest
/// on its `rsz:config` event.
#[tauri::command]
fn config_set(
    panes: State<'_, Arc<Panes>>,
    notes: State<'_, notices::Notices>,
    patch: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let v = config::update(patch.clone()).map_err(|e| e.to_string())?;
    if patch
        .get("restore_sessions")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
    {
        restore::turned_off();
    }
    let shape = config::cursor_code(&v);
    for p in panes.map.lock().values() {
        p.set_default_cursor(shape);
    }
    notes.apply_config(&v, &patch);
    Ok(v)
}

/// What the Settings screen offers and where the file is.
#[tauri::command]
fn config_meta() -> serde_json::Value {
    let mut m = config::meta();
    // Settings › Look shows Native painting only where there is a painter
    // (macOS and Windows builds with gpu-paint). Here, not in rsz-settings' meta, which
    // Hearth shares.
    m["native_paint"] = gpu::AVAILABLE.into();
    m
}

fn clip_write(text: &str) -> Result<(), String> {
    clip::set_text(clip::WRITE, text.to_owned())
}

/// Selection from the UI's pointer: start (cell, word or line), extend
/// (drag) or clear. Cells are of the visible screen.
#[tauri::command]
fn pane_select(panes: State<'_, Arc<Panes>>, id: u32, op: String, col: u16, row: u16, right: bool) {
    let Some(p) = panes.get(id) else { return };
    match op.as_str() {
        "cell" => p.select_start(col, row, right, SelectKind::Cell),
        "word" => p.select_start(col, row, right, SelectKind::Word),
        "line" => p.select_start(col, row, right, SelectKind::Line),
        "extend" => p.select_extend(col, row, right),
        _ => p.select_clear(),
    }
}

/// Copy the pane's selection to the clipboard. Returns whether there was
/// one. Async, like every clipboard command: off the main thread (see clip).
#[tauri::command(async)]
fn pane_copy(panes: State<'_, Arc<Panes>>, id: u32) -> Result<bool, String> {
    let Some(text) = panes.get(id).and_then(|p| p.selection_text()) else {
        return Ok(false);
    };
    clip::set_text(clip::USER, text)?;
    Ok(true)
}

/// The clipboard's text, for the input bar (which edits it before the
/// shell sees it).
#[tauri::command(async)]
fn clipboard_text() -> Result<String, String> {
    clip::text(clip::USER)
}

/// The clipboard's RGBA image as a PNG.
fn png_bytes(img: &arboard::ImageData) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, img.width as u32, img.height as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().ok()?.write_image_data(&img.bytes).ok()?;
    Some(out)
}

/// What a paste of the clipboard sends: a full-screen app (Claude Code,
/// Grok) gets a copied image as a file path it can attach, ahead of any
/// text (Go suzuri). Reads through clip, so never on the main thread for
/// long; the PNG encode runs on the caller's thread.
fn clipboard_paste_text(p: &Shell) -> Result<String, String> {
    let mut got = clip::paste(clip::USER, p.alt_screen())?;
    if let clip::Paste::Image(img) = &got {
        match png_bytes(img) {
            Some(png) => {
                return Ok(paste::save_image(&std::env::temp_dir(), &png)?
                    .to_string_lossy()
                    .into_owned());
            }
            None => got = clip::Paste::Text(clip::text(clip::USER)?),
        }
    }
    match got {
        clip::Paste::Text(t) => Ok(t),
        clip::Paste::Image(_) => Ok(String::new()),
    }
}

/// Paste text the UI already has into the pane, bracketed when the app
/// asked. Sync, so it stays in order with the keys typed around it. The
/// clipboard's own paste is pane_paste_clipboard (never on the main
/// thread).
#[tauri::command]
fn pane_paste(panes: State<'_, Arc<Panes>>, id: u32, text: String) -> Result<(), String> {
    let Some(p) = panes.get(id) else {
        return Ok(());
    };
    if !text.is_empty() {
        p.paste(&text);
    }
    Ok(())
}

/// Paste the clipboard into the pane (Ctrl+V, right-click, the Edit menu).
/// Async: the clipboard read and an image's PNG encode stay off the main
/// thread.
#[tauri::command(async)]
fn pane_paste_clipboard(panes: State<'_, Arc<Panes>>, id: u32) -> Result<(), String> {
    let Some(p) = panes.get(id) else {
        return Ok(());
    };
    let text = clipboard_paste_text(&p)?;
    if !text.is_empty() {
        p.paste(&text);
    }
    Ok(())
}

#[derive(Deserialize)]
struct MouseIn {
    /// "press", "release", "move", "wheelup", "wheeldown"
    kind: String,
    button: u8,
    /// Motion with a button held: which one.
    held: Option<u8>,
    col: u16,
    row: u16,
    shift: bool,
    alt: bool,
    ctrl: bool,
}

/// A pointer event for the app's mouse modes. Returns whether the app took
/// it; when not, the UI selects or scrolls instead.
#[tauri::command]
fn pane_mouse(panes: State<'_, Arc<Panes>>, id: u32, ev: MouseIn) -> bool {
    let kind = match ev.kind.as_str() {
        "press" => MouseKind::Press,
        "release" => MouseKind::Release,
        "move" => MouseKind::Motion(ev.held),
        "wheelup" => MouseKind::WheelUp,
        "wheeldown" => MouseKind::WheelDown,
        _ => return false,
    };
    let me = MouseEvent {
        kind,
        button: ev.button,
        col: ev.col,
        row: ev.row,
        shift: ev.shift,
        alt: ev.alt,
        ctrl: ev.ctrl,
    };
    panes.get(id).is_some_and(|p| p.mouse(me))
}

#[derive(Serialize)]
struct LinkOut {
    url: String,
    row: u16,
    x0: u16,
    x1: u16,
}

/// The link (OSC 8, a URL or an image file's path in the text) at a visible
/// cell, if any. Async: a path is looked up on disk, off the main thread.
#[tauri::command(async)]
fn pane_link(panes: State<'_, Arc<Panes>>, id: u32, col: u16, row: u16) -> Option<LinkOut> {
    let Link {
        url, row, x0, x1, ..
    } = panes.get(id)?.link_at(col, row)?;
    Some(LinkOut { url, row, x0, x1 })
}

/// Debug builds: the pane's screen and selection, for ui/selftest.js.
#[tauri::command]
fn debug_pane(panes: State<'_, Arc<Panes>>, id: u32) -> Option<(String, Option<String>)> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let p = panes.get(id)?;
    Some((p.screen_text(), p.selection_text()))
}

/// macOS: ⌘C and ⌘V are the Edit menu's Copy and Paste, which act on the
/// webview's own (empty) selection and text field, while the terminal's
/// selection lives in the core. Swap both predefined items for ones that ask
/// the UI to copy the pane's selection or paste into the pane.
#[cfg(target_os = "macos")]
fn install_menu(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem, MenuItemKind};
    let menu = Menu::default(app.handle())?;
    for item in menu.items()? {
        let MenuItemKind::Submenu(sub) = item else {
            continue;
        };
        for (i, it) in sub.items()?.into_iter().enumerate() {
            if let MenuItemKind::Predefined(p) = &it {
                let (id, key) = match p.text()?.as_str() {
                    "Copy" => ("rsz-copy", "CmdOrCtrl+C"),
                    "Paste" => ("rsz-paste", "CmdOrCtrl+V"),
                    _ => continue,
                };
                let ours = MenuItem::with_id(app.handle(), id, p.text()?, true, Some(key))?;
                sub.remove(p)?;
                sub.insert(&ours, i)?;
            }
        }
    }
    app.set_menu(menu)?;
    Ok(())
}

/// Open a link with the system: web, mail and file:// links only. A file
/// link to an app, script or other executable is revealed in the file
/// manager rather than run; the reply then says so for the toast.
#[tauri::command]
fn open_url(url: String) -> Result<Option<String>, String> {
    if !rsz_term::input::openable(&url) {
        return Err(format!(
            "not opening {url}: only http, https, mailto and file links open"
        ));
    }
    if url
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
    {
        // Local paths only: another host would be a network share.
        let Some(path) = rsz_term::input::file_url_path(&url) else {
            return Err(format!("not opening {url}: not a local file"));
        };
        let real = std::fs::canonicalize(&path).map_err(|e| format!("{path}: {e}"))?;
        #[cfg(windows)]
        let real = std::path::PathBuf::from(
            real.to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_string(),
        );
        if runs_when_opened(&path, &real) {
            reveal(&real)?;
            return Ok(Some(format!("revealed {}, not run", real.display())));
        }
        system_open(&real.to_string_lossy())?;
        return Ok(Some(format!("opened {}", real.display())));
    }
    system_open(&url)?;
    Ok(None)
}

/// Why `read_image_file` gave no image: the line to show, or none when the
/// link is not for the image view and opens with `open_url` as any file link
/// does: not an image, too large to show, or on a drive letter or mount that
/// the person gave a share (only a program's own link names one of those; a
/// path in the text is never looked for there).
#[derive(Debug, Serialize, PartialEq)]
struct NoImage {
    line: Option<&'static str>,
}

/// The bytes of the image a `file://` link names, for the large view
/// (ui/images.js). Async: read off the main thread.
#[tauri::command(async)]
fn read_image_file(url: String) -> Result<tauri::ipc::Response, NoImage> {
    image_bytes(&url).map(tauri::ipc::Response::new)
}

fn image_bytes(url: &str) -> Result<Vec<u8>, NoImage> {
    use rsz_term::images::{ImageFileError::*, read_local_image};
    let path = rsz_term::input::file_url_path(url).ok_or(NoImage { line: None })?;
    read_local_image(&path).map_err(|e| NoImage {
        line: match e {
            NotImage | NetworkDrive | TooLarge => None,
            NotLocal => Some("image is not on this computer"),
            Missing => Some("image not found"),
        },
    })
}

/// Whether opening a local file would launch something: an executable
/// extension on the link or its symlink target, a Mac bundle directory, or
/// a file with an exec bit.
fn runs_when_opened(link: &str, real: &std::path::Path) -> bool {
    use rsz_term::input::launches;
    if launches(link) || launches(&real.to_string_lossy()) {
        return true;
    }
    let Ok(meta) = std::fs::metadata(real) else {
        return true;
    };
    if meta.is_dir() {
        // Packages (.app, .xpc, ...) are directories with an extension.
        return cfg!(target_os = "macos") && real.extension().is_some();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return true;
        }
    }
    false
}

/// Show a file selected in Finder / Explorer instead of opening it.
fn reveal(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg("-R").arg(path);
        c
    };
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(format!("/select,{}", path.display()));
        c
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(path.parent().unwrap_or(path));
        c
    };
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

fn system_open(target: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(windows)]
    let mut cmd = {
        // ShellExecute through url.dll: no cmd.exe, so & and ^ in the URL
        // are not shell syntax.
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(target)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[derive(Serialize)]
struct PaneStats {
    id: u32,
    bytes_in: u64,
    feed_ms: f64,
    frames: u64,
    frame_bytes: u64,
    snapshot_ms: f64,
    writes: u64,
}

#[tauri::command]
fn stats(panes: State<'_, Arc<Panes>>) -> Vec<PaneStats> {
    let map = panes.map.lock();
    let mut out: Vec<PaneStats> = map
        .iter()
        .map(|(id, p)| {
            let s = p.stats();
            PaneStats {
                id: *id,
                bytes_in: s.bytes_in,
                feed_ms: s.feed_ns as f64 / 1e6,
                frames: s.frames,
                frame_bytes: s.frame_bytes,
                snapshot_ms: s.snapshot_ns as f64 / 1e6,
                writes: s.writes,
            }
        })
        .collect();
    out.sort_by_key(|p| p.id);
    out
}

/// Bench/dev knobs read by the UI at start (marble's seams on #255).
#[derive(Serialize)]
struct Boot {
    /// Open this many panes at start (RSZ_PANES).
    panes: u32,
    /// Run the in-app input-latency probe (RSZ_BENCH=1).
    bench: bool,
    /// Seconds the probe runs before it reports.
    bench_secs: u32,
    /// "internal": the UI types into the focused pane itself; "external"
    /// (RSZ_BENCH_PROBE=external): something outside sends real keys and
    /// the UI only measures (Windows: the bench script's SendInput).
    bench_probe: String,
    platform: &'static str,
    /// The frame socket: "port/token", or empty with RSZ_TRANSPORT=channel.
    ws: String,
    /// RSZ_TRACE: the UI logs key events too.
    trace: bool,
    /// The home directory, shown as ~ in the input bar's cwd line.
    home: String,
    /// Debug builds: RSZ_UI_TEST names a ui/selftest.js scenario to run.
    ui_test: String,
    /// "gpu": the native painter (gpu.rs; macOS, Settings › Look › Native
    /// painting, on by default). "main": the UI thread paints in
    /// requestAnimationFrame. RSZ_PAINT=worker: an OffscreenCanvas worker
    /// paints. It measured no faster on the Mac or Windows and costs
    /// 65-100 MB (#289), so it is opt-in. RSZ_PAINT=gpu or page overrides
    /// the setting (gpu::mode).
    paint: &'static str,
}

#[tauri::command]
fn boot(panes: State<'_, Arc<Panes>>) -> Boot {
    let n = |k: &str, d: u32| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    Boot {
        panes: n("RSZ_PANES", 1).clamp(1, 16),
        bench: std::env::var("RSZ_BENCH").is_ok_and(|v| v == "1"),
        bench_secs: n("RSZ_BENCH_SECS", 60),
        bench_probe: std::env::var("RSZ_BENCH_PROBE").unwrap_or_else(|_| "internal".into()),
        platform: std::env::consts::OS,
        ws: panes
            .bus
            .as_ref()
            .map(|b| format!("{}/{}", b.port, b.token))
            .unwrap_or_default(),
        trace: std::env::var_os("RSZ_TRACE").is_some(),
        home: std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default(),
        ui_test: if cfg!(debug_assertions) {
            std::env::var("RSZ_UI_TEST").unwrap_or_default()
        } else {
            String::new()
        },
        paint: gpu::current_mode(),
    }
}

/// The UI's latency report: printed and, with RSZ_BENCH_OUT, written as JSON.
#[tauri::command]
fn bench_report(app: tauri::AppHandle, report: serde_json::Value, exit: bool) {
    let text = serde_json::to_string_pretty(&report).unwrap_or_default();
    println!("{text}");
    if let Ok(path) = std::env::var("RSZ_BENCH_OUT") {
        let _ = std::fs::write(path, &text);
    }
    if exit {
        app.exit(0);
    }
}

// ---- appearance: the active Astryx theme's colours (the UI derives them,
// ui/theme_palette.js) and the font settings.

/// The terminal palette the UI derives from the theme (its `terminal`), all
/// `#rrggbb`.
#[derive(Debug, Deserialize)]
struct TerminalLook {
    bg: String,
    fg: String,
    panel: String,
    accent: String,
    ansi: Vec<String>,
}

/// What appearance_set takes: ui/theme_palette.js's deriveLook().
#[derive(Debug, Deserialize)]
struct Look {
    /// The theme's resolved background is dark.
    dark: bool,
    terminal: TerminalLook,
    card: toast_look::CardLook,
}

fn terminal_palette(dark: bool, t: &TerminalLook) -> Result<rsz_term::palette::Palette, String> {
    let c = |name: &str, s: &str| {
        rsz_term::palette::parse_hex(s)
            .ok_or_else(|| format!("terminal {name}: not #rrggbb: {s:?}"))
    };
    if t.ansi.len() != 16 {
        return Err(format!("terminal ansi: {} colours, want 16", t.ansi.len()));
    }
    let mut ansi16 = [(0, 0, 0); 16];
    for (i, s) in t.ansi.iter().enumerate() {
        ansi16[i] = c("ansi", s)?;
    }
    Ok(rsz_term::palette::Palette {
        dark,
        bg: c("bg", &t.bg)?,
        fg: c("fg", &t.fg)?,
        panel: c("panel", &t.panel)?,
        accent: c("accent", &t.accent)?,
        ansi16,
    })
}

/// The active theme's colours, from the UI whenever the theme, its mode or
/// the OS's light/dark (mode System) changes: the terminal palette (every
/// pane repaints when it changed) and the notice cards' look. Before the
/// first call both are Neutral dark (palette::NEUTRAL_DARK, toast_look).
#[tauri::command]
fn appearance_set(panes: State<'_, Arc<Panes>>, look: Look) -> Result<(), String> {
    let pal = terminal_palette(look.dark, &look.terminal)?;
    let cards = toast_look::config_for(&look.card, look.dark)?;
    if rsz_term::palette::set_active(pal) {
        for p in panes.map.lock().values() {
            p.palette_changed(&pal);
        }
    }
    toast::configure(cards);
    Ok(())
}

/// The font defaults for ui/appearance.js; the chosen theme and font come
/// from config_get.
#[tauri::command]
fn appearance() -> serde_json::Value {
    serde_json::json!({
        "default_font_face": config::FONT_FACE_DEFAULT,
        "default_font_size_px": config::FONT_SIZE_DEFAULT,
    })
}

/// UI log line (errors, dev traces) to the app log.
#[tauri::command]
fn ui_log(line: String) {
    log::info!(target: "ui", "{line}");
}

/// Go suzuri subcommands this app does not serve (#330).
const GO_ONLY_SUBCOMMANDS: &[&str] = &["mcp", "workspace-sync", "guest", "chrome"];

fn main() {
    let ctx = tauri::generate_context!();
    let args: Vec<String> = std::env::args().collect();
    if cli::wants_console(&args) {
        cli::attach_parent_console();
    }
    if cli::wants_version(&args) {
        println!("{}", ctx.package_info().version);
        return;
    }
    // The hang watchdog's dump helper (hang.rs): no log, no window, no
    // single-instance hand-off to the app it is dumping.
    if hang::wants_dump(&args) {
        std::process::exit(hang::run_dump(&args[2..]));
    }
    // A kept shell's host (keeper.rs): no log, no window, no Tauri.
    if keeper::host::wants(&args) {
        std::process::exit(keeper::host::run(&args[2..]));
    }
    if notify::wants(&args) {
        std::process::exit(notify::run(&args[2..], ctx));
    }
    // Go suzuri's other subcommands aren't served here (#330: the workspace
    // and its `suzuri mcp` server were dropped). Say so and exit instead of
    // opening a window for a caller that expects a stdio tool.
    if let Some(sub) = args
        .get(1)
        .filter(|a| GO_ONLY_SUBCOMMANDS.contains(&a.as_str()))
    {
        eprintln!("suzuri {sub}: not available in this version of suzuri");
        std::process::exit(2);
    }
    // suzuri.log and the panic hook, before any thread exists.
    applog::init();
    // Panes must not inherit the control API of the suzuri this was started
    // from (a dev build run inside Go suzuri): drop those variables first,
    // before any thread exists. The bridge sets its own per pane.
    for k in bridge::INHERITED {
        // SAFETY: single-threaded here, at the very start of main.
        unsafe { std::env::remove_var(k) };
    }
    // Acks from the socket find their pane through this once it exists.
    static PANES: std::sync::OnceLock<Arc<Panes>> = std::sync::OnceLock::new();
    let on_ack: Arc<dyn Fn(u32, u32) + Send + Sync> = Arc::new(|id, seq| {
        if let Some(p) = PANES.get().and_then(|ps| ps.get(id)) {
            p.ack(seq);
        }
    });
    let bus = (std::env::var("RSZ_TRANSPORT").as_deref() != Ok("channel"))
        .then(|| ws::FrameBus::start(on_ack).expect("frame socket"));
    let keeper_dir =
        keeper::enabled()
            .then(keeper::dir)
            .filter(|d| match rsz_keeper::dir::ensure(d) {
                Ok(()) => true,
                Err(e) => {
                    log::warn!("keeper: off: {e}");
                    false
                }
            });
    let panes = Arc::new(Panes {
        bus,
        keeper: keeper_dir,
        version: ctx.package_info().version.to_string(),
        ..Default::default()
    });
    // New pane ids go above every kept shell's (they are the shells'
    // SUZURI_PANE_ID, and the UI puts those shells back under their own).
    if let Some(d) = &panes.keeper {
        let top = rsz_keeper::dir::list(d).into_iter().max().unwrap_or(0);
        panes.next.store(top, Ordering::Relaxed);
        keeper::prepare(d);
    }
    let _ = PANES.set(Arc::clone(&panes));
    restore::start(Arc::clone(&panes));
    // OSC 52 "?" reads get the clipboard's text, as Go suzuri answered them.
    // The read runs under the pane's engine lock, so it is short and gives
    // an empty answer when the clipboard's owner doesn't answer (clip).
    rsz_term::set_clipboard_reader(|| clip::text(clip::OSC52).ok());
    // The agent bridge (bridge.json + AI control); the app runs without it.
    let bridge = match bridge::Bridge::start(Arc::clone(&panes)) {
        Ok(b) => Some(b),
        Err(e) => {
            log::warn!("bridge: not started: {e}");
            None
        }
    };
    let bridge_setup = bridge.clone();
    let bridge_exit = bridge.clone();
    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default();
    #[cfg(windows)]
    if window::wants_single_instance(
        std::env::var(window::NEW_WINDOW_ENV).ok().as_deref(),
        std::env::var("RSZ_ALLOW_MULTI").ok().as_deref(),
    ) {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            window::focus_main(app)
        }));
    }
    builder
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(move |app| {
            // Windows: no native caption; the tab strip is the title bar and
            // draws its own window buttons (ui/titlebar.js). Done before the
            // window is first shown, so it never flashes a caption. Resize
            // edges, the drop shadow and snapping stay.
            #[cfg(windows)]
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.set_decorations(false);
                let _ = w.set_shadow(true);
            }
            window_state::install(app.handle());
            hang::install(app.handle());
            altmenu::install(app.handle());
            app.manage(notices::Notices::new(app.handle().clone()));
            if let Some(crash) = applog::take_crash(&applog::dir()) {
                log::info!("last run crashed: {}", crash.display());
                let _ = app
                    .state::<notices::Notices>()
                    .post(None, applog::crash_notice(&crash));
            }
            update::start(app.handle());
            caffeine::install(app.handle(), &app.state::<Arc<caffeine::Caffeine>>());
            config::follow(app.handle());
            if let Some(b) = &bridge_setup {
                b.attach(app.handle().clone());
                app.manage(Arc::clone(b));
            }
            #[cfg(target_os = "macos")]
            install_menu(app)?;
            Ok(())
        })
        .on_menu_event(|app, ev| {
            if ev.id() == "rsz-copy" || ev.id() == "rsz-paste" {
                use tauri::Emitter;
                let _ = app.emit(ev.id().as_ref(), ());
            }
        })
        .manage(bridge)
        .manage(panes)
        .manage(gpu::Painters::new(gpu::policy()).with_checks(gpu::checks))
        .manage(update::Pending::default())
        .manage(caffeine::new())
        .invoke_handler(tauri::generate_handler![
            pane_open,
            pane_write,
            pane_reply,
            activity::pane_activity,
            activity::activity_notice,
            pane_submit,
            pane_queue_flush,
            pane_queue_clear,
            pane_resize,
            pane_scroll,
            pane_focus,
            pane_ack,
            pane_redraw,
            rsz_gpu::host::gpu_start,
            rsz_gpu::host::gpu_style,
            rsz_gpu::host::gpu_layout,
            rsz_gpu::host::gpu_visible,
            rsz_gpu::host::gpu_painted_seen,
            rsz_gpu::host::gpu_released,
            rsz_gpu::host::gpu_stop,
            pane_close,
            running::panes_running,
            pane_select,
            pane_copy,
            pane_paste,
            pane_paste_clipboard,
            clipboard_text,
            pane_mouse,
            pane_link,
            open_url,
            read_image_file,
            debug_pane,
            kept_list,
            pane_attach,
            pane_borrow,
            layout_save,
            restore_take,
            restore_adopt,
            restore_forget,
            pane_cell_px,
            notice_toast,
            notice_history,
            notice_read,
            stats,
            config_get,
            config_set,
            config_meta,
            appearance_set,
            boot,
            bench_report,
            ui_log,
            paste::paste_image_save,
            bridge::aicontrol_reply,
            bridge::aicontrol_ready,
            complete::complete_list,
            bridge::pane_lines,
            window::new_window,
            window::app_quit,
            caffeine::caffeine_on,
            caffeine::caffeine_off,
            caffeine::caffeine_toggle,
            caffeine::caffeine_status,
            appearance,
            notes::notes_load,
            notes::notes_save,
            update::update_check,
            update::update_install,
            update::update_offer
        ])
        .build(ctx)
        .expect("build suzuri")
        .run(move |_app, ev| {
            if let tauri::RunEvent::ExitRequested { .. } = ev {
                hang::stop();
                if let Some(r) = restore::get() {
                    r.last_save();
                }
            }
            if let tauri::RunEvent::Exit = ev {
                hang::stop();
                window_state::flush();
                if let Some(r) = restore::get() {
                    r.last_save();
                }
                if let Some(b) = &bridge_exit {
                    b.stop();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_image_link_gives_bytes_or_a_line() {
        use super::{NoImage, image_bytes};
        let name = format!("rsz a#b {}.png", std::process::id());
        let file = std::env::temp_dir().join(name);
        std::fs::write(&file, b"data").unwrap();
        let url = rsz_term::input::file_url(file.to_str().unwrap(), cfg!(windows));
        assert_eq!(image_bytes(&url).unwrap(), b"data");
        std::fs::remove_file(&file).unwrap();
        let line = |url: &str| image_bytes(url).unwrap_err().line;
        assert_eq!(line(&url), Some("image not found"));
        assert_eq!(
            line("file:////server/share/a.png"),
            Some("image is not on this computer")
        );
        // Not for the view: open_url has them, as before.
        assert_eq!(line("file://server/share/a.png"), None);
        assert_eq!(line(&url.replace(".png", ".txt")), None);
        assert_eq!(
            serde_json::to_value(NoImage { line: None }).unwrap(),
            serde_json::json!({ "line": null })
        );
    }

    #[test]
    fn an_ack_before_the_pane_is_in_the_map_is_held_then_handed_over() {
        use super::{get_or_hold, insert_taking_held};
        use parking_lot::Mutex;
        use std::collections::HashMap;
        let map: Mutex<HashMap<u32, &str>> = Mutex::default();
        let held: Mutex<HashMap<u32, Option<u32>>> = Mutex::default();
        // Panes 7, 8 and 9 are opening.
        for id in [7, 8, 9] {
            held.lock().insert(id, None);
        }
        // The painter acks frames 1 and 2 while the shell is starting.
        assert_eq!(get_or_hold(&map, &held, 7, 1), None);
        assert_eq!(get_or_hold(&map, &held, 7, 2), None);
        // Another pane's ack is its own.
        assert_eq!(get_or_hold(&map, &held, 8, 5), None);
        // The shell is up: the latest held ack comes with it, once.
        assert_eq!(insert_taking_held(&map, &held, 7, "seven"), Some(2));
        assert_eq!(held.lock().get(&7), None);
        // From now on acks go straight to the pane.
        assert_eq!(get_or_hold(&map, &held, 7, 3), Some("seven"));
        assert_eq!(held.lock().get(&7), None);
        assert_eq!(insert_taking_held(&map, &held, 8, "eight"), Some(5));
        assert_eq!(insert_taking_held(&map, &held, 9, "nine"), None);
        assert!(held.lock().is_empty());
    }

    #[test]
    fn a_late_ack_for_a_gone_pane_is_not_kept() {
        use super::{get_or_hold, insert_taking_held};
        use parking_lot::Mutex;
        use std::collections::HashMap;
        let map: Mutex<HashMap<u32, &str>> = Mutex::default();
        let held: Mutex<HashMap<u32, Option<u32>>> = Mutex::default();
        // Pane 7 opened and has gone (out of both): the painter's late
        // report of its last frame is dropped, not held.
        assert_eq!(get_or_hold(&map, &held, 7, 40), None);
        assert!(held.lock().is_empty());
        // A pane opening later under the same id (a kept shell attached
        // again) starts clean, with no stale seq.
        held.lock().insert(7, None);
        assert_eq!(insert_taking_held(&map, &held, 7, "seven"), None);
    }

    #[test]
    fn a_split_runs_the_program_it_split_from() {
        let v = |s: &str| Some(vec![s.to_string()]);
        // A split (no profile named): the source pane's program beats the active profile's.
        assert_eq!(
            super::launch_command(None, None, false, v("pwsh"), v("zsh")),
            v("pwsh")
        );
        // A source on the login shell: the active profile's, as before.
        assert_eq!(
            super::launch_command(None, None, false, None, v("zsh")),
            v("zsh")
        );
        // A named profile (New tab: X) wins over what it split from.
        assert_eq!(
            super::launch_command(None, None, true, v("pwsh"), v("fish")),
            v("fish")
        );
        assert_eq!(
            super::launch_command(None, None, true, v("pwsh"), None),
            None
        );
        // An explicit command and RSZ_CMD win over both.
        assert_eq!(
            super::launch_command(v("top"), v("bench"), false, v("pwsh"), None),
            v("top")
        );
        assert_eq!(
            super::launch_command(None, v("bench"), false, v("pwsh"), None),
            v("bench")
        );
    }
}
