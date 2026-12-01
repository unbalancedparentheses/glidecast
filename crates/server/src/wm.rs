//! The window manager, for the client: niri's IPC socket, spoken to directly (JSON, a line
//! each way; no `niri msg` process). The client's requests come on the control stream and
//! are answered there; niri's event stream goes to the client on a stream of its own. Over
//! ssh, as the client did before, every action cost a remote command and a round trip
//! through the ssh multiplexer (150 ms at 75 ms RTT); here it is one QUIC message.
//!
//! Only niri, only the compositor being captured (the socket named after its
//! WAYLAND_DISPLAY), and only the requests in [`allowed`]: a client already types into the
//! desktop, but `Spawn` and the like need not be one JSON message away.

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

/// Actions a client may ask for: moving the focus and the view, nothing that runs anything
/// or changes the configuration.
const ACTIONS: &[&str] = &[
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

/// `{"Err": msg}`, as niri says it.
pub fn error(msg: &str) -> String {
    serde_json::json!({ "Err": msg }).to_string()
}

/// niri's event stream to the client, a message per line, until either side ends.
pub async fn events(path: PathBuf, conn: quinn::Connection) -> Result<(), String> {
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
    loop {
        line.clear();
        if s.read_line(&mut line).await.map_err(|e| e.to_string())? == 0 {
            return Err("niri closed its event stream".into());
        }
        let m = Msg::NiriEvent(line.trim_end().to_string());
        net::write_msg(&mut out, &m)
            .await
            .map_err(|e| e.to_string())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_some_requests() {
        assert!(allowed(r#""Version""#, true));
        assert!(allowed(r#"{"Action":{"FocusWindow":{"id":3}}}"#, false));
        assert!(allowed(r#"{"Action":{"CenterColumn":{}}}"#, false));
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
