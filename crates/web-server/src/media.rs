//! The media backend behind the viewer's WebRTC sessions.
//!
//! On Linux with the `webrtc` feature this is `web-media` (GStreamer). Everywhere
//! else it is a stand-in whose sessions always fail to open, so the rest of the
//! server builds without GStreamer.

#[cfg(all(feature = "webrtc", target_os = "linux"))]
pub use web_media::{Error, MediaManager, Peer, Request, Stream};

#[cfg(not(all(feature = "webrtc", target_os = "linux")))]
pub use unavailable::{Error, MediaManager, Peer, Request, Stream};

#[cfg(not(all(feature = "webrtc", target_os = "linux")))]
mod unavailable {
    use std::fmt;

    // The fields mirror `web_media::Request`; nothing reads them without a backend.
    #[allow(dead_code)]
    pub struct Request {
        pub uri: String,
        pub username: String,
        pub password: String,
    }

    #[derive(Debug)]
    pub struct Error;
    impl fmt::Display for Error {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("Live video is not available in this build")
        }
    }
    impl std::error::Error for Error {}

    pub struct MediaManager;
    impl MediaManager {
        pub fn new(_max_streams: usize, _max_peers_per_stream: usize) -> Result<Self, Error> {
            Ok(Self)
        }
        pub fn open(&self, _key: &str, _request: Request) -> Result<Stream, Error> {
            Err(Error)
        }
    }

    /// Never constructed: `MediaManager::open` always fails.
    pub struct Stream(std::convert::Infallible);
    impl Stream {
        pub fn check(&self) -> Result<(), Error> {
            match self.0 {}
        }
        pub fn add_peer(&self, _offer_sdp: &str) -> Result<(Peer, String), Error> {
            match self.0 {}
        }
    }

    /// Never constructed, like [`Stream`].
    pub struct Peer(std::convert::Infallible);
    impl Peer {
        pub fn is_closed(&self) -> bool {
            match self.0 {}
        }
    }
}
