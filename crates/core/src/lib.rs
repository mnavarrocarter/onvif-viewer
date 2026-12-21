//! Logic shared by the viewer's frontends. It has no GUI, media or HTTP
//! dependencies, so every frontend and the other services can build on it.

pub mod library_store;
pub mod ptz;
pub mod ptz_lease;
pub mod reconnect;
pub mod secrets;
pub mod storage;
