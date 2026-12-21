//! A Matroska writer for encoded frames: remuxing without decoding, in plain
//! Rust, with no dependency on GStreamer, GTK or any network code.
//!
//! The caller owns the frames. [`VideoConfig`] and [`AudioConfig`] describe
//! the tracks, and a [`Muxer`] takes frames as they arrive. The `stream`
//! crate's `AccessUnit`s map one to one: `data` and `keyframe` and `pts` go
//! to [`Muxer::write_video`], and its `Parameters` (or the Annex-B data of the
//! first keyframe, with [`VideoConfig::from_annex_b`]) make the
//! [`VideoConfig`]. Every platform frontend that links the Rust core feeds
//! the muxer the same way, whatever it uses to show video. The input types
//! are defined here rather than imported from `stream`, so that this crate
//! does not depend on an RTSP client and its async runtime.
//!
//! # File layout and crash safety
//!
//! ```text
//! EBML header
//! Segment (size unknown while recording)
//!   SeekHead  Info (Duration reserved)  Tracks
//!   Cluster   Cluster   Cluster ...     (each written whole, as it closes)
//!   Cues
//! ```
//!
//! A cluster is buffered until a video keyframe starts the next one (or it
//! spans five seconds) and is then written, with its size, and flushed. A
//! process that dies loses the cluster it was buffering and nothing before
//! it: the file is a Segment of unknown size with complete clusters, which
//! players, FFmpeg included, read and seek in by scanning. [`Muxer::finish`]
//! then adds the Cues at the end, and patches the Segment size, the Duration
//! and the SeekHead entry that points at the Cues. That is why the writer
//! must be seekable.
//!
//! # Timestamps and B pictures
//!
//! Timestamps use the default timecode scale of one millisecond. They are
//! presentation times on one clock shared by all tracks, as `Duration`s; the
//! first frame of a recording should be near zero.
//!
//! The camera's RTP gives presentation times only, not decoding times, and
//! Matroska is built for that: a block holds its presentation time, blocks are
//! stored in decoding order, and there is no composition offset table, because
//! a player recovers the decoding order from the order of the blocks. So the
//! muxer never reorders: callers pass pictures in the order the camera sent
//! them, which is decoding order, and a picture with B pictures has block
//! times that go back. What the muxer does guarantee:
//!
//! - Cluster timestamps never decrease. A video keyframe starts a new cluster
//!   (once the current one has video), and the cluster's timestamp is the
//!   time of its first block, which is usually that keyframe. Pictures that
//!   follow it in decoding order but precede it in presentation (the leading
//!   pictures of an open GOP) get negative offsets in that cluster, which
//!   Matroska allows. Audio that arrives just before the first picture shares
//!   its cluster, and a stream that sends no keyframe for five seconds gets a
//!   cluster that starts at an ordinary picture.
//! - Audio times never decrease: an earlier one is raised to the last, so
//!   that jitter in the source cannot break a reader's interleaving.
//! - Cue times never decrease either, so a video time that goes back across a
//!   keyframe cannot unsort the Cues.
//! - Equal times are fine. The `stream` crate gives the leading pictures at
//!   the start of a recording the time zero, which they then share.
//! - A time that cannot be stored relative to its cluster is an error and not
//!   a corrupt file: a video time more than 32 seconds before the cluster
//!   it falls in. A time that is far after it starts a new cluster.

mod audio;
mod ebml;
mod video;

use std::{
    fmt,
    io::{self, Seek, SeekFrom, Write},
    time::Duration,
};

pub use audio::AudioConfig;
pub use video::{VideoCodec, VideoConfig};

use ebml::{id, master};

/// A cluster closes once a block is this far from its start, if no keyframe
/// closed it sooner. It bounds what a crash loses on streams that rarely send
/// a keyframe, and keeps the block offsets within 16 bits.
const MAX_CLUSTER_MS: i64 = 5_000;

const VIDEO_TRACK: u64 = 1;
const APP: &str = concat!("recording ", env!("CARGO_PKG_VERSION"));

