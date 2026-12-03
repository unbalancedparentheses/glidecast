//! The niri side: what's on the desktop, from niri's event stream, and actions sent back.
//! With a glidecast server that offers it (video), both go over the QUIC connection: the
//! server talks to niri's socket, an action is one message. Otherwise (a server without
//! niri's socket, or GLIDECAST_NIRI_SSH=1), over ssh: one
//! long-lived `niri msg -j event-stream`, and a `niri msg action` per action. niri doesn't say where a tiled window sits on the
//! screen (tile_pos_in_workspace_view is null for them), so to show one, glidecast focuses it
//! and has niri centre its column: then it's in the middle, as wide as its tile.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde::Deserialize;

#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub workspace: Option<u64>,
    /// pos_in_scrolling_layout's column; usize::MAX for floating windows, so they sort last.
    pub column: usize,
    pub row: usize,
    /// The tile's size, in the output's logical pixels.
    pub width: f64,
    pub height: f64,
    /// The window's own size, and where it sits in its tile.
    pub window_size: (f64, f64),
    pub offset_in_tile: (f64, f64),
    /// Where its tile is on the output (niri says so only for floating windows).
    pub tile_pos: Option<(f64, f64)>,
    pub floating: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Workspace {
    pub id: u64,
    pub idx: u64,
    pub name: Option<String>,
    pub output: String,
    /// Shown on its output.
    pub active: bool,
    /// Shown, and its output has focus.
    pub focused: bool,
}

impl Workspace {
    /// What `niri msg action focus-workspace` takes: the name when it has one.
    pub fn reference(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.idx.to_string())
    }
    pub fn label(&self) -> String {
        self.reference()
    }
}

// The event stream's JSON, as much of it as glidecast reads.

#[derive(Deserialize, Default, Clone, Copy)]
pub struct Layout {
    pos_in_scrolling_layout: Option<(usize, usize)>,
    tile_size: Option<(f64, f64)>,
    #[serde(default)]
    window_size: Option<(f64, f64)>,
    #[serde(default)]
    tile_pos_in_workspace_view: Option<(f64, f64)>,
    #[serde(default)]
    window_offset_in_tile: Option<(f64, f64)>,
}

#[derive(Deserialize)]
pub struct WindowJson {
    id: u64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    workspace_id: Option<u64>,
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    is_floating: bool,
    #[serde(default)]
    layout: Layout,
}

#[derive(Deserialize)]
pub struct WorkspaceJson {
    id: u64,
    idx: u64,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    is_active: bool,
    #[serde(default)]
    is_focused: bool,
}

/// The events glidecast follows. Others fail to parse and are skipped.
#[derive(Deserialize)]
pub enum Event {
    WindowsChanged { windows: Vec<WindowJson> },
    WindowOpenedOrChanged { window: WindowJson },
    WindowClosed { id: u64 },
    WindowFocusChanged { id: Option<u64> },
    WindowLayoutsChanged { changes: Vec<(u64, Layout)> },
    WorkspacesChanged { workspaces: Vec<WorkspaceJson> },
    WorkspaceActivated { id: u64, focused: bool },
}

impl Event {
    pub fn parse(line: &str) -> Option<Event> {
        serde_json::from_str(line).ok()
    }
}

impl From<WindowJson> for Window {
    fn from(d: WindowJson) -> Self {
        let (column, row) = d.layout.pos_in_scrolling_layout.unwrap_or((usize::MAX, 0));
        let (width, height) = d.layout.tile_size.unwrap_or((0.0, 0.0));
        Window {
            id: d.id,
            title: d.title.unwrap_or_default(),
            app_id: d.app_id.unwrap_or_default(),
            workspace: d.workspace_id,
            column,
            row,
            width,
            height,
            window_size: d.layout.window_size.unwrap_or((width, height)),
            offset_in_tile: d.layout.window_offset_in_tile.unwrap_or_default(),
            tile_pos: d.layout.tile_pos_in_workspace_view,
            floating: d.is_floating,
        }
    }
}

