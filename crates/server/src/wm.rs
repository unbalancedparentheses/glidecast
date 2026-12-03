//! The window manager, for the client: niri's IPC socket, spoken to directly (JSON, a line
//! each way; no `niri msg` process). The client's requests come on the control stream and
//! are answered there; niri's event stream goes to the client on a stream of its own. Over
//! ssh, as the client did before, every action cost a remote command and a round trip
//! through the ssh multiplexer (150 ms at 75 ms RTT); here it is one QUIC message.
//!
//! Only niri, only the compositor being captured (the socket named after its
//! WAYLAND_DISPLAY), and only the requests in [`allowed`]: a client already types into the
//! desktop, but `Spawn` and the like need not be one JSON message away.

use std::collections::HashMap;
use std::path::PathBuf;

use glidecast_net::{self as net, quinn};
use glidecast_proto::wire::{Msg, StreamKind};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// niri's socket for the compositor this server captures: `$NIRI_SOCKET`, or
/// `$XDG_RUNTIME_DIR/niri.$WAYLAND_DISPLAY.*.sock`. A socket of another session (a niri
/// that isn't the compositor captured) doesn't count.
pub fn socket() -> Option<PathBuf> {
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    let ours = |p: &PathBuf| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&format!("niri.{display}.")) && n.ends_with(".sock"))
    };
    if let Some(p) = std::env::var_os("NIRI_SOCKET").map(PathBuf::from)
        && ours(&p)
        && p.exists()
    {
        return Some(p);
    }
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(ours)
}

/// Read-only requests, allowed even to a view-only client.
const QUERIES: &[&str] = &[
    "Version",
    "Outputs",
    "Workspaces",
    "Windows",
    "FocusedOutput",
    "FocusedWindow",
];

/// Actions a client may ask for: moving the focus and the view, and a window's size (a single
/// window's Mac window resized: its width, and a floating one's height), nothing that runs
/// anything or changes the configuration.
const ACTIONS: &[&str] = &[
    "SetWindowWidth",
    "SetWindowHeight",
    "FocusWindow",
    "FocusWorkspace",
    "FocusWorkspaceUp",
    "FocusWorkspaceDown",
    "FocusColumnLeft",
    "FocusColumnRight",
    "CenterColumn",
    "CenterWindow",
];

/// Whether a request (JSON) may go to niri; `view_only` allows queries only.
pub fn allowed(json: &str, view_only: bool) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return false;
    };
    match &v {
        serde_json::Value::String(q) => QUERIES.contains(&q.as_str()),
        serde_json::Value::Object(m) if !view_only && m.len() == 1 => m
            .get("Action")
            .and_then(|a| a.as_object())
            .is_some_and(|a| a.len() == 1 && a.keys().all(|k| ACTIONS.contains(&k.as_str()))),
        _ => false,
    }
}

/// One connection to niri for requests, kept open (niri answers each line with a line).
pub struct Requests {
    path: PathBuf,
    conn: Option<BufReader<UnixStream>>,
}

impl Requests {
    pub fn new(path: PathBuf) -> Requests {
        Requests { path, conn: None }
    }

    /// niri's answer to `json` (one line), or an error as niri would put it.
    pub async fn ask(&mut self, json: &str) -> String {
        for _ in 0..2 {
            if self.conn.is_none() {
                match UnixStream::connect(&self.path).await {
                    Ok(s) => self.conn = Some(BufReader::new(s)),
                    Err(e) => return error(&format!("niri: {e}")),
                }
            }
            let c = self.conn.as_mut().unwrap();
            let mut reply = String::new();
            let ok = c
                .get_mut()
                .write_all(format!("{json}\n").as_bytes())
                .await
                .is_ok()
                && c.read_line(&mut reply).await.is_ok_and(|n| n > 0);
            if ok {
                return reply.trim_end().to_string();
            }
            self.conn = None; // niri restarted, say: once more on a new connection
        }
        error("niri: no answer")
    }
}

