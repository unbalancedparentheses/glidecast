//! What glidecast's client and server share. Today that is the viewport: which part of the
//! desktop the client shows and how large. It becomes the message the client sends the server
//! once video replaces VNC (ROADMAP.md, phase 4); the rest of the protocol lands here then.

pub mod viewport;

pub use viewport::{Point, Rect, Size, View, Viewport};