/// What niri has told us so far.
#[derive(Default)]
pub struct State {
    pub windows: HashMap<u64, Window>,
    pub workspaces: HashMap<u64, Workspace>,
    pub focused: Option<u64>,
}

impl State {
    /// Apply one event. Returns the newly focused window when focus moved.
    pub fn apply(&mut self, ev: Event) -> Option<u64> {
        let old = self.focused;
        match ev {
            Event::WindowsChanged { windows } => {
                self.windows.clear();
                for d in windows {
                    if d.is_focused {
                        self.focused = Some(d.id);
                    }
                    self.windows.insert(d.id, d.into());
                }
            }
            Event::WindowOpenedOrChanged { window } => {
                if window.is_focused {
                    self.focused = Some(window.id);
                }
                self.windows.insert(window.id, window.into());
            }
            Event::WindowClosed { id } => {
                self.windows.remove(&id);
            }
            Event::WindowFocusChanged { id } => self.focused = id,
            Event::WindowLayoutsChanged { changes } => {
                for (id, l) in changes {
                    let Some(w) = self.windows.get_mut(&id) else {
                        continue;
                    };
                    if let Some((c, r)) = l.pos_in_scrolling_layout {
                        (w.column, w.row) = (c, r);
                    }
                    if let Some((width, height)) = l.tile_size {
                        (w.width, w.height) = (width, height);
                    }
                    if let Some(size) = l.window_size {
                        w.window_size = size;
                    }
                    if let Some(o) = l.window_offset_in_tile {
                        w.offset_in_tile = o;
                    }
                    w.tile_pos = l.tile_pos_in_workspace_view;
                }
            }
            Event::WorkspacesChanged { workspaces } => {
                self.workspaces = workspaces
                    .into_iter()
                    .map(|d| {
                        let ws = Workspace {
                            id: d.id,
                            idx: d.idx,
                            name: d.name,
                            output: d.output.unwrap_or_default(),
                            active: d.is_active,
                            focused: d.is_focused,
                        };
                        (d.id, ws)
                    })
                    .collect();
            }
            Event::WorkspaceActivated { id, focused } => {
                // It replaces the one shown on its output; with focus, it takes focus from all.
                let out = self.workspaces.get(&id)?.output.clone();
                for (k, w) in self.workspaces.iter_mut() {
                    if w.output == out {
                        w.active = *k == id;
                    }
                    if focused {
                        w.focused = *k == id;
                    }
                }
            }
        }
        self.focused.filter(|f| Some(*f) != old)
    }

    /// The window `spec` names: its niri id, else an app id equal to it, else a title that
    /// contains it (case aside); among several, the focused one, else the lowest id.
    pub fn find(&self, spec: &str) -> Option<u64> {
        if let Ok(id) = spec.parse::<u64>()
            && self.windows.contains_key(&id)
        {
            return Some(id);
        }
        let lower = spec.to_lowercase();
        let pick = |m: Vec<u64>| {
            m.iter()
                .copied()
                .find(|id| Some(*id) == self.focused)
                .or_else(|| m.iter().copied().min())
        };
        let by_app: Vec<u64> = self
            .windows
            .values()
            .filter(|w| w.app_id.eq_ignore_ascii_case(spec))
            .map(|w| w.id)
            .collect();
        if !by_app.is_empty() {
            return pick(by_app);
        }
        pick(
            self.windows
                .values()
                .filter(|w| w.title.to_lowercase().contains(&lower))
                .map(|w| w.id)
                .collect(),
        )
    }

    /// By output, then position on it.
    pub fn sorted_workspaces(&self) -> Vec<Workspace> {
        let mut v: Vec<_> = self.workspaces.values().cloned().collect();
        v.sort_by(|a, b| (&a.output, a.idx).cmp(&(&b.output, b.idx)));
        v
    }

