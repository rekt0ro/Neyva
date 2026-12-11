use std::f32::consts::TAU;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use super::VISUALIZER_BANDS;

const FFT_SIZE: usize = 1024;
const FFT_HOP: usize = 256;
const MIN_FREQUENCY: f32 = 40.0;
const MAX_FREQUENCY: f32 = 18_000.0;
const ATTACK_SECONDS: f32 = 0.025;
const RELEASE_SECONDS: f32 = 0.100;

pub(super) struct VisualizerAnalyzer {
    sample_rate: u32,
    samples: [f32; FFT_SIZE],
    window: [f32; FFT_SIZE],
    window_sum: f32,
    write_index: usize,
    filled: usize,
    frames_since_analysis: usize,
    levels: [f32; VISUALIZER_BANDS],
    band_bins: [(usize, usize); VISUALIZER_BANDS],
    fft: Arc<dyn Fft<f32>>,
    fft_buffer: Vec<Complex<f32>>,
}

impl Default for VisualizerAnalyzer {
    fn default() -> Self {
        Self::new(0)
    }
}

impl VisualizerAnalyzer {
    pub(super) fn new(sample_rate: u32) -> Self {
        let mut window = [0.0_f32; FFT_SIZE];
        let mut window_sum = 0.0_f32;
        for (index, value) in window.iter_mut().enumerate() {
            *value = 0.5 - 0.5 * (TAU * index as f32 / (FFT_SIZE - 1) as f32).cos();
            window_sum += *value;
        }

        let fft = FftPlanner::<f32>::new().plan_fft_forward(FFT_SIZE);
        let band_bins = frequency_band_bins(sample_rate);

        Self {
            sample_rate,
            samples: [0.0; FFT_SIZE],
            window,
            window_sum,
            write_index: 0,
            filled: 0,
            frames_since_analysis: 0,
            levels: [0.0; VISUALIZER_BANDS],
            band_bins,
            fft,
            fft_buffer: vec![Complex::new(0.0, 0.0); FFT_SIZE],
        }
    }

    #[cfg(any(test, feature = "alsa-direct"))]
    pub(super) fn set_sample_rate(&mut self, sample_rate: u32) {
        if self.sample_rate != sample_rate {
            self.sample_rate = sample_rate;
            self.band_bins = frequency_band_bins(sample_rate);
            self.reset();
        }
    }

    pub(super) fn reset(&mut self) {
        self.samples.fill(0.0);
        self.write_index = 0;
        self.filled = 0;
        self.frames_since_analysis = 0;
        self.levels.fill(0.0);
    }