/// Why writing failed.
#[derive(Debug)]
pub enum Error {
    /// The destination refused a write or a seek. The file may be incomplete.
    Io(io::Error),
    /// A track description cannot be written to a file.
    InvalidConfig(&'static str),
    /// A frame cannot be written to a file.
    InvalidFrame(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "The recording could not be written: {error}"),
            Self::InvalidConfig(message) | Self::InvalidFrame(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The block being collected before it becomes a cluster.
struct Cluster {
    /// The cluster's timestamp in milliseconds.
    timecode: i64,
    blocks: Vec<u8>,
    /// Whether a video block is in it. A keyframe closes a cluster only if so,
    /// so that audio that arrives just before the first picture shares its
    /// cluster.
    has_video: bool,
    /// The time and track of the first keyframe, which gets the cue point.
    cue: Option<(u64, u64)>,
}

/// A cue point: where in the file a keyframe's cluster starts.
struct Cue {
    time: u64,
    track: u64,
    /// Offset of the cluster from the start of the segment's data.
    cluster: u64,
}

/// Writes one video and one audio track, at least one of them, to a seekable
/// destination. See the [module documentation](self).
///
/// After an error from the destination the file is in an unknown state and
/// the muxer should be dropped.
pub struct Muxer<W: Write + Seek> {
    writer: W,
    video: Option<VideoConfig>,
    audio_track: Option<u64>,
    /// Where the next byte goes.
    position: u64,
    /// Offset of the segment's data, which offsets in the file are relative to.
    segment_data: u64,
    /// Where the 8-byte segment size field is.
    segment_size_at: u64,
    duration_at: u64,
    cues_seek_at: u64,
    cluster: Option<Cluster>,
    last_cluster_timecode: i64,
    last_audio_ms: u64,
    seen_keyframe: bool,
    wrote_block: bool,
    end_ms: u64,
    cues: Vec<Cue>,
}

impl<W: Write + Seek> Muxer<W> {
    /// Writes the headers of a file with the given tracks to `writer`, which
    /// should be empty, at its start.
    pub fn new(
        mut writer: W,
        video: Option<VideoConfig>,
        audio: Option<AudioConfig>,
    ) -> Result<Self, Error> {
        if video.is_none() && audio.is_none() {
            return Err(Error::InvalidConfig("A recording needs a track."));
        }
        let start = writer.stream_position()?;
        let mut header = master(
            id::EBML,
            &[
                ebml::uint(id::EBML_VERSION, 1),
                ebml::uint(id::EBML_READ_VERSION, 1),
                ebml::uint(id::EBML_MAX_ID_LENGTH, 4),
                ebml::uint(id::EBML_MAX_SIZE_LENGTH, 8),
                ebml::string(id::DOC_TYPE, "matroska"),
                ebml::uint(id::DOC_TYPE_VERSION, 4),
                ebml::uint(id::DOC_TYPE_READ_VERSION, 2),
            ],
        );
        header.extend(ebml::id_bytes(id::SEGMENT));
        let segment_size_at = start + header.len() as u64;
        header.extend_from_slice(&ebml::UNKNOWN_SIZE);
        let segment_data = start + header.len() as u64;

        // The positions in the SeekHead are known up front, because its size
        // does not depend on them.
        let seek_entry = |target: u32, position: u64| {
            master(
                id::SEEK,
                &[
                    ebml::element(id::SEEK_ID, &ebml::id_bytes(target)),
                    ebml::uint64(id::SEEK_POSITION, position),
                ],
            )
        };
        let entry_size = seek_entry(id::CUES, 0).len();
        let seek_head_size = ebml::master(id::SEEK_HEAD, &[vec![0; entry_size * 3]]).len();

        // Duration is a Void until the recording is finished, so that a file
        // that is never finished says nothing instead of "zero seconds".
        let mut info = master(
            id::INFO,
            &[
                ebml::uint(id::TIMECODE_SCALE, 1_000_000),
                ebml::string(id::MUXING_APP, APP),
                ebml::string(id::WRITING_APP, APP),
                ebml::void(DURATION_SIZE),
            ],
        );
        let duration_in_info = info.len() - DURATION_SIZE;

        let mut entries = Vec::new();
        let audio_number = audio
            .as_ref()
            .map(|_| VIDEO_TRACK + u64::from(video.is_some()));
        if let Some(video) = &video {
            let (width, height) = video.size();
            entries.push(master(
                id::TRACK_ENTRY,
                &[
                    ebml::uint(id::TRACK_NUMBER, VIDEO_TRACK),
                    ebml::uint(id::TRACK_UID, VIDEO_TRACK),
                    ebml::uint(id::TRACK_TYPE, 1),
                    ebml::uint(id::FLAG_LACING, 0),
                    ebml::string(id::CODEC_ID, video.codec_id()),
                    ebml::element(id::CODEC_PRIVATE, video.codec_private()),
                    master(
                        id::VIDEO,
                        &[
                            ebml::uint(id::PIXEL_WIDTH, u64::from(width)),
                            ebml::uint(id::PIXEL_HEIGHT, u64::from(height)),
                        ],
                    ),
                ],
            ));
        }
        if let (Some(audio), Some(number)) = (&audio, audio_number) {
            let mut fields = vec![
                ebml::uint(id::TRACK_NUMBER, number),
                ebml::uint(id::TRACK_UID, number),
                ebml::uint(id::TRACK_TYPE, 2),
                ebml::uint(id::FLAG_LACING, 0),
                ebml::string(id::CODEC_ID, audio.codec_id()),
                ebml::element(id::CODEC_PRIVATE, audio.codec_private()),
            ];
            if audio.is_opus() {
                // No encoder delay is known, and a decoder wants 80 ms of
                // earlier audio before a seek target.
                fields.push(ebml::uint(id::CODEC_DELAY, 0));
                fields.push(ebml::uint(id::SEEK_PRE_ROLL, 80_000_000));
            }
            let mut sound = vec![
                ebml::float(id::SAMPLING_FREQUENCY, f64::from(audio.sample_rate())),
                ebml::uint(id::CHANNELS, u64::from(audio.channels())),
            ];
            if let Some(depth) = audio.bit_depth() {
                sound.push(ebml::uint(id::BIT_DEPTH, u64::from(depth)));
            }
            fields.push(master(id::AUDIO, &sound));
            entries.push(master(id::TRACK_ENTRY, &fields));
        }
        let tracks = master(id::TRACKS, &entries);

        let info_position = seek_head_size as u64;
        let tracks_position = info_position + info.len() as u64;
        let mut seek_head = master(
            id::SEEK_HEAD,
            &[
                seek_entry(id::INFO, info_position),
                seek_entry(id::TRACKS, tracks_position),
                ebml::void(entry_size),
            ],
        );
        debug_assert_eq!(seek_head.len(), seek_head_size);
        let cues_seek_at = segment_data + (seek_head.len() - entry_size) as u64;
        let duration_at = segment_data + info_position + duration_in_info as u64;

        header.append(&mut seek_head);
        header.append(&mut info);
        header.extend(tracks);
        writer.write_all(&header)?;
        writer.flush()?;
        Ok(Self {
            writer,
            video,
            audio_track: audio_number,
            position: start + header.len() as u64,
            segment_data,
            segment_size_at,
            duration_at,
            cues_seek_at,
            cluster: None,
            last_cluster_timecode: 0,
            last_audio_ms: 0,
            seen_keyframe: false,
            wrote_block: false,
            end_ms: 0,
            cues: Vec::new(),
        })
    }

    /// Adds a video picture: its NAL units in Annex-B form, as the `stream`
    /// crate gives them, in the order the camera sent them. `pts` is when to
    /// present it. The first picture must be a keyframe.
    pub fn write_video(
        &mut self,
        pts: Duration,
        keyframe: bool,
        annex_b: &[u8],
    ) -> Result<(), Error> {
        let video = self
            .video
            .as_ref()
            .ok_or(Error::InvalidFrame("The recording has no video track."))?;
        if !self.seen_keyframe && !keyframe {
            return Err(Error::InvalidFrame(
                "The first video picture must be a keyframe.",
            ));
        }
        let payload = video.to_length_prefixed(annex_b)?;
        self.seen_keyframe = true;
        self.write_block(VIDEO_TRACK, millis(pts), keyframe, &payload)
    }

    /// Adds audio starting at `pts`: one AAC access unit (without ADTS), one
    /// Opus packet, or a run of G.711 samples of any length.
    pub fn write_audio(&mut self, pts: Duration, frames: &[u8]) -> Result<(), Error> {
        let track = self
            .audio_track
            .ok_or(Error::InvalidFrame("The recording has no audio track."))?;
        if frames.is_empty() {
            return Err(Error::InvalidFrame("The audio frame is empty."));
        }
        let time = millis(pts).max(self.last_audio_ms);
        self.last_audio_ms = time;
        // Every audio block can be decoded on its own.
        self.write_block(track, time, true, frames)
    }

    fn write_block(
        &mut self,
        track: u64,
        time: u64,
        keyframe: bool,
        payload: &[u8],
    ) -> Result<(), Error> {
        let time =
            i64::try_from(time).map_err(|_| Error::InvalidFrame("The time is too large."))?;
        // A video keyframe starts a cluster, and a video keyframe gets a cue
        // point. Without video, the first block of a cluster gets it.
        let is_video = self.video.is_some() && track == VIDEO_TRACK;
        let video_keyframe = is_video && keyframe;
        let cue_candidate = if self.video.is_some() {
            video_keyframe
        } else {
            true
        };
        if let Some(cluster) = &self.cluster {
            let offset = time - cluster.timecode;
            if (video_keyframe && cluster.has_video)
                || offset > MAX_CLUSTER_MS
                || i16::try_from(offset).is_err()
            {
                self.close_cluster()?;
            }
        }
        let timecode = self
            .cluster
            .as_ref()
            .map_or(time.max(self.last_cluster_timecode), |cluster| {
                cluster.timecode
            });
        let offset = i16::try_from(time - timecode)
            .map_err(|_| Error::InvalidFrame("The time is out of order."))?;
        let cluster = self.cluster.get_or_insert_with(|| Cluster {
            timecode,
            blocks: Vec::new(),
            has_video: false,
            cue: None,
        });
        cluster.has_video |= is_video;
        if cue_candidate && cluster.cue.is_none() {
            cluster.cue = Some((time as u64, track));
        }
        let mut block = vec![0x80 | track as u8];
        block.extend_from_slice(&offset.to_be_bytes());
        block.push(if keyframe { 0x80 } else { 0 });
        block.extend_from_slice(payload);
        cluster
            .blocks
            .extend(ebml::element(id::SIMPLE_BLOCK, &block));
        self.end_ms = self.end_ms.max(time as u64);
        self.wrote_block = true;
        Ok(())
    }

    /// Writes the cluster that is being collected, with its size known.
    fn close_cluster(&mut self) -> Result<(), Error> {
        let Some(cluster) = self.cluster.take() else {
            return Ok(());
        };
        let mut payload = ebml::uint(id::CLUSTER_TIMECODE, cluster.timecode as u64);
        payload.extend(cluster.blocks);
        let bytes = ebml::element(id::CLUSTER, &payload);
        if let Some((time, track)) = cluster.cue {
            let after = self.cues.last().map_or(0, |cue| cue.time);
            self.cues.push(Cue {
                time: time.max(after),
                track,
                cluster: self.position - self.segment_data,
            });
        }
        self.writer.write_all(&bytes)?;
        self.writer.flush()?;
        self.position += bytes.len() as u64;
        self.last_cluster_timecode = cluster.timecode;
        Ok(())
    }

    /// Ends the recording: writes the last cluster and the Cues, and fills in
    /// the Segment size and Duration. It returns the destination.
    ///
    /// A recording without any frame has nothing to finish, and that is an
    /// error; its file holds headers only.
    pub fn finish(mut self) -> Result<W, Error> {
        self.close_cluster()?;
        if !self.wrote_block {
            return Err(Error::InvalidFrame("Nothing was recorded."));
        }
        let cues_position = self.position - self.segment_data;
        if !self.cues.is_empty() {
            let points: Vec<_> = self
                .cues
                .iter()
                .map(|cue| {
                    master(
                        id::CUE_POINT,
                        &[
                            ebml::uint(id::CUE_TIME, cue.time),
                            master(
                                id::CUE_TRACK_POSITIONS,
                                &[
                                    ebml::uint(id::CUE_TRACK, cue.track),
                                    ebml::uint(id::CUE_CLUSTER_POSITION, cue.cluster),
                                ],
                            ),
                        ],
                    )
                })
                .collect();
            let cues = master(id::CUES, &points);
            self.writer.write_all(&cues)?;
            self.position += cues.len() as u64;
        }
        let size = ebml::fixed_size_bytes(self.position - self.segment_data, 8);
        self.patch(self.segment_size_at, &size)?;
        self.patch(
            self.duration_at,
            &ebml::float(id::DURATION, self.end_ms as f64),
        )?;
        if !self.cues.is_empty() {
            let entry = master(
                id::SEEK,
                &[
                    ebml::element(id::SEEK_ID, &ebml::id_bytes(id::CUES)),
                    ebml::uint64(id::SEEK_POSITION, cues_position),
                ],
            );
            self.patch(self.cues_seek_at, &entry)?;
        }
        self.writer.seek(SeekFrom::Start(self.position))?;
        self.writer.flush()?;
        Ok(self.writer)
    }

    fn patch(&mut self, at: u64, bytes: &[u8]) -> Result<(), Error> {
        self.writer.seek(SeekFrom::Start(at))?;
        self.writer.write_all(bytes)?;
        Ok(())
    }
}

/// The bytes of the Duration element: ID, size and a 64-bit float.
const DURATION_SIZE: usize = 2 + 1 + 8;

/// A time in whole milliseconds, rounded.
fn millis(time: Duration) -> u64 {
    u64::try_from((time.as_nanos() + 500_000) / 1_000_000).unwrap_or(u64::MAX)
}