/// niri's answer to `json` on a connection of its own, blocking (the input thread, which has
/// no runtime), parsed; None if niri doesn't answer within a second.
pub fn ask_blocking(path: &std::path::Path, json: &str) -> Option<serde_json::Value> {
    use std::io::{BufRead, Write};
    let s = std::os::unix::net::UnixStream::connect(path).ok()?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(1)))
        .ok()?;
    s.set_write_timeout(Some(std::time::Duration::from_secs(1)))
        .ok()?;
    (&s).write_all(format!("{json}\n").as_bytes()).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(&s).read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

/// `{"Err": msg}`, as niri says it.
pub fn error(msg: &str) -> String {
    serde_json::json!({ "Err": msg }).to_string()
}

/// niri's event stream to the client, a message per line, until either side ends.
/// Told the id of the workspace now active on the output followed.
pub type OnWorkspace = Box<dyn Fn(u64) + Send + Sync>;

/// niri's events to the client, as they come. `track`: an output's name, and where to keep
/// what to call with the id of the workspace active on it whenever it says (the picture
/// cache, feature::STASH).
pub async fn events(
    path: PathBuf,
    conn: quinn::Connection,
    track: Option<(String, OnWorkspace)>,
    places: Option<std::sync::Arc<crate::place::Places>>,
) -> Result<(), String> {
    let mut workspaces = Workspaces::default();
    let s = UnixStream::connect(&path)
        .await
        .map_err(|e| format!("niri: {e}"))?;
    let mut s = BufReader::new(s);
    s.get_mut()
        .write_all(b"\"EventStream\"\n")
        .await
        .map_err(|e| e.to_string())?;
    let mut line = String::new();
    s.read_line(&mut line).await.map_err(|e| e.to_string())?; // {"Ok":"Handled"}
    let mut out = conn.open_uni().await.map_err(|e| e.to_string())?;
    out.write_all(&[StreamKind::WindowManager as u8])
        .await
        .map_err(|e| e.to_string())?;
    let mut out = Some(out);
    loop {
        line.clear();
        if s.read_line(&mut line).await.map_err(|e| e.to_string())? == 0 {
            return Err("niri closed its event stream".into());
        }
        if let Some((output, on)) = &track
            && let Some(id) = workspaces.event(line.trim_end(), output)
        {
            on(id);
        }
        if let Some(p) = &places {
            p.event(line.trim_end());
        }
        // A client that stopped reading them (the probe) doesn't stop the tracking.
        if let Some(o) = &mut out {
            let m = Msg::NiriEvent(line.trim_end().to_string());
            if let Err(e) = net::write_msg(o, &m).await {
                if track.is_none() {
                    return Err(e.to_string());
                }
                out = None;
            }
        }
    }
}

/// The niri window a process belongs to (a notification's sender): the window of `pid` or
/// of its nearest ancestor that has one (notify-send in a terminal: the terminal's). A
/// program inside tmux descends from the tmux server, not the terminal: then the window is
/// that of a tmux client attached to the pane's session. A sender already gone (and its
/// parent with it) has none.
pub async fn window_of_pid(pid: u32) -> Option<u64> {
    // First, while they are still there (notify-send is gone as soon as it is answered).
    let line = ancestry(pid);
    let reply = Requests::new(socket()?).ask("\"Windows\"").await;
    let v: serde_json::Value = serde_json::from_str(&reply).ok()?;
    let windows: HashMap<u32, u64> = v["Ok"]["Windows"]
        .as_array()?
        .iter()
        .filter_map(|w| Some((u32::try_from(w["pid"].as_u64()?).ok()?, w["id"].as_u64()?)))
        .collect();
    if let Some(id) = line.iter().find_map(|p| windows.get(p)) {
        return Some(*id);
    }
    let client = tokio::task::spawn_blocking(move || tmux_client(&line))
        .await
        .ok()??;
    ancestry(client)
        .iter()
        .find_map(|p| windows.get(p))
        .copied()
}

/// `pid` and its ancestors, up to (not including) init.
fn ancestry(pid: u32) -> Vec<u32> {
    let mut line = vec![pid];
    while line.len() < 64 {
        let Some(p) = parent(*line.last().unwrap()).filter(|&p| p > 1) else {
            break;
        };
        line.push(p);
    }
    line
}

