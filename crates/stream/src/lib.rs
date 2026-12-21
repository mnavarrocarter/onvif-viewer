//! An RTSP client that yields RTP packets and encoded H.264 and H.265 pictures,
//! without decoding anything.
//!
//! [`Session::connect`] describes a camera's stream, sets up its video and
//! audio tracks over the RTSP connection itself (interleaved TCP, so no extra
//! ports are needed) and starts playing. [`Session::next_packet`] then returns
//! each camera's RTP packet in arrival order, tagged with the [`Track`] it
//! belongs to. The session keeps itself alive while it waits.
//!
//! [`Depacketizer`] turns the packets of an H.264 or H.265 track into
//! [`AccessUnit`]s: timestamped encoded pictures in Annex-B form, starting at
//! the first keyframe, still without decoding anything. [`VideoStream`] puts
//! the two together: it connects, picks the video track and yields those
//! pictures.
//!
//! The crate knows nothing about GTK, GStreamer or HTTP, and holds credentials
//! only in memory. Reconnecting after a failure is the caller's decision.

mod auth;
mod depacketize;
mod h264;
mod h265;
mod session;
mod track;
mod video;

pub use depacketize::{AccessUnit, Codec, Depacketizer, Parameters};
pub use session::{Options, Packet, Session};
pub use track::{MediaKind, Track};
pub use video::VideoStream;

use std::fmt;

/// The user name and password to present to a camera.
#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &"<redacted>")
            .field("password", &"<redacted>")
            .finish()
    }
}

/// A sanitized failure suitable for showing to the user. It never contains
/// credentials.
#[derive(Debug)]
pub struct Error {
    message: String,
    kind: ErrorKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorKind {
    /// The camera could not be reached, or stopped answering.
    Network,
    /// The camera rejected the credentials.
    Authentication,
    /// The camera does not stream in a way this crate supports.
    Unsupported,
    Other,
}

impl Error {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn network(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Network, message)
    }

    fn other(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Other, message)
    }

    /// Whether the camera could not be reached or stopped answering, so the
    /// same request may succeed later.
    pub fn is_network(&self) -> bool {
        self.kind == ErrorKind::Network
    }

    /// Whether the camera rejected the credentials.
    pub fn is_authentication(&self) -> bool {
        self.kind == ErrorKind::Authentication
    }

    /// Whether the camera's stream is not one this crate can read, such as one
    /// without any video or audio it understands.
    pub fn is_unsupported(&self) -> bool {
        self.kind == ErrorKind::Unsupported
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}