    /// The focused output's workspace's windows, left to right (floating ones last).
    pub fn columns(&self) -> Vec<Window> {
        let ws = self
            .workspaces
            .values()
            .find(|w| w.focused)
            .or_else(|| self.workspaces.values().find(|w| w.active));
        let Some(ws) = ws else { return vec![] };
        let mut v: Vec<_> = self
            .windows
            .values()
            .filter(|w| w.workspace == Some(ws.id))
            .cloned()
            .collect();
        v.sort_by_key(|w| (w.column, w.row, w.id));
        v
    }
}

/// The desktop's niri, through the server or over ssh.
pub struct Niri {
    host: String,
    /// GLIDECAST_DRY=1: actions are printed, not run (they change the desktop's state).
    dry: bool,
    stop: Arc<AtomicBool>,
    stream: Arc<Mutex<Option<Child>>>,
    /// Requests (JSON) through the server; its events then come without `start`'s ssh.
    remote: Option<Box<dyn Fn(String)>>,
}

/// An action as `niri msg action` takes it, as a JSON request for niri's socket (the ones
/// glidecast sends).
fn request(args: &[&str]) -> Option<String> {
    use serde_json::json;
    let action = match args {
        ["focus-window", "--id", id] => json!({ "FocusWindow": { "id": id.parse::<u64>().ok()? } }),
        ["center-column"] => json!({ "CenterColumn": {} }),
        ["set-window-width", "--id", id, px] => json!({ "SetWindowWidth": {
            "id": id.parse::<u64>().ok()?, "change": { "SetFixed": px.parse::<i32>().ok()? } } }),
        ["set-window-height", "--id", id, px] => json!({ "SetWindowHeight": {
            "id": id.parse::<u64>().ok()?, "change": { "SetFixed": px.parse::<i32>().ok()? } } }),
        ["focus-workspace", r] => {
            let reference = match r.parse::<u8>() {
                Ok(i) => json!({ "Index": i }),
                Err(_) => json!({ "Name": r }),
            };
            json!({ "FocusWorkspace": { "reference": reference } })
        }
        _ => return None,
    };
    Some(json!({ "Action": action }).to_string())
}

/// Quote for a POSIX shell: a workspace name may have spaces or quotes.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A command for the desktop's login shell (fish there), through sh so the niri socket can be
/// found: a Tailscale SSH login doesn't have NIRI_SOCKET.
fn remote(script: &str) -> String {
    let pre = "export NIRI_SOCKET=$(ls /run/user/$(id -u)/niri.*.sock | head -1); ";
    format!("sh -c {}", quote(&format!("{pre}{script}")))
}

impl Niri {
    pub fn new(host: String, dry: bool) -> Self {
        Niri {
            host,
            dry,
            stop: Arc::default(),
            stream: Arc::default(),
            remote: None,
        }
    }

    /// Through the server: requests go to `send`; the events come from the connection.
    pub fn through(&mut self, send: impl Fn(String) + 'static) {
        self.remote = Some(Box::new(send));
    }

    fn ssh(host: &str, script: &str) -> Command {
        let mut c = Command::new("ssh");
        c.args(["-o", "ConnectTimeout=5", "-o", "ServerAliveInterval=15"]);
        // Its own shared connection, opened by the event stream: a jump to a window then costs
        // a round trip, not a new Tailscale SSH login. Given here, not left to ~/.ssh/config,
        // where for the desktop it would get in the way of nix's ssh-ng store copies. Windows'
        // OpenSSH has no connection sharing.
        #[cfg(unix)]
        c.args([
            "-o",
            "ControlMaster=auto",
            "-o",
            "ControlPath=~/.ssh/glidecast-%C",
            "-o",
            "ControlPersist=60",
        ]);
        c.arg(host).arg(remote(script));
        c.stdin(Stdio::null()).stderr(Stdio::null());
        c
    }

