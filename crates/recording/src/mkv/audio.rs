//! The audio codecs a camera sends over RTSP, and how Matroska names them.
//!
//! | Codec    | CodecID       | CodecPrivate                          |
//! | -------- | ------------- | ------------------------------------- |
//! | AAC      | `A_AAC`       | the AudioSpecificConfig               |
//! | Opus     | `A_OPUS`      | an `OpusHead` (RFC 7845)              |
//! | PCMA/PCMU| `A_MS/ACM`    | a `WAVEFORMATEX` with the G.711 tag   |
//!
//! G.711 is not linear PCM, so `A_PCM/INT/LIT` would be wrong: players would
//! play the companded bytes as samples. Matroska has no native G.711 ID. The
//! way every common writer and reader agrees on, FFmpeg's and so VLC's, mpv's
//! and browsers' through it, and GStreamer's `matroskademux`, is `A_MS/ACM`
//! with the Windows format tags 6 (A-law) and 7 (mu-law). The frames of every
//! codec are stored as a camera sends them, with no container framing of their
//! own: an AAC access unit or an Opus packet per block (there is no lacing),
//! and for G.711 any run of samples.

use super::Error;

const SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    Aac,
    Opus,
    Pcma,
    Pcmu,
}

/// An audio track's codec and its parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioConfig {
    codec: Codec,
    sample_rate: u32,
    channels: u8,
    private: Vec<u8>,
}

impl AudioConfig {
    /// AAC from its AudioSpecificConfig, which RTSP cameras announce as the
    /// hex `config` of the `a=fmtp` line (RFC 3640). The frames are raw AAC
    /// access units, without ADTS headers. Of the config only the sample rate
    /// and the channel count are read; a stream that signals SBR or PS
    /// explicitly is announced at its core rate.
    pub fn aac(audio_specific_config: &[u8]) -> Result<Self, Error> {
        let invalid = || Error::InvalidConfig("The AAC configuration cannot be read.");
        let mut bits = BitReader::new(audio_specific_config);
        let mut object_type = bits.read(5).ok_or_else(invalid)?;
        if object_type == 31 {
            object_type = 32 + bits.read(6).ok_or_else(invalid)?;
        }
        let rate_index = bits.read(4).ok_or_else(invalid)?;
        let sample_rate = if rate_index == 15 {
            bits.read(24).ok_or_else(invalid)?
        } else {
            *SAMPLE_RATES.get(rate_index as usize).ok_or_else(invalid)?
        };
        let channels = match bits.read(4).ok_or_else(invalid)? {
            index @ 1..=6 => index as u8,
            7 => 8,
            _ => return Err(invalid()),
        };
        if object_type == 0 || sample_rate == 0 {
            return Err(invalid());
        }
        Ok(Self {
            codec: Codec::Aac,
            sample_rate,
            channels,
            private: audio_specific_config.to_vec(),
        })
    }