fn parent(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // pid (comm) state ppid …; comm may hold spaces and parentheses.
    stat[stat.rfind(')')? + 1..]
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// A tmux client attached to the session of the pane one of `line` runs in.
fn tmux_client(line: &[u32]) -> Option<u32> {
    let tmux = |args: &[&str]| -> Vec<(u32, String)> {
        std::process::Command::new("tmux")
            .args(args)
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| {
                        let (p, s) = l.split_once(' ')?;
                        Some((p.parse().ok()?, s.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let panes = tmux(&["list-panes", "-a", "-F", "#{pane_pid} #{session_id}"]);
    let session = panes.iter().find(|(p, _)| line.contains(p))?.1.clone();
    tmux(&["list-clients", "-F", "#{client_pid} #{session_id}"])
        .into_iter()
        .find(|(_, s)| *s == session)
        .map(|(p, _)| p)
}

/// Which workspace is on which output, from niri's events.
#[derive(Default)]
struct Workspaces {
    output_of: HashMap<u64, String>,
}

impl Workspaces {
    /// An event line: the workspace now active on `output`, if it says.
    fn event(&mut self, line: &str, output: &str) -> Option<u64> {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        if let Some(list) = v["WorkspacesChanged"]["workspaces"].as_array() {
            self.output_of.clear();
            let mut active = None;
            for w in list {
                let (Some(id), Some(o)) = (w["id"].as_u64(), w["output"].as_str()) else {
                    continue;
                };
                self.output_of.insert(id, o.to_string());
                if o == output && w["is_active"].as_bool() == Some(true) {
                    active = Some(id);
                }
            }
            return active;
        }
        let id = v["WorkspaceActivated"]["id"].as_u64()?;
        (self.output_of.get(&id).map(String::as_str) == Some(output)).then_some(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_the_workspace_on_an_output() {
        let mut w = Workspaces::default();
        let changed = r#"{"WorkspacesChanged":{"workspaces":[
            {"id":1,"idx":1,"name":null,"output":"DP-1","is_urgent":false,"is_active":true,"is_focused":true,"active_window_id":null},
            {"id":2,"idx":2,"name":null,"output":"DP-1","is_urgent":false,"is_active":false,"is_focused":false,"active_window_id":null},
            {"id":7,"idx":1,"name":null,"output":"HDMI-A-1","is_urgent":false,"is_active":true,"is_focused":false,"active_window_id":null}]}}"#;
        assert_eq!(w.event(changed, "DP-1"), Some(1));
        assert_eq!(
            w.event(r#"{"WorkspaceActivated":{"id":2,"focused":true}}"#, "DP-1"),
            Some(2)
        );
        // Another output's workspace, or another event: nothing.
        assert_eq!(
            w.event(r#"{"WorkspaceActivated":{"id":7,"focused":true}}"#, "DP-1"),
            None
        );
        assert_eq!(w.event(r#"{"WindowFocusChanged":{"id":3}}"#, "DP-1"), None);
    }

    #[test]
    fn ancestors() {
        let me = std::process::id();
        let line = ancestry(me);
        assert_eq!(line[0], me);
        assert_eq!(line.get(1).copied(), parent(me).filter(|&p| p > 1));
    }

    #[test]
    fn only_some_requests() {
        assert!(allowed(r#""Version""#, true));
        assert!(allowed(r#"{"Action":{"FocusWindow":{"id":3}}}"#, false));
        assert!(allowed(r#"{"Action":{"CenterColumn":{}}}"#, false));
        assert!(allowed(
            r#"{"Action":{"SetWindowWidth":{"id":3,"change":{"SetFixed":800}}}}"#,
            false
        ));
        assert!(!allowed(r#"{"Action":{"CenterColumn":{}}}"#, true)); // view-only
        assert!(!allowed(
            r#"{"Action":{"Spawn":{"command":["sh"]}}}"#,
            false
        ));
        assert!(!allowed(
            r#"{"Action":{"Quit":{"skip_confirmation":true}}}"#,
            false
        ));
        assert!(!allowed(r#""EventStream""#, false));
        assert!(!allowed("not json", false));
    }
}
