//! UI-independent local recording.
//!
//! Recordings are remuxed into Matroska instead of decoded and re-encoded.
//! This keeps supported camera video and audio compressed and makes this
//! component usable by a future background recorder as well as a visible feed.
//!
//! There are two ways to record:
//!
//! - [`mkv`] writes Matroska from encoded frames that the caller already has,
//!   such as the ones the `stream` crate yields. It is plain Rust and always
//!   available.
//! - The GStreamer path (`Recording`, behind the default `gstreamer`
//!   feature) pulls an RTSP camera through `rtspsrc` and `matroskamux`. The
//!   GTK app records with it until it is switched to [`mkv`].
//!
//! Build with `--no-default-features` to leave GStreamer out entirely.

pub mod mkv;

#[cfg(feature = "gstreamer")]
mod gstreamer_recording;
#[cfg(feature = "gstreamer")]
pub use gstreamer_recording::*;
