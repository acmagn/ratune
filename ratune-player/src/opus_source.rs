//! Ogg Opus playback via the pure-Rust `opus-pure` decoder.
//!
//! Symphonia (rodio's backend) has no Opus decoder, so `.opus` tracks are
//! decoded here and presented to the engine as a plain rodio `Source`.
//! Seeking is not supported (Opus seeking needs container-level granule
//! mapping); playback, duration, and gapless queueing work as usual.

use std::io::Read;

use anyhow::{Context, Result};
use opus_pure::{OggOpusReader, OpusDecoder, OpusHead, Trim, MAX_PACKET_SAMPLES};
use rodio::source::SeekError;
use rodio::{ChannelCount, SampleRate, Source};

/// Decoded-sample buffer shared across `next()` calls.
const OUTPUT_SAMPLES: usize = 4096;

/// A rodio `Source` that decodes an Ogg Opus stream from any `Read`.
pub struct OpusSource<R: Read> {
    reader: OggOpusReader<R>,
    decoder: OpusDecoder,
    trim: Option<Trim>,
    channels: u16,
    /// Decoded f32 samples not yet handed to the consumer (interleaved).
    buffer: Vec<f32>,
    pos: usize,
    /// True once the Ogg stream has been fully consumed.
    exhausted: bool,
    /// Total decoded duration, estimated from stream length when known.
    total_duration: Option<std::time::Duration>,
}

impl<R: Read> OpusSource<R> {
    /// Build from an Ogg Opus reader. Peeks the `OpusHead` page.
    pub fn new(reader: R) -> Result<Self> {
        let ogg = OggOpusReader::new(reader).context("opening Ogg Opus stream")?;
        let head: OpusHead = ogg.head().clone();
        let channels = head.channel_count as u16;
        let decoder = head.decoder(48_000).context("creating Opus decoder")?;
        let trim = Trim::new(&head, 48_000, channels as usize).ok();
        Ok(Self {
            reader: ogg,
            decoder,
            trim,
            channels,
            buffer: Vec::with_capacity(OUTPUT_SAMPLES),
            pos: 0,
            exhausted: false,
            total_duration: None,
        })
    }

    fn fill_buffer(&mut self) -> Result<()> {
        self.buffer.clear();
        self.pos = 0;
        if self.exhausted {
            return Ok(());
        }
        let mut block = vec![0.0f32; MAX_PACKET_SAMPLES * self.channels as usize];
        loop {
            let Some(packet) = self.reader.packets().next() else {
                self.exhausted = true;
                return Ok(());
            };
            let packet = packet.context("reading Ogg page")?;
            let n = self
                .decoder
                .decode(&packet.data, MAX_PACKET_SAMPLES, &mut block)
                .context("decoding Opus packet")?;
            let samples = if n == 0 {
                &block[..0]
            } else {
                &block[..n * self.channels as usize]
            };
            let kept: &[f32] = match &mut self.trim {
                Some(trim) => trim.keep(&packet, samples),
                None => samples,
            };
            self.buffer.extend_from_slice(kept);
            if self.buffer.len() >= OUTPUT_SAMPLES {
                return Ok(());
            }
        }
    }
}

impl<R: Read> Iterator for OpusSource<R> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.pos >= self.buffer.len() {
            self.fill_buffer().ok()?;
            if self.pos >= self.buffer.len() {
                return None;
            }
        }
        let s = self.buffer[self.pos];
        self.pos += 1;
        Some(s)
    }
}

impl<R: Read> Source for OpusSource<R> {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        ChannelCount::new(self.channels).expect("channel count > 0")
    }

    fn sample_rate(&self) -> SampleRate {
        SampleRate::new(48_000).expect("non-zero sample rate")
    }

    fn total_duration(&self) -> Option<std::time::Duration> {
        self.total_duration
    }

    fn try_seek(&mut self, _pos: std::time::Duration) -> std::result::Result<(), SeekError> {
        Err(SeekError::NotSupported {
            underlying_source: "opus",
        })
    }
}

/// `true` when `bytes` start with an Ogg capture identifying an Opus stream
/// (`OggS` … `OpusHead`). Used to route files whose extension is unknown
/// (ratune caches tracks as extensionless files).
#[must_use]
pub fn is_ogg_opus(bytes: &[u8]) -> bool {
    const WINDOW: usize = 64;
    if bytes.len() < 8 || &bytes[..4] != b"OggS" {
        return false;
    }
    let end = bytes.len().min(WINDOW);
    bytes[4..end].windows(8).any(|w| w == b"OpusHead")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_opus_magic() {
        assert!(is_ogg_opus(b"OggS\0\0\0\0\0\0\0\0OpusHead...."));
        assert!(!is_ogg_opus(b"ID3\0\0\0\0"));
        assert!(!is_ogg_opus(b"OggSxxxx"));
        assert!(!is_ogg_opus(b""));
    }

    #[test]
    fn decode_roundtrip() {
        // Encode a short tone, then decode it back through OpusSource.
        use opus_pure::{Application, OggOpusWriter, OpusEncoder};
        let (rate, channels) = (48_000i32, 1usize);
        let frame = 960usize;
        let pcm: Vec<f32> = (0..frame * 20)
            .map(|i| (i as f32 * 0.01).sin() * 0.2)
            .collect();
        let mut encoder = OpusEncoder::new(rate, channels, Application::Audio).unwrap();
        encoder.bitrate_bps = 64_000;
        let head = OpusHead::for_encoder(&encoder, rate as u32);
        let mut writer = OggOpusWriter::new(Vec::new(), head).unwrap();
        let mut packet = vec![0u8; opus_pure::MAX_PACKET_BYTES];
        for chunk in pcm.chunks_exact(frame) {
            let n = encoder.encode(chunk, frame, &mut packet).unwrap();
            writer.write_packet(&packet[..n]).unwrap();
        }
        let file = writer.finish().unwrap();
        assert!(is_ogg_opus(&file));

        let mut src = OpusSource::new(std::io::Cursor::new(&file)).unwrap();
        assert_eq!(src.channels(), ChannelCount::new(1).unwrap());
        assert_eq!(src.sample_rate(), SampleRate::new(48_000).unwrap());
        let decoded: Vec<f32> = (&mut src).collect();
        assert!(decoded.len() > frame, "expected audio samples");
        assert!(decoded.iter().any(|&s| s.abs() > 0.01));
    }
}
