//! The media a camera offers, read from its SDP description.

use sdp_types::{Media, Session};

/// What a track carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Audio,
}

/// One RTP stream of a session, as the camera described it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    /// Where the track is in [`Session::tracks`](crate::Session::tracks),
    /// and the `track` of its packets.
    pub index: usize,
    pub kind: MediaKind,
    /// The RTP payload type its packets carry.
    pub payload_type: u8,
    /// The codec's name as the camera spelled it in `a=rtpmap`, such as
    /// `H264`, `H265` or `PCMA`.
    pub encoding: String,
    /// The RTP timestamp ticks per second.
    pub clock_rate: u32,
    /// The audio channel count, when the camera says so.
    pub channels: Option<u8>,
    /// The codec parameters of `a=fmtp`, without the payload type. H.264 and
    /// H.265 cameras may carry their parameter sets here.
    pub fmtp: Option<String>,
    /// The URL that controls the track.
    pub(crate) control: String,
}

impl Track {
    /// Whether the track's encoding is `name`, ignoring case.
    pub fn is_encoding(&self, name: &str) -> bool {
        self.encoding.eq_ignore_ascii_case(name)
    }
}

/// The tracks of an SDP description that this crate can set up. `base` is the
/// URL their relative controls resolve against.
pub(crate) fn tracks(sdp: &[u8], base: &str, audio: bool) -> Result<Vec<Track>, String> {
    let sdp = Session::parse(sdp).map_err(|_| "The camera's stream description is invalid.")?;
    let mut tracks = Vec::new();
    for media in &sdp.medias {
        let kind = match media.media.as_str() {
            "video" => MediaKind::Video,
            "audio" if audio => MediaKind::Audio,
            _ => continue,
        };
        if !media.proto.contains("RTP") {
            continue;
        }
        let Some(mut track) = track(media, kind, base) else {
            continue;
        };
        track.index = tracks.len();
        tracks.push(track);
    }
    Ok(tracks)
}

fn track(media: &Media, kind: MediaKind, base: &str) -> Option<Track> {
    let payload_type: u8 = media.fmt.split_whitespace().next()?.parse().ok()?;
    let rtpmap = media.attributes.iter().find_map(|attribute| {
        let value = attribute.value.as_deref()?;
        let (pt, map) = value.split_once(' ')?;
        (attribute.attribute == "rtpmap" && pt.trim().parse() == Ok(payload_type)).then_some(map)
    });
    let (encoding, clock_rate, channels) = match rtpmap {
        Some(map) => {
            let mut parts = map.trim().split('/');
            let encoding = parts.next()?.trim().to_owned();
            let clock_rate = parts.next()?.trim().parse().ok().filter(|rate| *rate > 0)?;
            let channels = parts
                .next()
                .and_then(|channels| channels.trim().parse().ok());
            (encoding, clock_rate, channels)
        }
        None => {
            let (encoding, clock_rate) = static_payload(payload_type)?;
            (encoding.to_owned(), clock_rate, None)
        }
    };
    let fmtp = media.attributes.iter().find_map(|attribute| {
        let value = attribute.value.as_deref()?;
        let (pt, parameters) = value.split_once(' ')?;
        (attribute.attribute == "fmtp" && pt.trim().parse() == Ok(payload_type))
            .then(|| parameters.trim().to_owned())
    });
    let control = media
        .get_first_attribute_value("control")
        .flatten()
        .map_or_else(|| base.to_owned(), |control| resolve(base, control.trim()));
    Some(Track {
        index: 0,
        kind,
        payload_type,
        encoding,
        clock_rate,
        channels,
        fmtp,
        control,
    })
}

/// The payload types RFC 3551 assigns without an `a=rtpmap`.
fn static_payload(payload_type: u8) -> Option<(&'static str, u32)> {
    match payload_type {
        0 => Some(("PCMU", 8000)),
        8 => Some(("PCMA", 8000)),
        9 => Some(("G722", 8000)),
        14 => Some(("MPA", 90000)),
        26 => Some(("JPEG", 90000)),
        32 => Some(("MPV", 90000)),
        _ => None,
    }
}

/// The URL for an `a=control` value: absolute ones stand alone, `*` is the
/// base itself, a path replaces the base's, and anything else is appended to
/// the base.
pub(crate) fn resolve(base: &str, control: &str) -> String {
    let has_scheme = |scheme: &str| {
        control
            .get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    };
    if control.is_empty() || control == "*" {
        base.to_owned()
    } else if has_scheme("rtsp://") || has_scheme("rtsps://") {
        control.to_owned()
    } else if control.starts_with('/')
        && let Ok(mut url) = url::Url::parse(base)
    {
        let (path, query) = control.split_once('?').unwrap_or((control, ""));
        url.set_path(path);
        url.set_query((!query.is_empty()).then_some(query));
        url.to_string()
    } else if base.ends_with('/') {
        format!("{base}{}", control.trim_start_matches('/'))
    } else {
        format!("{base}/{}", control.trim_start_matches('/'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Camera\r\nt=0 0\r\na=control:*\r\n\
        m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
        a=fmtp:96 packetization-mode=1;sprop-parameter-sets=Z0IAH5WoFAFugQ==,aM48gA==\r\n\
        a=control:trackID=0\r\n\
        m=audio 0 RTP/AVP 8\r\na=control:rtsp://192.0.2.1/audio\r\n\
        m=application 0 RTP/AVP 107\r\na=rtpmap:107 vnd.onvif.metadata/90000\r\n\
        m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/16000/2\r\n";

    #[test]
    fn reads_video_and_audio_tracks() {
        let tracks = tracks(SDP.as_bytes(), "rtsp://192.0.2.1/stream/", true).unwrap();
        assert_eq!(tracks.len(), 3);
        let video = &tracks[0];
        assert_eq!(
            (video.index, video.kind, video.payload_type),
            (0, MediaKind::Video, 96)
        );
        assert!(video.is_encoding("h264"));
        assert_eq!(video.clock_rate, 90000);
        assert!(
            video
                .fmtp
                .as_deref()
                .unwrap()
                .contains("sprop-parameter-sets")
        );
        assert_eq!(video.control, "rtsp://192.0.2.1/stream/trackID=0");
        let pcma = &tracks[1];
        assert_eq!((pcma.encoding.as_str(), pcma.clock_rate), ("PCMA", 8000));
        assert_eq!(pcma.control, "rtsp://192.0.2.1/audio");
        assert_eq!((tracks[2].clock_rate, tracks[2].channels), (16000, Some(2)));
        assert_eq!(tracks[2].index, 2);
    }

    #[test]
    fn audio_is_optional() {
        let tracks = tracks(SDP.as_bytes(), "rtsp://192.0.2.1/stream", false).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].control, "rtsp://192.0.2.1/stream/trackID=0");
    }

    #[test]
    fn an_unusable_description_has_no_tracks() {
        assert!(tracks(b"not sdp", "rtsp://h/", true).is_err());
        let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\nm=video 0 RTP/AVP 100\r\n";
        assert!(
            tracks(sdp.as_bytes(), "rtsp://h/", true)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn resolves_controls() {
        assert_eq!(resolve("rtsp://h/a", "*"), "rtsp://h/a");
        assert_eq!(resolve("rtsp://h/a?b=1/", "t=0"), "rtsp://h/a?b=1/t=0");
        assert_eq!(resolve("rtsp://h/a", "RTSP://x/y"), "RTSP://x/y");
        assert_eq!(
            resolve("rtsp://h:8554/a/b?c=1", "/live/track1"),
            "rtsp://h:8554/live/track1"
        );
    }
}