    pub(super) fn push_sample(&mut self, sample: f32) {
        if self.sample_rate == 0 {
            return;
        }

        self.samples[self.write_index] = if sample.is_finite() {
            sample.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        self.write_index = (self.write_index + 1) % FFT_SIZE;

        if self.filled < FFT_SIZE {
            self.filled += 1;
            if self.filled == FFT_SIZE {
                self.analyze(FFT_SIZE);
            }
        } else {
            self.frames_since_analysis += 1;
            if self.frames_since_analysis >= FFT_HOP {
                self.analyze(FFT_HOP);
                self.frames_since_analysis = 0;
            }
        }
    }

    #[cfg(any(test, feature = "alsa-direct"))]
    pub(super) fn push_interleaved(&mut self, samples: &[f32], channels: usize, gain: f32) {
        if channels == 0 {
            return;
        }

        for frame in samples.chunks_exact(channels) {
            let mono = frame.iter().copied().sum::<f32>() / channels as f32;
            self.push_sample(mono * gain);
        }
    }

    pub(super) fn levels(&self) -> [f32; VISUALIZER_BANDS] {
        self.levels
    }

    fn analyze(&mut self, elapsed_frames: usize) {
        if self.sample_rate == 0 || self.filled < FFT_SIZE {
            return;
        }

        for (index, output) in self.fft_buffer.iter_mut().enumerate() {
            let sample_index = (self.write_index + index) % FFT_SIZE;
            *output = Complex::new(self.samples[sample_index] * self.window[index], 0.0);
        }

        self.fft.process(&mut self.fft_buffer);

        let mut peaks = [0.0_f32; VISUALIZER_BANDS];
        for (peak, (first_bin, end_bin)) in peaks.iter_mut().zip(self.band_bins) {
            let magnitude_squared = self.fft_buffer[first_bin..end_bin]
                .iter()
                .map(|bin| bin.norm_sqr())
                .fold(0.0_f32, f32::max);
            let magnitude = magnitude_squared.sqrt() * 2.0 / self.window_sum;
            let decibels = 20.0 * magnitude.max(1.0e-6).log10();
            *peak = ((decibels + 60.0) / 60.0).clamp(0.0, 1.0);
        }

        smooth_visualizer_levels(&mut self.levels, &peaks, elapsed_frames, self.sample_rate);
    }
}

fn frequency_band_bins(sample_rate: u32) -> [(usize, usize); VISUALIZER_BANDS] {
    let maximum_frequency = MAX_FREQUENCY.min(sample_rate as f32 * 0.5);
    if maximum_frequency <= MIN_FREQUENCY {
        return [(1, 2); VISUALIZER_BANDS];
    }

    let frequency_ratio = maximum_frequency / MIN_FREQUENCY;
    std::array::from_fn(|band| {
        let lower_frequency =
            MIN_FREQUENCY * frequency_ratio.powf(band as f32 / VISUALIZER_BANDS as f32);
        let upper_frequency =
            MIN_FREQUENCY * frequency_ratio.powf((band + 1) as f32 / VISUALIZER_BANDS as f32);
        let first_bin = ((lower_frequency * FFT_SIZE as f32 / sample_rate as f32).floor() as usize)
            .clamp(1, FFT_SIZE / 2);
        let end_bin = ((upper_frequency * FFT_SIZE as f32 / sample_rate as f32).ceil() as usize)
            .clamp(first_bin + 1, FFT_SIZE / 2 + 1);
        (first_bin, end_bin)
    })
}

fn smooth_visualizer_levels(
    levels: &mut [f32; VISUALIZER_BANDS],
    peaks: &[f32; VISUALIZER_BANDS],
    frames: usize,
    sample_rate: u32,
) {
    if frames == 0 || sample_rate == 0 {
        return;
    }

    let elapsed = frames as f32 / sample_rate as f32;
    let attack = 1.0 - (-elapsed / ATTACK_SECONDS).exp();
    let release = 1.0 - (-elapsed / RELEASE_SECONDS).exp();

    for (level, peak) in levels.iter_mut().zip(peaks) {
        let target = peak.clamp(0.0, 1.0);
        let coefficient = if target > *level { attack } else { release };
        *level += (target - *level) * coefficient;
        *level = level.clamp(0.0, 1.0);
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use super::{FFT_SIZE, VisualizerAnalyzer};
    use crate::audio::VISUALIZER_BANDS;

    fn dominant_band(levels: &[f32; VISUALIZER_BANDS]) -> usize {
        levels
            .iter()
            .enumerate()
            .max_by(|left, right| left.1.total_cmp(right.1))
            .map_or(0, |(index, _)| index)
    }

    #[test]
    fn visualizer_separates_low_and_high_frequency_energy() {
        let mut low_frequency = VisualizerAnalyzer::new(48_000);
        let mut high_frequency = VisualizerAnalyzer::new(48_000);

        for frame in 0..FFT_SIZE * 4 {
            let time = frame as f32 / 48_000.0;
            low_frequency.push_sample((TAU * 100.0 * time).sin() * 0.8);
            high_frequency.push_sample((TAU * 6_000.0 * time).sin() * 0.8);
        }

        let low_band = dominant_band(&low_frequency.levels());
        let high_band = dominant_band(&high_frequency.levels());

        assert!((2..10).contains(&low_band));
        assert!((22..31).contains(&high_band));
        assert!(high_band > low_band);
    }

    #[test]
    fn visualizer_updates_frequency_bands_when_sample_rate_changes() {
        let mut analyzer = VisualizerAnalyzer::new(0);
        analyzer.set_sample_rate(48_000);

        for frame in 0..FFT_SIZE * 4 {
            let time = frame as f32 / 48_000.0;
            analyzer.push_sample((TAU * 6_000.0 * time).sin() * 0.8);
        }

        let high_band = dominant_band(&analyzer.levels());
        assert!((22..31).contains(&high_band));
    }

    #[test]
    fn visualizer_responds_within_a_thirty_fps_frame() {
        let mut analyzer = VisualizerAnalyzer::new(48_000);

        for frame in 0..1_600 {
            let time = frame as f32 / 48_000.0;
            analyzer.push_sample((TAU * 1_000.0 * time).sin() * 0.8);
        }

        let active_level = analyzer.levels().iter().copied().fold(0.0_f32, f32::max);
        assert!(active_level > 0.5);

        for _ in 0..1_600 {
            analyzer.push_sample(0.0);
        }

        let released_level = analyzer.levels().iter().copied().fold(0.0_f32, f32::max);
        assert!(released_level < active_level);
    }

    #[test]
    fn visualizer_analysis_is_independent_of_input_chunk_boundaries() {
        let mut samples = Vec::with_capacity(FFT_SIZE * 8 * 2);
        for frame in 0..FFT_SIZE * 8 {
            let time = frame as f32 / 48_000.0;
            let left = (TAU * 440.0 * time).sin() * 0.7;
            let right = (TAU * 880.0 * time).sin() * 0.5;
            samples.extend_from_slice(&[left, right]);
        }

        let mut one_block = VisualizerAnalyzer::new(48_000);
        one_block.push_interleaved(&samples, 2, 1.0);

        let mut split_blocks = VisualizerAnalyzer::new(48_000);
        for block in samples.chunks(240 * 2) {
            split_blocks.push_interleaved(block, 2, 1.0);
        }

        for (whole, split) in one_block.levels().iter().zip(split_blocks.levels()) {
            assert!((whole - split).abs() < 0.000_01);
        }
    }

    #[test]
    fn visualizer_reset_clears_analysis_history() {
        let mut analyzer = VisualizerAnalyzer::new(48_000);
        for frame in 0..FFT_SIZE * 2 {
            let time = frame as f32 / 48_000.0;
            analyzer.push_sample((TAU * 1_000.0 * time).sin() * 0.8);
        }
        assert!(analyzer.levels().iter().any(|level| *level > 0.0));

        analyzer.reset();

        assert!(analyzer.levels().iter().all(|level| *level == 0.0));
    }
}
