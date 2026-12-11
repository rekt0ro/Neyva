use std::collections::VecDeque;
use std::time::Duration;

use super::{PcmBlock, PcmSpec};

const DEFAULT_CHUNK_FRAMES: usize = 256;

pub(super) struct PcmBuffer {
    spec: Option<PcmSpec>,
    samples: VecDeque<f32>,
    raw_samples: VecDeque<u8>,
    chunk_frames: usize,
}

impl Default for PcmBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_CHUNK_FRAMES)
    }
}

impl PcmBuffer {
    fn new(chunk_frames: usize) -> Self {
        Self {
            spec: None,
            samples: VecDeque::with_capacity(chunk_frames.saturating_mul(2)),
            raw_samples: VecDeque::new(),
            chunk_frames,
        }
    }

    pub(super) fn push(&mut self, block: PcmBlock) -> Option<PcmBlock> {
        let flushed = if self.spec.is_some_and(|spec| spec != block.spec) {
            self.take_all()
        } else {
            None
        };

        self.spec = Some(block.spec);
        self.samples.extend(block.samples);
        self.raw_samples.extend(block.raw_samples);
        flushed
    }

    pub(super) fn is_ready(&self) -> bool {
        self.spec
            .is_some_and(|spec| self.samples.len() / spec.channels >= self.chunk_frames)
    }

    pub(super) fn take(&mut self) -> Option<PcmBlock> {
        self.take_frames(Some(self.chunk_frames))
    }

    fn take_all(&mut self) -> Option<PcmBlock> {
        self.take_frames(None)
    }

    fn take_frames(&mut self, max_frames: Option<usize>) -> Option<PcmBlock> {
        let spec = self.spec?;
        let available_frames = self.samples.len() / spec.channels;
        if available_frames == 0 {
            self.spec = None;
            return None;
        }

        let frames = max_frames.map_or(available_frames, |limit| available_frames.min(limit));
        let sample_count = frames.saturating_mul(spec.channels);
        let bytes_per_frame = self.raw_samples.len() / available_frames;
        let raw_sample_count = frames.saturating_mul(bytes_per_frame);
        let samples = self.samples.drain(..sample_count).collect();
        let raw_samples = self.raw_samples.drain(..raw_sample_count).collect();

        if self.samples.is_empty() {
            self.spec = None;
        }

        Some(PcmBlock {
            spec,
            samples,
            raw_samples,
        })
    }

    pub(super) fn duration(&self) -> Duration {
        let Some(spec) = self.spec else {
            return Duration::ZERO;
        };
        if spec.channels == 0 || spec.sample_rate == 0 {
            return Duration::ZERO;
        }

        let frames = self.samples.len() / spec.channels;
        Duration::from_secs_f64(frames as f64 / f64::from(spec.sample_rate))
    }

    pub(super) fn clear(&mut self) {
        self.spec = None;
        self.samples.clear();
        self.raw_samples.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::PcmBuffer;
    use crate::audio::{PcmBlock, PcmSpec};

    fn block(spec: PcmSpec, frames: usize) -> PcmBlock {
        let samples: Vec<f32> = vec![0.25; frames * spec.channels];
        let raw_samples = samples
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect();
        PcmBlock {
            spec,
            samples,
            raw_samples,
        }
    }

    #[test]
    fn combines_adjacent_blocks_with_the_same_specification() {
        let spec = PcmSpec {
            sample_rate: 48_000,
            channels: 2,
            channel_mask: None,
            sample_format: crate::audio::PcmSampleFormat::F32,
            source_codec_is_lossless: false,
        };
        let mut buffer = PcmBuffer::new(4);

        assert!(buffer.push(block(spec, 2)).is_none());
        assert!(!buffer.is_ready());
        assert!(buffer.push(block(spec, 2)).is_none());
        assert!(buffer.is_ready());

        let output = buffer.take().expect("buffer should contain samples");
        assert_eq!(output.spec(), spec);
        assert_eq!(output.frames(), 4);
        assert_eq!(output.raw_samples().len(), 4 * spec.channels * 4);
    }

    #[test]
    fn emits_bounded_chunks_without_dropping_remaining_frames() {
        let spec = PcmSpec {
            sample_rate: 48_000,
            channels: 2,
            channel_mask: None,
            sample_format: crate::audio::PcmSampleFormat::F32,
            source_codec_is_lossless: false,
        };
        let mut buffer = PcmBuffer::new(4);

        buffer.push(block(spec, 10));

        let first = buffer.take().expect("first chunk should be available");
        let second = buffer.take().expect("second chunk should be available");
        let last = buffer.take().expect("remaining frames should be available");

        assert_eq!(first.frames(), 4);
        assert_eq!(second.frames(), 4);
        assert_eq!(last.frames(), 2);
        assert_eq!(first.raw_samples().len(), 4 * spec.channels * 4);
        assert_eq!(second.raw_samples().len(), 4 * spec.channels * 4);
        assert_eq!(last.raw_samples().len(), 2 * spec.channels * 4);
        assert!(!buffer.is_ready());
        assert!(buffer.take().is_none());
    }

    #[test]
    fn flushes_before_the_sample_specification_changes() {
        let stereo = PcmSpec {
            sample_rate: 48_000,
            channels: 2,
            channel_mask: None,
            sample_format: crate::audio::PcmSampleFormat::F32,
            source_codec_is_lossless: false,
        };
        let mono = PcmSpec {
            sample_rate: 44_100,
            channels: 1,
            channel_mask: None,
            sample_format: crate::audio::PcmSampleFormat::F32,
            source_codec_is_lossless: false,
        };
        let mut buffer = PcmBuffer::new(8);

        assert!(buffer.push(block(stereo, 2)).is_none());
        let previous = buffer.push(block(mono, 3)).expect("old spec must flush");

        assert_eq!(previous.spec(), stereo);
        assert_eq!(previous.frames(), 2);

        let current = buffer.take().expect("new spec should remain buffered");
        assert_eq!(current.spec(), mono);
        assert_eq!(current.frames(), 3);
    }

    #[test]
    fn reports_only_frames_still_waiting_in_the_pcm_buffer() {
        let spec = PcmSpec {
            sample_rate: 48_000,
            channels: 2,
            channel_mask: None,
            sample_format: crate::audio::PcmSampleFormat::F32,
            source_codec_is_lossless: false,
        };
        let mut buffer = PcmBuffer::new(256);

        assert!(buffer.push(block(spec, 480)).is_none());
        assert_eq!(buffer.duration(), Duration::from_millis(10));

        buffer.take().expect("the first chunk should be available");
        assert_eq!(buffer.duration(), Duration::from_secs_f64(224.0 / 48_000.0));
    }

    #[test]
    fn clear_discards_buffered_samples() {
        let spec = PcmSpec {
            sample_rate: 44_100,
            channels: 2,
            channel_mask: None,
            sample_format: crate::audio::PcmSampleFormat::F32,
            source_codec_is_lossless: false,
        };
        let mut buffer = PcmBuffer::new(2);

        assert!(buffer.push(block(spec, 2)).is_none());
        buffer.clear();

        assert!(!buffer.is_ready());
        assert!(buffer.take().is_none());
    }
}
