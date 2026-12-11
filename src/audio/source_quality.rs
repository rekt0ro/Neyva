use std::collections::{HashMap, VecDeque};
use std::f64::consts::TAU;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use serde::{Deserialize, Serialize};

use super::{PcmSampleFormat, TrackDecoder};

const FFT_SIZE: usize = 8_192;
const FFT_HOP: usize = FFT_SIZE / 2;
const TARGET_ANALYSIS_SECONDS: f32 = 30.0;
const MAX_DECODE_DURATION: Duration = Duration::from_secs(120);
const MIN_ANALYSIS_DURATION: f32 = 2.0;
const MAX_ANALYSIS_CHANNELS: usize = 2;
const SILENCE_GATE_DBFS: f32 = -70.0;
const MIN_BAND_BINS: usize = 4;

const CUTOFF_STEP_HZ: f32 = 125.0;
const MIN_CUTOFF_DROP_DB: f32 = 25.0;
const CUTOFF_GAP_HZ: f32 = 300.0;
const CUTOFF_BAND_REACH_HZ: f32 = 1_500.0;
const MIN_CUTOFF_BAND_HZ: f32 = 800.0;
const CUTOFF_NYQUIST_GUARD_HZ: f32 = 1_500.0;
const CUTOFF_SUB_BAND_COUNT: usize = 6;
const MIN_PRE_CUTOFF_SUB_BAND_OCCUPANCY: usize = 3;
const MAX_SUB_BAND_SPREAD_DB: f32 = 25.0;

const LOW_RATE_CUTOFF_MIN_HZ: f32 = 11_000.0;
const LOW_RATE_CUTOFF_MAX_HZ: f32 = 20_500.0;
const HI_RES_MIN_SAMPLE_RATE: u32 = 88_200;
const HI_RES_CUTOFF_MIN_HZ: f32 = 19_500.0;
const HI_RES_CUTOFF_MAX_HZ: f32 = 23_500.0;

const MIN_HI_RES_MARGIN_DB: f32 = 20.0;
const MAX_FLOOR_BITS: u32 = 24;
const MAX_PROBE_BITS: u32 = 24;
const PADDED_MAX_EFFECTIVE_BITS: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceQualityVerdict {
    LossyTranscodeSuspected,
    UpsampledTranscodeSuspected,
    ReducedBandwidthLossySuspected,
    PaddedBitDepthSuspected,
    HiRes,
    HiResNotConfirmed,
    CdQuality,
    StandardQuality,
    HighBitrateLossy,
    MediumBitrateLossy,
    LowBitrateLossy,
    VeryLowBitrateLossy,
    Unverified,
}