    /// Follow the event stream on a thread, `on_event` for each event, until [`Niri::stop`].
    /// Dropped (sleep, network): try again in a while.
    pub fn start(&self, on_event: impl Fn(Event) + Send + 'static) {
        if self.remote.is_some() {
            return; // the server sends them
        }
        let (host, stop, slot) = (self.host.clone(), self.stop.clone(), self.stream.clone());
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let child = Self::ssh(&host, "exec niri msg -j event-stream")
                    .stdout(Stdio::piped())
                    .spawn();
                if let Ok(mut child) = child {
                    let out = child.stdout.take().expect("piped stdout");
                    *slot.lock().unwrap() = Some(child);
                    for line in BufReader::new(out).lines() {
                        let Ok(line) = line else { break };
                        if let Some(ev) = Event::parse(&line) {
                            on_event(ev);
                        }
                    }
                    if let Some(mut c) = slot.lock().unwrap().take() {
                        let _ = c.wait();
                    }
                }
                for _ in 0..50 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        });
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut c) = self.stream.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// `niri msg action ARGS`, one after the other: through the server, or in one ssh.
    pub fn actions(&self, list: &[&[&str]]) {
        if let Some(send) = &self.remote {
            for a in list {
                let Some(json) = request(a) else { continue };
                if self.dry {
                    eprintln!("niri (dry, not sent): {json}");
                } else {
                    send(json);
                }
            }
            return;
        }
        let script = list
            .iter()
            .map(|a| {
                let args: Vec<_> = a.iter().map(|s| quote(s)).collect();
                format!("niri msg action {}", args.join(" "))
            })
            .collect::<Vec<_>>()
            .join("; ");
        if self.dry {
            eprintln!("niri (dry, not run): {script}");
            return;
        }
        let Ok(mut child) = Self::ssh(&self.host, &script).stdout(Stdio::null()).spawn() else {
            return;
        };
        // Reaped on a thread of its own, so it never lingers as a zombie.
        thread::spawn(move || child.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(s: &mut State, line: &str) -> Option<u64> {
        s.apply(Event::parse(line).expect(line))
    }

    const WORKSPACES: &str = r#"{"WorkspacesChanged":{"workspaces":[
        {"id":5,"idx":2,"name":null,"output":"DP-1","is_urgent":false,"is_active":false,"is_focused":false,"active_window_id":null},
        {"id":4,"idx":1,"name":"web","output":"DP-1","is_urgent":false,"is_active":true,"is_focused":true,"active_window_id":11},
        {"id":9,"idx":1,"name":null,"output":"HDMI-A-1","is_urgent":false,"is_active":true,"is_focused":false,"active_window_id":null}]}}"#;

    const WINDOWS: &str = r#"{"WindowsChanged":{"windows":[
        {"id":11,"title":"mail","app_id":"firefox","pid":1,"workspace_id":4,"is_focused":true,"is_floating":false,"is_urgent":false,
         "layout":{"pos_in_scrolling_layout":[2,1],"tile_size":[1280.0,1400.0],"window_size":[1270,1390],"tile_pos_in_workspace_view":null,"window_offset_in_tile":[5.0,5.0]}},
        {"id":12,"title":"","app_id":"foot","pid":2,"workspace_id":4,"is_focused":false,"is_floating":false,"is_urgent":false,
         "layout":{"pos_in_scrolling_layout":[1,1],"tile_size":[800.0,1400.0],"window_size":[790,1390],"tile_pos_in_workspace_view":null,"window_offset_in_tile":[5.0,5.0]}},
        {"id":13,"title":"float","app_id":"pavucontrol","pid":3,"workspace_id":4,"is_focused":false,"is_floating":true,"is_urgent":false,
         "layout":{"pos_in_scrolling_layout":null,"tile_size":[400.0,300.0],"window_size":[400,300],"tile_pos_in_workspace_view":[10.0,10.0],"window_offset_in_tile":[0.0,0.0]}},
        {"id":14,"title":"other","app_id":"x","pid":4,"workspace_id":5,"is_focused":false,"is_floating":false,"is_urgent":false,"layout":{}}]}}"#;

    fn desktop() -> State {
        let mut s = State::default();
        feed(&mut s, WORKSPACES);
        assert_eq!(feed(&mut s, WINDOWS), Some(11));
        s
    }

    #[test]
    fn workspaces_by_output_then_index() {
        let s = desktop();
        let order: Vec<_> = s.sorted_workspaces().iter().map(|w| w.id).collect();
        assert_eq!(order, [4, 5, 9]);
        assert_eq!(s.workspaces[&4].reference(), "web");
        assert_eq!(s.workspaces[&5].reference(), "2");
    }

    #[test]
    fn columns_left_to_right_floating_last() {
        let s = desktop();
        let ids: Vec<_> = s.columns().iter().map(|w| w.id).collect();
        assert_eq!(ids, [12, 11, 13]);
        assert_eq!(s.windows[&11].width, 1280.0);
    }

    #[test]
    fn focus_and_layout_changes() {
        let mut s = desktop();
        assert_eq!(
            feed(&mut s, r#"{"WindowFocusChanged":{"id":12}}"#),
            Some(12)
        );
        assert_eq!(feed(&mut s, r#"{"WindowFocusChanged":{"id":12}}"#), None);
        feed(
            &mut s,
            r#"{"WindowLayoutsChanged":{"changes":[[11,{"pos_in_scrolling_layout":[1,1],"tile_size":[640.0,1400.0]}],[99,{}]]}}"#,
        );
        assert_eq!((s.windows[&11].column, s.windows[&11].width), (1, 640.0));
        feed(&mut s, r#"{"WindowClosed":{"id":12}}"#);
        assert!(!s.windows.contains_key(&12));
    }

    #[test]
    fn activating_a_workspace() {
        let mut s = desktop();
        feed(&mut s, r#"{"WorkspaceActivated":{"id":5,"focused":true}}"#);
        assert!(s.workspaces[&5].active && s.workspaces[&5].focused);
        assert!(!s.workspaces[&4].active && !s.workspaces[&4].focused);
        // Another output's workspace stays shown there.
        assert!(s.workspaces[&9].active);
        let ids: Vec<_> = s.columns().iter().map(|w| w.id).collect();
        assert_eq!(ids, [14]);
    }

    #[test]
    fn windows_named_on_the_command_line() {
        let s = desktop();
        assert_eq!(s.find("12"), Some(12));
        assert_eq!(s.find("FOOT"), Some(12)); // an app id
        assert_eq!(s.find("Mai"), Some(11)); // part of a title
        assert_eq!(s.find("o"), Some(13)); // "float", "other": the lowest id
        assert_eq!(s.find("nothing"), None);
        let f = &s.windows[&13];
        assert!(f.floating);
        assert_eq!(f.tile_pos, Some((10.0, 10.0)));
        assert_eq!(s.windows[&11].window_size, (1270.0, 1390.0));
        assert_eq!(s.windows[&11].offset_in_tile, (5.0, 5.0));
    }

    #[test]
    fn other_events_are_skipped() {
        assert!(Event::parse(r#"{"KeyboardLayoutsChanged":{"keyboard_layouts":{}}}"#).is_none());
        assert!(Event::parse("not json").is_none());
    }

    #[test]
    fn requests_for_the_socket() {
        assert_eq!(
            request(&["focus-window", "--id", "7"]).unwrap(),
            r#"{"Action":{"FocusWindow":{"id":7}}}"#
        );
        assert_eq!(
            request(&["center-column"]).unwrap(),
            r#"{"Action":{"CenterColumn":{}}}"#
        );
        assert_eq!(
            request(&["set-window-width", "--id", "7", "800"]).unwrap(),
            r#"{"Action":{"SetWindowWidth":{"change":{"SetFixed":800},"id":7}}}"#
        );
        assert_eq!(
            request(&["focus-workspace", "2"]).unwrap(),
            r#"{"Action":{"FocusWorkspace":{"reference":{"Index":2}}}}"#
        );
        assert_eq!(
            request(&["focus-workspace", "web"]).unwrap(),
            r#"{"Action":{"FocusWorkspace":{"reference":{"Name":"web"}}}}"#
        );
    }

    #[test]
    fn remote_quoting() {
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert!(remote("niri msg action focus-workspace 'a b'").starts_with("sh -c 'export"));
    }
}
