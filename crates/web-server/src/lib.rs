//! The LAN web viewer: an HTTP server that streams cameras to browsers over
//! WebRTC. It has no GUI dependencies, so any frontend can host it.

pub mod config;
pub mod controller;
mod media;
mod ptz;
mod security;
mod server;