impl SourceQualityVerdict {
    pub const fn label(self) -> &'static str {
        match self {
            Self::LossyTranscodeSuspected => "Lossy transcode suspected",
            Self::UpsampledTranscodeSuspected => "Transcode suspected",
            Self::ReducedBandwidthLossySuspected => "Bandwidth cut suspected",
            Self::PaddedBitDepthSuspected => "Bit depth padded",
            Self::HiRes => "Hi-Res",
            Self::HiResNotConfirmed => "Hi-Res not confirmed",
            Self::CdQuality => "CD Quality",
            Self::StandardQuality => "Standard quality",
            Self::HighBitrateLossy => "High-bitrate lossy",
            Self::MediumBitrateLossy => "Medium-bitrate lossy",
            Self::LowBitrateLossy => "Low-bitrate lossy",
            Self::VeryLowBitrateLossy => "Very-low-bitrate lossy",
            Self::Unverified => "Unverified",
        }
    }

    pub const fn is_suspicious(self) -> bool {
        matches!(
            self,
            Self::LossyTranscodeSuspected
                | Self::UpsampledTranscodeSuspected
                | Self::ReducedBandwidthLossySuspected
                | Self::PaddedBitDepthSuspected
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceQualityReport {
    pub source_is_lossless_codec: bool,
    pub sample_rate: u32,
    pub channels: usize,
    pub sample_format: PcmSampleFormat,
    pub analyzed_seconds: f32,
    pub analysis_windows: usize,
    pub estimated_bitrate_kbps: Option<u64>,
    pub verdict: SourceQualityVerdict,
    pub spectral_cutoff_hz: Option<u32>,
    pub cutoff_drop_db: Option<f32>,
    pub post_cutoff_level_dbfs: Option<f32>,
    pub high_band_level_dbfs: Option<f32>,
    pub effective_bit_depth: Option<u32>,
}

const SOURCE_QUALITY_CACHE_CAPACITY: usize = 128;
const SOURCE_QUALITY_CACHE_NAMESPACE: &str = "source-quality-v1";
const SOURCE_QUALITY_POSITIVE_CACHE_TTL: Duration = Duration::from_secs(180 * 24 * 60 * 60);
const SOURCE_QUALITY_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SourceQualityCacheKey {
    path: PathBuf,
    file_size_bytes: u64,
    modified_ns: u128,
}

#[derive(Default)]
struct SourceQualityCache {
    entries: HashMap<SourceQualityCacheKey, SourceQualityReport>,
    insertion_order: VecDeque<SourceQualityCacheKey>,
}

impl SourceQualityCache {
    fn get(&mut self, key: &SourceQualityCacheKey) -> Option<SourceQualityReport> {
        let report = self.entries.get(key).cloned()?;
        if let Some(index) = self
            .insertion_order
            .iter()
            .position(|existing| existing == key)
            && let Some(key) = self.insertion_order.remove(index)
        {
            self.insertion_order.push_back(key);
        }
        Some(report)
    }

    fn insert(&mut self, key: SourceQualityCacheKey, report: SourceQualityReport) {
        self.insertion_order
            .retain(|existing| existing.path != key.path);
        self.entries.retain(|existing, _| existing.path != key.path);
        self.insertion_order.push_back(key.clone());
        self.entries.insert(key, report);

        while self.entries.len() > SOURCE_QUALITY_CACHE_CAPACITY {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    #[allow(dead_code)]
    fn clear(&mut self) {
        self.entries.clear();
        self.insertion_order.clear();
    }
}

static SOURCE_QUALITY_CACHE: OnceLock<Mutex<SourceQualityCache>> = OnceLock::new();

#[allow(dead_code)]
pub(crate) fn clear_source_quality_cache() {
    if let Some(cache) = SOURCE_QUALITY_CACHE.get() {
        cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

fn source_quality_cache_key(path: &Path) -> Option<SourceQualityCacheKey> {
    let metadata = fs::metadata(path).ok()?;
    let modified_ns = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();

    Some(SourceQualityCacheKey {
        path: fs::canonicalize(path).ok()?,
        file_size_bytes: metadata.len(),
        modified_ns,
    })
}

fn persistent_source_quality_cache_key(key: &SourceQualityCacheKey) -> String {
    format!(
        "{}\0{}\0{}",
        crate::database::path_to_database_key(&key.path),
        key.file_size_bytes,
        key.modified_ns
    )
}

fn cached_source_quality_report(key: &SourceQualityCacheKey) -> Option<SourceQualityReport> {
    SOURCE_QUALITY_CACHE
        .get_or_init(|| Mutex::new(SourceQualityCache::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(key)
}

fn cache_source_quality_report(key: SourceQualityCacheKey, report: SourceQualityReport) {
    SOURCE_QUALITY_CACHE
        .get_or_init(|| Mutex::new(SourceQualityCache::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, report);
}

impl SourceQualityReport {
    pub fn quality_label(&self) -> &'static str {
        self.verdict.label()
    }

    pub fn signal_summary(&self) -> String {
        let mut details = vec![format!("Signal assessment: {}", self.verdict.label())];

        if let Some(cutoff_hz) = self.spectral_cutoff_hz {
            details.push(format!(
                "Spectral cutoff: {:.1} kHz",
                cutoff_hz as f32 / 1_000.0
            ));
        }

        if let Some(drop_db) = self.cutoff_drop_db {
            details.push(format!("Cutoff drop: {drop_db:.1} dB"));
        }

        if let Some(level_dbfs) = self.post_cutoff_level_dbfs {
            details.push(format!("Level above cutoff: {level_dbfs:.1} dBFS/bin"));
        }

        if let Some(level_dbfs) = self.high_band_level_dbfs {
            details.push(format!("Content above 22.05 kHz: {level_dbfs:.1} dBFS/bin"));
        }

        if let Some(effective_bits) = self.effective_bit_depth
            && effective_bits < self.sample_format.bits_per_sample()
        {
            details.push(format!(
                "Effective bit depth: {effective_bits} bit (stored as {})",
                self.sample_format.bits_per_sample()
            ));
        }

        details.push(format!(
            "Analyzed {:.1} s of audio · {} FFT windows",
            self.analyzed_seconds, self.analysis_windows
        ));
        details.join("\n")
    }
}

struct CutoffMeasurement {
    frequency_hz: u32,
    drop_db: f32,
    post_cutoff_level_dbfs: f32,
}

struct SpectrumAnalyzer {
    sample_rate: u32,
    source_channels: usize,
    analyzed_channels: usize,
    samples: Vec<Vec<f32>>,
    write_index: usize,
    filled: usize,
    frames_since_analysis: usize,
    window: Vec<f64>,
    window_sum: f64,
    window_energy: f64,
    fft: Arc<dyn Fft<f64>>,
    fft_buffer: Vec<Complex<f64>>,
    fft_scratch: Vec<Complex<f64>>,
    power_sum: Vec<f64>,
    fft_windows: usize,
    active_windows: usize,
    probe_bits: u32,
    lsb_mask: u64,
}

impl SpectrumAnalyzer {
    fn new(sample_rate: u32, channels: usize) -> Self {
        let analyzed_channels = channels.min(MAX_ANALYSIS_CHANNELS);

        let window: Vec<f64> = (0..FFT_SIZE)
            .map(|index| {
                let phase = TAU * index as f64 / (FFT_SIZE - 1) as f64;
                0.358_75 - 0.488_29 * phase.cos() + 0.141_28 * (2.0 * phase).cos()
                    - 0.011_68 * (3.0 * phase).cos()
            })
            .collect();
        let window_sum = window.iter().sum::<f64>();
        let window_energy = window.iter().map(|value| value * value).sum::<f64>();

        let fft = FftPlanner::<f64>::new().plan_fft_forward(FFT_SIZE);
        let scratch_len = fft.get_inplace_scratch_len();

        Self {
            sample_rate,
            source_channels: channels,
            analyzed_channels,
            samples: vec![vec![0.0; FFT_SIZE]; analyzed_channels],
            write_index: 0,
            filled: 0,
            frames_since_analysis: 0,
            window,
            window_sum,
            window_energy,
            fft,
            fft_buffer: vec![Complex::new(0.0, 0.0); FFT_SIZE],
            fft_scratch: vec![Complex::new(0.0, 0.0); scratch_len],
            power_sum: vec![0.0; FFT_SIZE / 2 + 1],
            fft_windows: 0,
            active_windows: 0,
            probe_bits: 0,
            lsb_mask: 0,
        }
    }

    fn enable_bit_depth_probe(&mut self, container_bits: u32) {
        if (2..=MAX_PROBE_BITS).contains(&container_bits) {
            self.probe_bits = container_bits;
        }
    }

    fn probe_bit_depth(&mut self, frame: &[f32]) {
        let scale = (1_u64 << (self.probe_bits - 1)) as f64;
        for &sample in frame {
            if !sample.is_finite() {
                continue;
            }
            let scaled = f64::from(sample) * scale;
            let rounded = scaled.round();
            if (scaled - rounded).abs() > 0.01 {
                self.lsb_mask |= 1;
            } else {
                self.lsb_mask |= rounded.abs() as u64;
            }
        }
    }

    fn effective_bit_depth(&self) -> Option<u32> {
        if self.probe_bits == 0 || self.lsb_mask == 0 {
            return None;
        }
        Some(
            self.probe_bits
                .saturating_sub(self.lsb_mask.trailing_zeros())
                .max(1),
        )
    }

    fn push_interleaved(&mut self, samples: &[f32], channels: usize) -> Result<()> {
        if channels != self.source_channels || channels == 0 {
            bail!("Source channel count changed during quality analysis");
        }

        for frame in samples.chunks_exact(channels) {
            if self.probe_bits > 0 {
                self.probe_bit_depth(frame);
            }

            for (channel, ring) in self.samples.iter_mut().enumerate() {
                let sample = frame[channel];
                ring[self.write_index] = if sample.is_finite() {
                    sample.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
            }

            self.write_index = (self.write_index + 1) % FFT_SIZE;

            if self.filled < FFT_SIZE {
                self.filled += 1;
                if self.filled == FFT_SIZE {
                    self.analyze_window();
                    self.frames_since_analysis = 0;
                }
            } else {
                self.frames_since_analysis += 1;
                if self.frames_since_analysis >= FFT_HOP {
                    self.analyze_window();
                    self.frames_since_analysis = 0;
                }
            }
        }

        Ok(())
    }

    fn analyze_window(&mut self) {
        let mut has_active_channel = false;

        for channel in 0..self.analyzed_channels {
            let ring = &self.samples[channel];

            let energy = ring
                .iter()
                .map(|sample| f64::from(*sample) * f64::from(*sample))
                .sum::<f64>();
            let rms_dbfs = 10.0 * (energy / FFT_SIZE as f64).max(1.0e-24).log10();
            if rms_dbfs < f64::from(SILENCE_GATE_DBFS) {
                continue;
            }

            has_active_channel = true;
            for (index, output) in self.fft_buffer.iter_mut().enumerate() {
                let sample_index = (self.write_index + index) % FFT_SIZE;
                *output = Complex::new(f64::from(ring[sample_index]) * self.window[index], 0.0);
            }

            self.fft
                .process_with_scratch(&mut self.fft_buffer, &mut self.fft_scratch);

            for (total, bin) in self.power_sum.iter_mut().zip(self.fft_buffer.iter()) {
                *total += bin.norm_sqr();
            }

            self.fft_windows += 1;
        }

        if has_active_channel {
            self.active_windows += 1;
        }
    }

    fn band_level_dbfs(&self, low_hz: f32, high_hz: f32) -> Option<f32> {
        if self.fft_windows == 0 || high_hz <= low_hz {
            return None;
        }

        let bin_hz = self.sample_rate as f32 / FFT_SIZE as f32;
        let first_bin = (low_hz / bin_hz).ceil().max(1.0) as usize;
        let end_bin = (high_hz / bin_hz).floor().min((FFT_SIZE / 2) as f32) as usize;
        if end_bin < first_bin + MIN_BAND_BINS {
            return None;
        }

        let mean_power = self.power_sum[first_bin..end_bin].iter().sum::<f64>()
            / ((end_bin - first_bin) * self.fft_windows) as f64;
        let full_scale_tone_power = (self.window_sum * 0.5).powi(2);
        Some((10.0 * (mean_power / full_scale_tone_power).max(1.0e-24).log10()) as f32)
    }

    fn quantization_floor_dbfs(&self, bits: u32) -> f32 {
        let white_noise_bin_offset_db =
            10.0 * (4.0 * self.window_energy / self.window_sum.powi(2)).log10();
        (-6.02 * f64::from(bits.min(MAX_FLOOR_BITS)) + white_noise_bin_offset_db) as f32
    }

    fn band_occupancy(&self, low_hz: f32, high_hz: f32) -> usize {
        if high_hz <= low_hz {
            return 0;
        }

        let sub_band_width = (high_hz - low_hz) / CUTOFF_SUB_BAND_COUNT as f32;
        let levels = (0..CUTOFF_SUB_BAND_COUNT)
            .filter_map(|index| {
                let low = low_hz + index as f32 * sub_band_width;
                let high = low_hz + (index + 1) as f32 * sub_band_width;
                self.band_level_dbfs(low, high)
            })
            .collect::<Vec<_>>();
        let strongest = levels.iter().copied().fold(f32::NEG_INFINITY, f32::max);

        levels
            .into_iter()
            .filter(|level| *level >= strongest - MAX_SUB_BAND_SPREAD_DB)
            .count()
    }

    fn measure_cutoff_at(&self, candidate_hz: f32, nyquist: f32) -> Option<CutoffMeasurement> {
        let before_low = candidate_hz - CUTOFF_BAND_REACH_HZ;
        let before_high = candidate_hz - CUTOFF_GAP_HZ;
        let after_low = candidate_hz + CUTOFF_GAP_HZ;
        let after_high = (candidate_hz + CUTOFF_BAND_REACH_HZ).min(nyquist - 100.0);
        if after_high - after_low < MIN_CUTOFF_BAND_HZ {
            return None;
        }

        let before = self.band_level_dbfs(before_low, before_high)?;
        let after = self.band_level_dbfs(after_low, after_high)?;
        let drop_db = before - after;
        if drop_db < MIN_CUTOFF_DROP_DB {
            return None;
        }

        let tail_low = candidate_hz + CUTOFF_BAND_REACH_HZ;
        let tail_high = nyquist - 100.0;
        let tail = if tail_high - tail_low >= MIN_CUTOFF_BAND_HZ {
            self.band_level_dbfs(tail_low, tail_high)
        } else {
            None
        };
        if tail.is_some_and(|tail| tail > before - MIN_CUTOFF_DROP_DB) {
            return None;
        }

        if self.band_occupancy(before_low, before_high) < MIN_PRE_CUTOFF_SUB_BAND_OCCUPANCY {
            return None;
        }

        Some(CutoffMeasurement {
            frequency_hz: candidate_hz as u32,
            drop_db,
            post_cutoff_level_dbfs: after,
        })
    }

    fn find_sharp_cutoff(&self, min_hz: f32, max_hz: f32) -> Option<CutoffMeasurement> {
        let nyquist = self.sample_rate as f32 * 0.5;
        let last_candidate = max_hz.min(nyquist - CUTOFF_NYQUIST_GUARD_HZ);
        let mut candidate_hz = min_hz;
        let mut best: Option<CutoffMeasurement> = None;

        while candidate_hz <= last_candidate {
            if let Some(measurement) = self.measure_cutoff_at(candidate_hz, nyquist)
                && best
                    .as_ref()
                    .is_none_or(|current| measurement.drop_db > current.drop_db)
            {
                best = Some(measurement);
            }

            candidate_hz += CUTOFF_STEP_HZ;
        }

        best
    }

    fn high_band_level_dbfs(&self) -> Option<f32> {
        self.band_level_dbfs(22_050.0, self.sample_rate as f32 * 0.5 - 100.0)
    }

    fn has_high_resolution_content(&self, bits: u32) -> bool {
        self.high_band_level_dbfs().is_some_and(|high_band| {
            high_band >= self.quantization_floor_dbfs(bits) + MIN_HI_RES_MARGIN_DB
        })
    }

    fn analysis_windows(&self) -> usize {
        self.active_windows
    }

    fn active_seconds(&self) -> f32 {
        let windows = self.analysis_windows();
        if windows == 0 {
            return 0.0;
        }
        (windows + 1) as f32 * FFT_HOP as f32 / self.sample_rate.max(1) as f32
    }
}

pub fn analyze_source_quality(path: impl AsRef<Path>) -> Result<SourceQualityReport> {
    analyze_source_quality_impl(path.as_ref(), &|| false)?
        .ok_or_else(|| anyhow::anyhow!("Source quality analysis was unexpectedly cancelled"))
}

pub fn analyze_source_quality_cancellable(
    path: impl AsRef<Path>,
    is_cancelled: impl Fn() -> bool,
) -> Result<Option<SourceQualityReport>> {
    analyze_source_quality_impl(path.as_ref(), &is_cancelled)
}

fn analyze_source_quality_impl(
    path: &Path,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Option<SourceQualityReport>> {
    let started = Instant::now();
    if is_cancelled() {
        return Ok(None);
    }

    let cache_key = source_quality_cache_key(path);
    if let Some(key) = cache_key.as_ref() {
        if let Some(report) = cached_source_quality_report(key)
            && source_quality_cache_key(path).as_ref() == Some(key)
        {
            if is_cancelled() {
                return Ok(None);
            }
            tracing::debug!(
                track = %path.display(),
                cache_hit = true,
                persistent_cache_hit = false,
                processing_ms = started.elapsed().as_secs_f64() * 1_000.0,
                "Source quality analysis cache hit"
            );
            return Ok(Some(report));
        }

        let persistent_key = persistent_source_quality_cache_key(key);
        if let Some(cached) = crate::library::remote_cache::read::<SourceQualityReport>(
            SOURCE_QUALITY_CACHE_NAMESPACE,
            &persistent_key,
            SOURCE_QUALITY_POSITIVE_CACHE_TTL,
            SOURCE_QUALITY_NEGATIVE_CACHE_TTL,
        ) && source_quality_cache_key(path).as_ref() == Some(key)
        {
            if is_cancelled() {
                return Ok(None);
            }
            match cached {
                Some(report) => {
                    cache_source_quality_report(key.clone(), report.clone());
                    tracing::debug!(
                        track = %path.display(),
                        cache_hit = true,
                        persistent_cache_hit = true,
                        processing_ms = started.elapsed().as_secs_f64() * 1_000.0,
                        "Source quality analysis cache hit"
                    );
                    return Ok(Some(report));
                }
                None => {
                    tracing::debug!(
                        track = %path.display(),
                        cache_hit = true,
                        persistent_cache_hit = true,
                        negative_cache_hit = true,
                        processing_ms = started.elapsed().as_secs_f64() * 1_000.0,
                        "Source quality analysis skipped after a previous failure"
                    );
                    return Ok(None);
                }
            }
        }
    }

    tracing::debug!(
        track = %path.display(),
        fft_size = FFT_SIZE,
        target_analysis_seconds = TARGET_ANALYSIS_SECONDS,
        max_decode_seconds = MAX_DECODE_DURATION.as_secs(),
        cache_hit = false,
        "Source quality analysis started"
    );

    match analyze_source_quality_inner(path, is_cancelled) {
        Ok(Some(report)) => {
            if is_cancelled() {
                tracing::debug!(
                    track = %path.display(),
                    processing_ms = started.elapsed().as_secs_f64() * 1_000.0,
                    "Source quality analysis cancelled"
                );
                return Ok(None);
            }

            if let Some(key) = cache_key.as_ref()
                && source_quality_cache_key(path).as_ref() == Some(key)
            {
                cache_source_quality_report(key.clone(), report.clone());
                let persistent_key = persistent_source_quality_cache_key(key);
                if let Err(error) = crate::library::remote_cache::write(
                    SOURCE_QUALITY_CACHE_NAMESPACE,
                    &persistent_key,
                    Some(&report),
                ) {
                    tracing::debug!(
                        track = %path.display(),
                        %error,
                        "Could not persist source quality analysis"
                    );
                }
            }

            tracing::info!(
                track = %path.display(),
                source_is_lossless_codec = report.source_is_lossless_codec,
                sample_rate = report.sample_rate,
                sample_format = ?report.sample_format,
                channels = report.channels,
                analyzed_seconds = report.analyzed_seconds,
                analysis_windows = report.analysis_windows,
                estimated_bitrate_kbps = report.estimated_bitrate_kbps,
                effective_bit_depth = ?report.effective_bit_depth,
                verdict = report.verdict.label(),
                spectral_cutoff_hz = ?report.spectral_cutoff_hz,
                cutoff_drop_db = ?report.cutoff_drop_db,
                post_cutoff_level_dbfs = ?report.post_cutoff_level_dbfs,
                high_band_level_dbfs = ?report.high_band_level_dbfs,
                cache_hit = false,
                processing_ms = started.elapsed().as_secs_f64() * 1_000.0,
                "Source quality analysis completed"
            );
            Ok(Some(report))
        }
        Ok(None) => {
            tracing::debug!(
                track = %path.display(),
                processing_ms = started.elapsed().as_secs_f64() * 1_000.0,
                "Source quality analysis cancelled"
            );
            Ok(None)
        }
        Err(error) => {
            if !is_cancelled()
                && let Some(key) = cache_key.as_ref()
                && source_quality_cache_key(path).as_ref() == Some(key)
            {
                let persistent_key = persistent_source_quality_cache_key(key);
                if let Err(cache_error) = crate::library::remote_cache::write::<SourceQualityReport>(
                    SOURCE_QUALITY_CACHE_NAMESPACE,
                    &persistent_key,
                    None,
                ) {
                    tracing::debug!(
                        track = %path.display(),
                        %cache_error,
                        "Could not persist the unavailable source quality result"
                    );
                }
            }
            tracing::warn!(
                track = %path.display(),
                %error,
                processing_ms = started.elapsed().as_secs_f64() * 1_000.0,
                "Source quality analysis failed"
            );
            Err(error)
        }
    }
}

fn estimate_bitrate_kbps(file_size_bytes: u64, duration: Option<Duration>) -> Option<u64> {
    let duration_ms = duration?.as_millis();
    if file_size_bytes == 0 || duration_ms == 0 {
        return None;
    }

    Some(
        ((u128::from(file_size_bytes).saturating_mul(8) + duration_ms / 2) / duration_ms)
            .min(u128::from(u64::MAX)) as u64,
    )
}

fn lossy_quality_verdict(
    estimated_bitrate_kbps: Option<u64>,
    low_rate_cutoff: Option<&CutoffMeasurement>,
) -> SourceQualityVerdict {
    if estimated_bitrate_kbps.is_some_and(|bitrate| bitrate >= 200)
        && low_rate_cutoff.is_some_and(|cutoff| cutoff.frequency_hz < 18_000)
    {
        return SourceQualityVerdict::ReducedBandwidthLossySuspected;
    }

    match estimated_bitrate_kbps {
        Some(bitrate) if bitrate >= 256 => SourceQualityVerdict::HighBitrateLossy,
        Some(bitrate) if bitrate >= 160 => SourceQualityVerdict::MediumBitrateLossy,
        Some(bitrate) if bitrate >= 96 => SourceQualityVerdict::LowBitrateLossy,
        Some(_) => SourceQualityVerdict::VeryLowBitrateLossy,
        None => SourceQualityVerdict::Unverified,
    }
}

fn analyze_source_quality_inner(
    path: &Path,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Option<SourceQualityReport>> {
    if is_cancelled() {
        return Ok(None);
    }
    let mut decoder = TrackDecoder::open(path).with_context(|| {
        format!(
            "Could not open source for quality analysis: {}",
            path.display()
        )
    })?;
    let file_size_bytes = fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or_default();
    let estimated_bitrate_kbps = estimate_bitrate_kbps(file_size_bytes, decoder.duration());
    let mut analyzer: Option<SpectrumAnalyzer> = None;
    let mut source_sample_rate = 0_u32;
    let mut source_channels = 0_usize;
    let mut source_sample_format = PcmSampleFormat::S16;
    let mut source_is_lossless_codec = false;
    let mut max_decode_frames = 0_u64;
    let mut decoded_frames = 0_u64;

    loop {
        if is_cancelled() {
            return Ok(None);
        }
        let next_block = decoder.next_block();
        if is_cancelled() {
            return Ok(None);
        }
        let Some(block) = next_block? else {
            break;
        };
        let spec = block.spec();
        if analyzer.is_none() {
            source_sample_rate = spec.sample_rate;
            source_channels = spec.channels;
            source_sample_format = spec.sample_format;
            source_is_lossless_codec = spec.source_codec_is_lossless;
            max_decode_frames =
                u64::from(source_sample_rate).saturating_mul(MAX_DECODE_DURATION.as_secs());

            let mut new_analyzer = SpectrumAnalyzer::new(spec.sample_rate, spec.channels);
            let container_bits = spec.sample_format.bits_per_sample();
            if spec.source_codec_is_lossless && container_bits > 16 {
                new_analyzer.enable_bit_depth_probe(container_bits);
            }
            analyzer = Some(new_analyzer);
        } else if spec.sample_rate != source_sample_rate
            || spec.channels != source_channels
            || spec.sample_format != source_sample_format
        {
            bail!("Source audio format changed during quality analysis");
        }

        let remaining_frames = max_decode_frames.saturating_sub(decoded_frames);
        let frames = block
            .frames()
            .min(usize::try_from(remaining_frames).unwrap_or(usize::MAX));

        let mut enough_audio = false;
        if frames > 0 {
            let sample_count = frames.saturating_mul(source_channels);
            let active = analyzer
                .as_mut()
                .context("Source quality analyzer was not initialized")?;
            active.push_interleaved(&block.samples()[..sample_count], source_channels)?;
            decoded_frames = decoded_frames.saturating_add(frames as u64);
            enough_audio = active.active_seconds() >= TARGET_ANALYSIS_SECONDS;
        }

        if enough_audio || decoded_frames >= max_decode_frames {
            break;
        }
    }

    let analyzer = analyzer.context("Source contains no decodable audio samples")?;
    let analyzed_seconds = analyzer.active_seconds();
    let analysis_windows = analyzer.analysis_windows();
    if is_cancelled() {
        return Ok(None);
    }

    let is_hi_res_rate = source_sample_rate >= HI_RES_MIN_SAMPLE_RATE;
    let container_bits = source_sample_format.bits_per_sample();
    let effective_bit_depth = analyzer.effective_bit_depth();

    let low_rate_cutoff = analyzer.find_sharp_cutoff(
        LOW_RATE_CUTOFF_MIN_HZ,
        if is_hi_res_rate {
            HI_RES_CUTOFF_MIN_HZ
        } else {
            LOW_RATE_CUTOFF_MAX_HZ
        },
    );
    let hi_res_cutoff = if is_hi_res_rate {
        analyzer.find_sharp_cutoff(HI_RES_CUTOFF_MIN_HZ, HI_RES_CUTOFF_MAX_HZ)
    } else {
        None
    };
    let high_band_level_dbfs = if is_hi_res_rate {
        analyzer.high_band_level_dbfs()
    } else {
        None
    };

    let selected_cutoff = hi_res_cutoff.as_ref().or(low_rate_cutoff.as_ref());
    let (spectral_cutoff_hz, cutoff_drop_db, post_cutoff_level_dbfs) = selected_cutoff
        .map(|cutoff| {
            (
                Some(cutoff.frequency_hz),
                Some(cutoff.drop_db),
                Some(cutoff.post_cutoff_level_dbfs),
            )
        })
        .unwrap_or((None, None, None));

    let padded_bit_depth = container_bits > 16
        && effective_bit_depth.is_some_and(|bits| bits <= PADDED_MAX_EFFECTIVE_BITS);

    let verdict = if analyzed_seconds < MIN_ANALYSIS_DURATION || analysis_windows < 2 {
        SourceQualityVerdict::Unverified
    } else if source_is_lossless_codec {
        if hi_res_cutoff.is_some() {
            SourceQualityVerdict::UpsampledTranscodeSuspected
        } else if low_rate_cutoff.is_some() {
            SourceQualityVerdict::LossyTranscodeSuspected
        } else if padded_bit_depth {
            SourceQualityVerdict::PaddedBitDepthSuspected
        } else if is_hi_res_rate {
            if analyzer.has_high_resolution_content(effective_bit_depth.unwrap_or(container_bits)) {
                SourceQualityVerdict::HiRes
            } else {
                SourceQualityVerdict::HiResNotConfirmed
            }
        } else if source_sample_rate == 44_100 && container_bits == 16 {
            SourceQualityVerdict::CdQuality
        } else {
            SourceQualityVerdict::StandardQuality
        }
    } else {
        lossy_quality_verdict(estimated_bitrate_kbps, low_rate_cutoff.as_ref())
    };

    Ok(Some(SourceQualityReport {
        source_is_lossless_codec,
        sample_rate: source_sample_rate,
        channels: source_channels,
        sample_format: source_sample_format,
        analyzed_seconds,
        analysis_windows,
        estimated_bitrate_kbps,
        verdict,
        spectral_cutoff_hz,
        cutoff_drop_db,
        post_cutoff_level_dbfs,
        high_band_level_dbfs,
        effective_bit_depth,
    }))
}

#[cfg(test)]
mod tests {
    use std::f64::consts::{PI, TAU};
    use std::time::Duration;

    use rustfft::FftPlanner;
    use rustfft::num_complex::Complex;

    use super::{FFT_SIZE, MIN_CUTOFF_DROP_DB, SpectrumAnalyzer, estimate_bitrate_kbps};

    const TEST_SIGNAL_LEN: usize = 1 << 19;
    const TEST_LEVEL_DBFS: f32 = -22.0;

    struct Xorshift(u64);

    impl Xorshift {
        fn unit(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1_u64 << 53) as f64
        }

        fn gaussian(&mut self) -> f64 {
            let u1 = self.unit().max(1.0e-12);
            let u2 = self.unit();
            (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
        }
    }

    fn shaped_noise(
        sample_rate: u32,
        lowpass_hz: Option<f32>,
        rms_dbfs: f32,
        seed: u64,
    ) -> Vec<f32> {
        let mut rng = Xorshift(seed);
        let mut planner = FftPlanner::<f64>::new();
        let forward = planner.plan_fft_forward(TEST_SIGNAL_LEN);
        let inverse = planner.plan_fft_inverse(TEST_SIGNAL_LEN);

        let mut buffer: Vec<Complex<f64>> = (0..TEST_SIGNAL_LEN)
            .map(|_| Complex::new(rng.gaussian(), 0.0))
            .collect();
        forward.process(&mut buffer);

        for (index, bin) in buffer.iter_mut().enumerate() {
            let mirrored = index.min(TEST_SIGNAL_LEN - index);
            let frequency = mirrored as f64 * f64::from(sample_rate) / TEST_SIGNAL_LEN as f64;
            let mut gain = 1.0 / (1.0 + frequency / 150.0).powf(1.4);
            if let Some(cutoff) = lowpass_hz {
                let t = ((f64::from(cutoff) + 100.0 - frequency) / 200.0).clamp(0.0, 1.0);
                gain *= 0.5 - 0.5 * (PI * t).cos();
            }
            *bin *= gain;
        }

        inverse.process(&mut buffer);
        let rms = (buffer.iter().map(|value| value.re * value.re).sum::<f64>()
            / TEST_SIGNAL_LEN as f64)
            .sqrt();
        let scale = 10.0_f64.powf(f64::from(rms_dbfs) / 20.0) / rms;
        buffer
            .iter()
            .map(|value| (value.re * scale) as f32)
            .collect()
    }

    fn quantize_with_dither(samples: &mut [f32], bits: u32, seed: u64) {
        let mut rng = Xorshift(seed);
        let scale = f64::from(1_u32 << (bits - 1));
        for sample in samples.iter_mut() {
            let dither = rng.unit() + rng.unit() - 1.0;
            let value = (f64::from(*sample) * scale + dither)
                .round()
                .clamp(-scale, scale - 1.0);
            *sample = (value / scale) as f32;
        }
    }

    fn signal(sample_rate: u32, lowpass_hz: Option<f32>, bits: u32, seed: u64) -> Vec<f32> {
        let mut samples = shaped_noise(sample_rate, lowpass_hz, TEST_LEVEL_DBFS, seed);
        quantize_with_dither(&mut samples, bits, seed ^ 0x9E37_79B9);
        samples
    }

    fn analyze(samples: &[f32], sample_rate: u32) -> SpectrumAnalyzer {
        let mut analyzer = SpectrumAnalyzer::new(sample_rate, 1);
        analyzer
            .push_interleaved(samples, 1)
            .expect("synthetic mono source should be accepted");
        analyzer
    }

    #[test]
    fn active_duration_counts_each_stereo_window_once_when_one_channel_is_silent() {
        let sample_rate = 44_100;
        let frames = sample_rate as usize * 4;
        let mut samples = Vec::with_capacity(frames * 2);

        for index in 0..frames {
            let phase = TAU * 1_000.0 * index as f64 / f64::from(sample_rate);
            samples.extend([(phase.sin() * 0.1) as f32, 0.0]);
        }

        let mut analyzer = SpectrumAnalyzer::new(sample_rate, 2);
        analyzer
            .push_interleaved(&samples, 2)
            .expect("stereo source should be accepted");

        let active_seconds = analyzer.active_seconds();
        assert!(
            (3.8..4.2).contains(&active_seconds),
            "expected approximately 4 seconds of active audio, got {active_seconds:.3}"
        );
        assert!(analyzer.analysis_windows() >= 40);
    }

    #[test]
    fn estimates_average_bitrate_in_kilobits_per_second() {
        assert_eq!(
            estimate_bitrate_kbps(120_000, Some(Duration::from_secs(3))),
            Some(320)
        );
        assert_eq!(estimate_bitrate_kbps(0, Some(Duration::from_secs(3))), None);
        assert_eq!(estimate_bitrate_kbps(120_000, Some(Duration::ZERO)), None);
    }

    #[test]
    fn detects_a_sharp_lossy_encoder_cutoff() {
        let analyzer = analyze(&signal(44_100, Some(16_000.0), 16, 1), 44_100);
        let cutoff = analyzer
            .find_sharp_cutoff(11_000.0, 20_500.0)
            .expect("a sharp 16 kHz low-pass should be detected");

        assert!((15_500..=16_500).contains(&cutoff.frequency_hz));
        assert!(cutoff.drop_db >= MIN_CUTOFF_DROP_DB);
    }

    #[test]
    fn detects_the_high_cutoff_of_a_320k_class_transcode() {
        let analyzer = analyze(&signal(44_100, Some(20_200.0), 16, 2), 44_100);
        let cutoff = analyzer
            .find_sharp_cutoff(11_000.0, 20_500.0)
            .expect("a ~20 kHz low-pass should be detected at 44.1 kHz");

        assert!((19_500..=20_500).contains(&cutoff.frequency_hz));
    }

    #[test]
    fn does_not_flag_full_band_music() {
        let analyzer = analyze(&signal(44_100, None, 16, 3), 44_100);
        assert!(analyzer.find_sharp_cutoff(11_000.0, 20_500.0).is_none());
    }

    #[test]
    fn does_not_flag_a_normal_cd_resampler_edge() {
        let analyzer = analyze(&signal(44_100, Some(21_500.0), 16, 4), 44_100);
        assert!(analyzer.find_sharp_cutoff(11_000.0, 20_500.0).is_none());
    }

    #[test]
    fn does_not_flag_quiet_full_band_music() {
        let mut samples = shaped_noise(44_100, None, -45.0, 5);
        quantize_with_dither(&mut samples, 16, 6);
        let analyzer = analyze(&samples, 44_100);
        assert!(analyzer.find_sharp_cutoff(11_000.0, 20_500.0).is_none());
    }

    #[test]
    fn silence_is_gated_out_of_the_analysis() {
        let mut samples = vec![0.0_f32; 44_100 * 20];
        samples.extend(signal(44_100, Some(16_000.0), 16, 7));
        let analyzer = analyze(&samples, 44_100);

        assert!(analyzer.active_seconds() > 10.0 && analyzer.active_seconds() < 13.0);
        assert!(analyzer.find_sharp_cutoff(11_000.0, 20_500.0).is_some());
    }

    #[test]
    fn detects_a_cd_rate_cutoff_inside_a_hi_res_file() {
        let analyzer = analyze(&signal(96_000, Some(21_500.0), 24, 8), 96_000);
        let cutoff = analyzer
            .find_sharp_cutoff(19_500.0, 23_500.0)
            .expect("a CD-rate cutoff should be detected in a hi-res container");

        assert!((20_500..=22_500).contains(&cutoff.frequency_hz));
        assert!(!analyzer.has_high_resolution_content(24));
    }

    #[test]
    fn recognizes_signal_content_above_the_cd_band() {
        let analyzer = analyze(&signal(96_000, None, 24, 9), 96_000);

        assert!(analyzer.find_sharp_cutoff(19_500.0, 23_500.0).is_none());
        assert!(analyzer.has_high_resolution_content(24));
    }

    #[test]
    fn detects_16_bit_audio_padded_into_a_24_bit_container() {
        let mut padded = SpectrumAnalyzer::new(44_100, 1);
        padded.enable_bit_depth_probe(24);
        padded
            .push_interleaved(&signal(44_100, None, 16, 10), 1)
            .expect("padded fixture should be accepted");
        assert_eq!(padded.effective_bit_depth(), Some(16));

        let mut genuine = SpectrumAnalyzer::new(44_100, 1);
        genuine.enable_bit_depth_probe(24);
        genuine
            .push_interleaved(&signal(44_100, None, 24, 11), 1)
            .expect("24-bit fixture should be accepted");
        assert_eq!(genuine.effective_bit_depth(), Some(24));
    }

    #[test]
    fn lossy_bitrate_and_bandwidth_separate_normal_mp3_128_from_fake_320() {
        let cutoff = super::CutoffMeasurement {
            frequency_hz: 16_000,
            drop_db: 28.0,
            post_cutoff_level_dbfs: -92.0,
        };

        assert_eq!(
            super::lossy_quality_verdict(Some(128), Some(&cutoff)),
            super::SourceQualityVerdict::LowBitrateLossy
        );
        assert_eq!(
            super::lossy_quality_verdict(Some(320), None),
            super::SourceQualityVerdict::HighBitrateLossy
        );
        assert_eq!(
            super::lossy_quality_verdict(Some(320), Some(&cutoff)),
            super::SourceQualityVerdict::ReducedBandwidthLossySuspected
        );
    }

    #[test]
    fn fft_uses_a_fixed_power_of_two_window() {
        assert_eq!(FFT_SIZE, 8_192);
    }

    #[test]
    fn cancelled_source_analysis_does_not_open_the_file() {
        let result =
            super::analyze_source_quality_cancellable("/this/path/does/not/exist.flac", || true)
                .expect("cancellation should not be an error");

        assert!(result.is_none());
    }

    fn cache_fixture_report(
        verdict: super::SourceQualityVerdict,
        lossless: bool,
    ) -> super::SourceQualityReport {
        super::SourceQualityReport {
            source_is_lossless_codec: lossless,
            sample_rate: 44_100,
            channels: 2,
            sample_format: super::PcmSampleFormat::S16,
            analyzed_seconds: 4.0,
            analysis_windows: 20,
            estimated_bitrate_kbps: Some(1_411),
            verdict,
            spectral_cutoff_hz: None,
            cutoff_drop_db: None,
            post_cutoff_level_dbfs: None,
            high_band_level_dbfs: None,
            effective_bit_depth: None,
        }
    }

    #[test]
    fn source_quality_reports_round_trip_through_persistent_cache_encoding() {
        let report = cache_fixture_report(super::SourceQualityVerdict::CdQuality, true);
        let encoded = serde_json::to_vec(&report)
            .expect("source quality report should serialize for persistent caching");
        let decoded: super::SourceQualityReport = serde_json::from_slice(&encoded)
            .expect("source quality report should deserialize from persistent caching");

        assert_eq!(decoded, report);
    }

    #[test]
    fn source_quality_cache_invalidates_changed_file_metadata() {
        let directory = tempfile::tempdir().expect("temporary directory should be available");
        let path = directory.path().join("track.flac");
        std::fs::write(&path, b"first source").expect("source fixture should be created");
        let first_key =
            super::source_quality_cache_key(&path).expect("source metadata should be readable");
        let report = cache_fixture_report(super::SourceQualityVerdict::CdQuality, true);
        let mut cache = super::SourceQualityCache::default();
        cache.insert(first_key.clone(), report.clone());
        assert_eq!(cache.get(&first_key), Some(report.clone()));

        std::fs::write(&path, b"replacement source with a different size")
            .expect("updated source fixture should be written");
        let second_key =
            super::source_quality_cache_key(&path).expect("updated metadata should be readable");

        assert_ne!(first_key, second_key);
        assert_ne!(
            super::persistent_source_quality_cache_key(&first_key),
            super::persistent_source_quality_cache_key(&second_key)
        );
        assert_eq!(cache.get(&second_key), None);
        cache.insert(second_key.clone(), report.clone());
        assert_eq!(cache.get(&first_key), None);
        assert_eq!(cache.get(&second_key), Some(report));
    }

    #[test]
    fn source_quality_cache_promotes_hits_before_evicting_old_entries() {
        let report = cache_fixture_report(super::SourceQualityVerdict::CdQuality, true);
        let mut cache = super::SourceQualityCache::default();
        for index in 0..super::SOURCE_QUALITY_CACHE_CAPACITY {
            cache.insert(
                super::SourceQualityCacheKey {
                    path: std::path::PathBuf::from(format!("/{index}.flac")),
                    file_size_bytes: index as u64,
                    modified_ns: index as u128,
                },
                report.clone(),
            );
        }

        let frequently_used = super::SourceQualityCacheKey {
            path: std::path::PathBuf::from("/0.flac"),
            file_size_bytes: 0,
            modified_ns: 0,
        };
        assert_eq!(cache.get(&frequently_used), Some(report.clone()));
        cache.insert(
            super::SourceQualityCacheKey {
                path: std::path::PathBuf::from("/new.flac"),
                file_size_bytes: 1,
                modified_ns: 1,
            },
            report,
        );

        assert!(cache.entries.contains_key(&frequently_used));
        assert!(
            !cache
                .entries
                .keys()
                .any(|key| key.path == std::path::Path::new("/1.flac"))
        );
    }

    #[test]
    fn source_quality_cache_stays_within_its_capacity() {
        let report = cache_fixture_report(super::SourceQualityVerdict::HighBitrateLossy, false);
        let mut cache = super::SourceQualityCache::default();
        for index in 0..=super::SOURCE_QUALITY_CACHE_CAPACITY {
            cache.insert(
                super::SourceQualityCacheKey {
                    path: std::path::PathBuf::from(format!("/{index}.flac")),
                    file_size_bytes: index as u64,
                    modified_ns: index as u128,
                },
                report.clone(),
            );
        }

        assert_eq!(cache.entries.len(), super::SOURCE_QUALITY_CACHE_CAPACITY);
        assert!(
            !cache
                .entries
                .keys()
                .any(|key| key.path == std::path::Path::new("/0.flac"))
        );
    }

    #[test]
    fn clearing_source_quality_cache_removes_entries_and_recency() {
        let mut cache = super::SourceQualityCache::default();
        cache.insert(
            super::SourceQualityCacheKey {
                path: std::path::PathBuf::from("/example.flac"),
                file_size_bytes: 42,
                modified_ns: 7,
            },
            cache_fixture_report(super::SourceQualityVerdict::CdQuality, true),
        );
        assert_eq!(cache.entries.len(), 1);

        cache.clear();

        assert!(cache.entries.is_empty());
        assert!(cache.insertion_order.is_empty());
    }
}