    /// AAC from the parameters of an `a=fmtp` line, such as
    /// `streamtype=5; mode=AAC-hbr; config=1190`.
    pub fn aac_from_fmtp(fmtp: &str) -> Result<Self, Error> {
        let config = fmtp
            .split(';')
            .filter_map(|parameter| parameter.trim().split_once('='))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("config"))
            .map(|(_, value)| value.trim())
            .ok_or(Error::InvalidConfig("The AAC description has no config."))?;
        let bytes =
            decode_hex(config).ok_or(Error::InvalidConfig("The AAC config is not hexadecimal."))?;
        Self::aac(&bytes)
    }

    /// Opus as RTP carries it: 48 kHz, one or two channels. The frames are
    /// Opus packets. The pre-skip is zero, because a stream joined mid-way has
    /// no encoder delay to discard.
    pub fn opus(channels: u8) -> Result<Self, Error> {
        if !(1..=2).contains(&channels) {
            return Err(Error::InvalidConfig("Opus has one or two channels."));
        }
        let mut head = b"OpusHead".to_vec();
        head.push(1); // version
        head.push(channels);
        head.extend_from_slice(&0u16.to_le_bytes()); // pre-skip
        head.extend_from_slice(&48_000u32.to_le_bytes()); // input sample rate
        head.extend_from_slice(&0i16.to_le_bytes()); // output gain
        head.push(0); // channel mapping family
        Ok(Self {
            codec: Codec::Opus,
            sample_rate: 48_000,
            channels,
            private: head,
        })
    }

    /// G.711 A-law (PCMA), eight bits per sample.
    pub fn pcma(sample_rate: u32, channels: u8) -> Result<Self, Error> {
        Self::g711(Codec::Pcma, 6, sample_rate, channels)
    }

    /// G.711 mu-law (PCMU), eight bits per sample.
    pub fn pcmu(sample_rate: u32, channels: u8) -> Result<Self, Error> {
        Self::g711(Codec::Pcmu, 7, sample_rate, channels)
    }

    fn g711(codec: Codec, tag: u16, sample_rate: u32, channels: u8) -> Result<Self, Error> {
        if sample_rate == 0 || channels == 0 {
            return Err(Error::InvalidConfig(
                "G.711 needs a sample rate and a channel count.",
            ));
        }
        let bytes_per_second = sample_rate
            .checked_mul(u32::from(channels))
            .ok_or(Error::InvalidConfig("The G.711 sample rate is too high."))?;
        // WAVEFORMATEX, little-endian.
        let mut format = Vec::with_capacity(18);
        format.extend_from_slice(&tag.to_le_bytes());
        format.extend_from_slice(&u16::from(channels).to_le_bytes());
        format.extend_from_slice(&sample_rate.to_le_bytes());
        format.extend_from_slice(&bytes_per_second.to_le_bytes());
        format.extend_from_slice(&u16::from(channels).to_le_bytes()); // block align
        format.extend_from_slice(&8u16.to_le_bytes()); // bits per sample
        format.extend_from_slice(&0u16.to_le_bytes()); // extra size
        Ok(Self {
            codec,
            sample_rate,
            channels,
            private: format,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u8 {
        self.channels
    }

    pub(crate) fn codec_id(&self) -> &'static str {
        match self.codec {
            Codec::Aac => "A_AAC",
            Codec::Opus => "A_OPUS",
            Codec::Pcma | Codec::Pcmu => "A_MS/ACM",
        }
    }

    pub(crate) fn codec_private(&self) -> &[u8] {
        &self.private
    }

    pub(crate) fn is_opus(&self) -> bool {
        self.codec == Codec::Opus
    }

    pub(crate) fn bit_depth(&self) -> Option<u8> {
        matches!(self.codec, Codec::Pcma | Codec::Pcmu).then_some(8)
    }
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).ok())
        .collect()
}

struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn read(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = *self.data.get(self.position / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.position % 8)) & 1);
            self.position += 1;
        }
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_aac_from_the_sdp_config() {
        // 1190: AAC-LC, 48 kHz, stereo.
        let config = AudioConfig::aac_from_fmtp("streamtype=5; mode=AAC-hbr; config=1190").unwrap();
        assert_eq!((config.sample_rate(), config.channels()), (48_000, 2));
        assert_eq!(config.codec_id(), "A_AAC");
        assert_eq!(config.codec_private(), [0x11, 0x90]);
        // 1588: AAC-LC, 8 kHz, mono.
        let config = AudioConfig::aac_from_fmtp("config=1588").unwrap();
        assert_eq!((config.sample_rate(), config.channels()), (8_000, 1));
    }

    #[test]
    fn rejects_bad_aac() {
        assert!(AudioConfig::aac_from_fmtp("mode=AAC-hbr").is_err());
        assert!(AudioConfig::aac_from_fmtp("config=zz").is_err());
        assert!(AudioConfig::aac(&[0x11]).is_err());
        // Channel configuration 0 would need a program config element.
        assert!(AudioConfig::aac(&[0x11, 0x80]).is_err());
    }

    #[test]
    fn writes_the_codec_private_of_opus_and_g711() {
        let opus = AudioConfig::opus(2).unwrap();
        assert_eq!(&opus.codec_private()[..8], b"OpusHead");
        assert_eq!(opus.codec_private().len(), 19);
        assert!(AudioConfig::opus(3).is_err());
        let alaw = AudioConfig::pcma(8000, 1).unwrap();
        assert_eq!(alaw.codec_private().len(), 18);
        assert_eq!(&alaw.codec_private()[..2], [6, 0]);
        assert_eq!(
            &AudioConfig::pcmu(8000, 1).unwrap().codec_private()[..2],
            [7, 0]
        );
        assert!(AudioConfig::pcmu(0, 1).is_err());
    }
}
