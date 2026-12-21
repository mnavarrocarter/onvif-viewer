//! Encoded video frames from a camera, without wiring a session to a
//! depacketizer by hand.

use crate::{
    AccessUnit, Codec, Depacketizer, Error, ErrorKind, Options, Parameters, Session, Track,
};
use std::collections::VecDeque;

/// The video of a camera as timestamped encoded frames: [`AccessUnit`]s in
/// Annex-B form, H.264 or H.265, ready for a decoder or a muxer.
///
/// It plays the first H.264 or H.265 video track the camera offers, and no
/// audio. Frames start at the first keyframe that has its parameter sets, and
/// a frame that follows lost data says so
/// ([`discontinuity`](AccessUnit::discontinuity)).
///
/// Nothing is decoded and nothing reconnects: an error ends the stream, and
/// connecting again is the caller's decision.
#[derive(Debug)]
pub struct VideoStream {
    session: Session,
    depacketizer: Depacketizer,
    track: Track,
    ready: VecDeque<AccessUnit>,
    ended: bool,
}

impl VideoStream {
    /// Connects to the camera at `uri` and starts playing its video. The
    /// options apply as for [`Session::connect`], except that audio is left
    /// out.
    pub async fn connect(uri: &str, mut options: Options) -> Result<Self, Error> {
        options.audio = false;
        Self::new(Session::connect(uri, options).await?)
    }

    /// Reads the video of a session that is already playing. Any other track
    /// is ignored.
    pub fn new(session: Session) -> Result<Self, Error> {
        let (track, depacketizer) = session
            .tracks()
            .iter()
            .find_map(|track| Some((track.clone(), Depacketizer::new(track).ok()?)))
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::Unsupported,
                    "The camera has no H.264 or H.265 video.",
                )
            })?;
        Ok(Self {
            session,
            depacketizer,
            track,
            ready: VecDeque::new(),
            ended: false,
        })
    }

    /// The video track being played.
    pub fn track(&self) -> &Track {
        &self.track
    }

    pub fn codec(&self) -> Codec {
        self.depacketizer.codec()
    }

    /// The latest parameter sets, once the camera has announced all of them.
    /// Keyframes carry the ones they were encoded with as well.
    pub fn parameters(&self) -> Option<Parameters> {
        self.depacketizer.parameters()
    }

    /// The next frame. `Ok(None)` means the camera ended the stream; an error
    /// means the connection failed or the camera went silent.
    ///
    /// Cancelling the future loses nothing.
    pub async fn next_frame(&mut self) -> Result<Option<AccessUnit>, Error> {
        loop {
            if let Some(frame) = self.ready.pop_front() {
                return Ok(Some(frame));
            }
            if self.ended {
                return Ok(None);
            }
            match self.session.next_packet().await? {
                Some(packet) => self.ready.extend(self.depacketizer.push(&packet)),
                None => {
                    self.ended = true;
                    self.ready.extend(self.depacketizer.flush());
                }
            }
        }
    }

    /// Tells the camera to end the session, without waiting long for it.
    pub async fn close(self) {
        self.session.close().await;
    }
}
