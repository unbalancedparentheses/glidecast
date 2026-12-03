//! What glidecast's client and server share: the viewport (which part of the desktop the
//! client shows and how large; it becomes a message to the server in phase 4) and the wire
//! protocol (docs/protocol.md).

pub mod repair;
pub mod scroll;
pub mod stash;
pub mod strip;
pub mod tiles;
pub mod viewport;
pub mod wire;

pub use viewport::{Point, Rect, Size, View, Viewport};
