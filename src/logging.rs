use std::collections::HashMap;
use std::fmt;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::Metadata;
use tracing::field::{Field, Visit};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::fmt::format::{FormatFields, Writer};
use tracing_subscriber::fmt::writer::MakeWriter;

const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const MAX_RATE_LIMIT_ENTRIES: usize = 2_048;

type RateLimitState = Arc<Mutex<HashMap<String, RateLimitEntry>>>;

struct RateLimitEntry {
    last_emitted: Instant,
    suppressed: u64,
}

struct RateLimitedMakeWriter<M> {
    inner: M,
    state: RateLimitState,
}

impl<M> RateLimitedMakeWriter<M> {
    fn new(inner: M) -> Self {
        Self {
            inner,
            state: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl<'a, M> MakeWriter<'a> for RateLimitedMakeWriter<M>
where
    M: MakeWriter<'a>,
{
    type Writer = RateLimitedWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RateLimitedWriter {
            inner: self.inner.make_writer(),
            state: Arc::clone(&self.state),
            buffer: Vec::new(),
        }
    }

    fn make_writer_for(&'a self, metadata: &Metadata<'_>) -> Self::Writer {
        RateLimitedWriter {
            inner: self.inner.make_writer_for(metadata),
            state: Arc::clone(&self.state),
            buffer: Vec::new(),
        }
    }
}

struct RateLimitedWriter<W> {
    inner: W,
    state: RateLimitState,
    buffer: Vec<u8>,
}

impl<W: Write> RateLimitedWriter<W> {
    fn emit_line(&mut self, line: &[u8]) -> io::Result<()> {
        let Some(key) = rate_limit_key(line) else {
            return self.inner.write_all(line);
        };

        let now = Instant::now();
        let suppressed = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            if let Some(entry) = state.get_mut(&key) {
                if now.duration_since(entry.last_emitted) < RATE_LIMIT_WINDOW {
                    entry.suppressed = entry.suppressed.saturating_add(1);
                    return Ok(());
                }

                let suppressed = entry.suppressed;
                entry.last_emitted = now;
                entry.suppressed = 0;
                suppressed
            } else {
                if state.len() >= MAX_RATE_LIMIT_ENTRIES {
                    state.retain(|_, entry| {
                        now.duration_since(entry.last_emitted) < Duration::from_secs(240)
                    });
                    if state.len() >= MAX_RATE_LIMIT_ENTRIES {
                        let oldest_key = state
                            .iter()
                            .min_by_key(|(_, entry)| entry.last_emitted)
                            .map(|(key, _)| key.clone());
                        if let Some(oldest_key) = oldest_key {
                            state.remove(&oldest_key);
                        }
                    }
                }

                state.insert(
                    key,
                    RateLimitEntry {
                        last_emitted: now,
                        suppressed: 0,
                    },
                );
                0
            }
        };

        if suppressed == 0 {
            self.inner.write_all(line)
        } else {
            self.inner
                .write_all(&add_suppression_summary(line, suppressed))
        }
    }
}

impl<W: Write> Write for RateLimitedWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(buffer);

        while let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let remaining = self.buffer.split_off(newline + 1);
            let line = std::mem::replace(&mut self.buffer, remaining);
            self.emit_line(&line)?;
        }

        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            self.emit_line(&line)?;
        }
        self.inner.flush()
    }
}

fn rate_limit_key(line: &[u8]) -> Option<String> {
    let line = std::str::from_utf8(line)
        .ok()?
        .trim_end_matches(['\r', '\n']);

    let event = line
        .find(" WARN ")
        .map(|index| &line[index + 1..])
        .or_else(|| line.find(" ERROR ").map(|index| &line[index + 1..]))
        .or_else(|| line.strip_prefix("WARN "))
        .or_else(|| line.strip_prefix("ERROR "))?;

    Some(event.to_owned())
}

fn add_suppression_summary(line: &[u8], suppressed: u64) -> Vec<u8> {
    let has_newline = line.last() == Some(&b'\n');
    let content_end = if has_newline {
        line.len().saturating_sub(1)
    } else {
        line.len()
    };

    let summary = format!(" [suppressed {suppressed} similar events in 60s]");
    let mut result = Vec::with_capacity(line.len() + summary.len());
    result.extend_from_slice(&line[..content_end]);
    result.extend_from_slice(summary.as_bytes());

    if has_newline {
        result.push(b'\n');
    }

    result
}

struct PrivacyFields;

impl<'writer> FormatFields<'writer> for PrivacyFields {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'writer>, fields: R) -> fmt::Result {
        let mut visitor = PrivacyVisitor {
            writer,
            first: true,
            result: Ok(()),
        };
        fields.record(&mut visitor);
        visitor.result
    }
}

struct PrivacyVisitor<'writer> {
    writer: Writer<'writer>,
    first: bool,
    result: fmt::Result,
}

impl PrivacyVisitor<'_> {
    fn record_field(
        &mut self,
        name: &str,
        format_value: impl FnOnce(&mut Writer<'_>) -> fmt::Result,
    ) {
        if self.result.is_err() {
            return;
        }

        if !self.first {
            self.result = self.writer.write_str(" ");
            if self.result.is_err() {
                return;
            }
        }

        self.first = false;
        self.result = self
            .writer
            .write_str(name)
            .and_then(|_| self.writer.write_str("="))
            .and_then(|_| format_value(&mut self.writer));
    }

    fn redact(&mut self, field: &Field) {
        self.record_field(field.name(), |writer| writer.write_str("[redacted]"));
    }
}

impl Visit for PrivacyVisitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let name = field.name();

        if name == "message" || is_safe_text_field(name) {
            self.record_field(name, |writer| write!(writer, "{value:?}"));
        } else if is_safe_numeric_field(name) {
            let rendered = format!("{value:?}");
            if is_scalar_number(&rendered) {
                self.record_field(name, |writer| writer.write_str(&rendered));
            } else {
                self.redact(field);
            }
        } else if name == "error" {
            let rendered = format!("{value:?}");
            if let Some(summary) = safe_error_summary(&rendered) {
                self.record_field(name, |writer| writer.write_str(&summary));
            } else {
                self.redact(field);
            }
        } else {
            self.redact(field);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let name = field.name();

        if name == "message" {
            self.record_field(name, |writer| writer.write_str(value));
        } else if is_safe_text_field(name) {
            self.record_field(name, |writer| write!(writer, "{value:?}"));
        } else if name == "error" {
            if let Some(summary) = safe_error_summary(value) {
                self.record_field(name, |writer| writer.write_str(&summary));
            } else {
                self.redact(field);
            }
        } else {
            self.redact(field);
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if is_safe_numeric_field(field.name()) {
            self.record_field(field.name(), |writer| write!(writer, "{value}"));
        } else {
            self.redact(field);
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if is_safe_numeric_field(field.name()) {
            self.record_field(field.name(), |writer| write!(writer, "{value}"));
        } else {
            self.redact(field);
        }
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        if is_safe_numeric_field(field.name()) && value.is_finite() {
            self.record_field(field.name(), |writer| write!(writer, "{value}"));
        } else {
            self.redact(field);
        }
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        if is_safe_boolean_field(field.name()) {
            self.record_field(field.name(), |writer| write!(writer, "{value}"));
        } else {
            self.redact(field);
        }
    }
}

fn safe_error_summary(value: &str) -> Option<String> {
    if let Some(code) = value
        .rsplit_once("(os error ")
        .and_then(|(_, suffix)| suffix.split(')').next())
        .filter(|code| !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Some(format!("os error {code}"));
    }

    let normalized = value.to_ascii_lowercase();
    [
        ("no such file or directory", "not found"),
        ("permission denied", "permission denied"),
        ("connection refused", "connection refused"),
        ("connection reset", "connection reset"),
        ("connection timed out", "connection timed out"),
        ("timed out", "timed out"),
        ("broken pipe", "broken pipe"),
        ("device or resource busy", "resource busy"),
        ("address already in use", "address in use"),
        ("network is unreachable", "network unreachable"),
        ("host is unreachable", "host unreachable"),
        ("operation not permitted", "operation not permitted"),
        ("invalid argument", "invalid argument"),
        ("input/output error", "input/output error"),
        ("database is locked", "database is locked"),
        ("database disk image is malformed", "database malformed"),
        ("no space left on device", "no space left"),
        ("resource temporarily unavailable", "resource unavailable"),
        ("unexpected end of file", "unexpected end of file"),
        ("not connected", "not connected"),
        ("connection aborted", "connection aborted"),
    ]
    .iter()
    .find(|(needle, _)| normalized.contains(needle))
    .map(|(_, summary)| (*summary).to_owned())
}

fn is_safe_text_field(name: &str) -> bool {
    matches!(
        name,
        "version"
            | "configured_audio_backend"
            | "output_device_mode"
            | "source_sample_format"
            | "sample_format"
            | "state"
            | "previous_state"
            | "namespace"
            | "query_kind"
            | "action"
            | "collection_kind"
            | "backend"
            | "previous_backend"
            | "next_backend"
            | "expected_channel_map"
            | "actual_channel_map"
            | "mode"
            | "operation"
            | "failure_code"
            | "level"
    )
}

fn is_safe_numeric_field(name: &str) -> bool {
    matches!(
        name,
        "schema_version"
            | "status_code"
            | "connection_errors"
            | "worker_count"
            | "queue_capacity"
            | "panic_line"
            | "sample_rate"
            | "channels"
            | "bit_depth"
            | "elapsed_ms"
            | "processing_ms"
            | "queue_wait_ms"
            | "queue_capacity_frames"
            | "queue_capacity_ms"
            | "callback_wait_ms"
            | "control_flush_ms"
            | "analyzed_samples"
            | "submitted_samples"
            | "dropped_samples"
            | "analyzed_samples_per_second"
            | "max_analysis_seconds"
            | "retry_seconds"
            | "retry_after"
            | "timeout_secs"
            | "fft_size"
            | "ticks"
            | "changed_ticks"
            | "max_tick_gap_ms"
            | "discovered"
            | "indexed"
            | "unchanged"
            | "failed"
            | "removed"
            | "added"
            | "not_in_library"
            | "result_count"
            | "engine_count"
            | "accepted_candidates"
            | "rejection_reason_count"
            | "search_result_count"
            | "matching_candidate_count"
            | "music_entity_count"
            | "image_claim_count"
            | "requested_file_count"
            | "returned_page_count"
            | "rejected_candidates"
            | "status"
            | "response"
    )
}

fn is_safe_boolean_field(name: &str) -> bool {
    matches!(
        name,
        "incremental"
            | "filesystem_monitoring"
            | "cache_hit"
            | "budget_exhausted"
            | "source_is_lossless_codec"
            | "synchronized"
            | "changed"
            | "success"
            | "matches_source"
            | "stable"
            | "rootless"
    )
}

fn is_scalar_number(value: &str) -> bool {
    value.parse::<i64>().is_ok()
        || value.parse::<u64>().is_ok()
        || value.parse::<f64>().is_ok_and(f64::is_finite)
}

#[cfg(unix)]
fn secure_log_directory(log_dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(log_dir, std::fs::Permissions::from_mode(0o700))
        .context("Failed to restrict access to the Neyva log directory")
}

#[cfg(not(unix))]
fn secure_log_directory(_log_dir: &Path) -> Result<()> {
    Ok(())
}

pub fn init(log_dir: &Path) -> Result<WorkerGuard> {
    std::fs::create_dir_all(log_dir).context("Failed to create the Neyva log directory")?;
    secure_log_directory(log_dir)?;

    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("neyva.log")
        .max_log_files(2)
        .build(log_dir)
        .context("Failed to initialize the Neyva rolling log files")?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let writer = RateLimitedMakeWriter::new(writer);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let subscriber = tracing_subscriber::fmt()
        .fmt_fields(PrivacyFields)
        .with_env_filter(filter)
        .with_writer(writer)
        .with_ansi(false)
        .with_target(true)
        .with_file(false)
        .with_line_number(true)
        .finish();

    tracing::subscriber::set_global_default(subscriber)
        .context("Failed to initialize the application logger")?;

    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::fmt::writer::MakeWriter;

    #[cfg(unix)]
    #[test]
    fn log_directory_permissions_are_owner_only() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let temporary = tempfile::tempdir()?;
        let log_dir = temporary.path().join("logs");
        std::fs::create_dir_all(&log_dir)?;
        secure_log_directory(&log_dir)?;

        let mode = std::fs::metadata(log_dir)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        Ok(())
    }

    #[derive(Clone)]
    struct SharedBufferWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBufferWriter {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for SharedBufferWriter {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn suppression_summary_is_appended_before_the_line_ending() {
        let line = b"WARN neyva::test: repeated warning\n";
        let result = add_suppression_summary(line, 3);

        assert_eq!(
            result,
            b"WARN neyva::test: repeated warning [suppressed 3 similar events in 60s]\n"
        );
    }

    #[test]
    fn private_fields_are_redacted_and_safe_metrics_remain_visible() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .fmt_fields(PrivacyFields)
            .with_writer(SharedBufferWriter(Arc::clone(&output)))
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .without_time()
            .finish();

        let io_error = std::io::Error::from_raw_os_error(13);
        let permission_error =
            "failed to open /home/private-user/Music/private-track.flac: Permission denied";
        let private_error =
            "failed to open /home/private-user/Music/private-track.flac for Private Artist";

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                worker_count = 2,
                queue_capacity = 128,
                "Database worker pool started"
            );
            tracing::debug!(
                status = 200,
                status_code = 126,
                connection_errors = 3,
                result_count = 8,
                engine_count = 3,
                accepted_candidates = 2,
                rejection_reason_count = 4,
                elapsed_ms = 145,
                operation = "searxng-health-check",
                failure_code = "health-check-timeout",
                rootless = false,
                "Local SearXNG image search completed"
            );
            tracing::warn!(
                path = "/home/private-user/Music/private-track.flac",
                artist = "Private Artist",
                device = "Private audio device",
                query = "Private search terms",
                reason = "Private service response",
                panic_file = "private-source.rs",
                track_id = 42_i64,
                playlist_id = 7_i64,
                duration_ms = 234_000_u64,
                queue_index = 2_usize,
                custom_setting_enabled = true,
                incremental = true,
                synchronized = false,
                success = true,
                sample_format = "F32",
                sample_rate = 48_000,
                callback_wait_ms = 2.5_f64,
                elapsed_ms = 25_u64,
                result_count = 12_usize,
                error = %io_error,
                "Could not read a track"
            );
            tracing::warn!(error = %permission_error, "Could not read a protected track");
            tracing::warn!(error = %private_error, "Could not read a private track");
        });

        let output = String::from_utf8(
            output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
        .expect("test log output should be valid UTF-8");

        assert!(output.contains("path=[redacted]"));
        assert!(output.contains("artist=[redacted]"));
        assert!(output.contains("device=[redacted]"));
        assert!(output.contains("query=[redacted]"));
        assert!(output.contains("reason=[redacted]"));
        assert!(output.contains("panic_file=[redacted]"));
        assert!(output.contains("track_id=[redacted]"));
        assert!(output.contains("playlist_id=[redacted]"));
        assert!(output.contains("duration_ms=[redacted]"));
        assert!(output.contains("queue_index=[redacted]"));
        assert!(output.contains("custom_setting_enabled=[redacted]"));
        assert!(output.contains("incremental=true"));
        assert!(output.contains("synchronized=false"));
        assert!(output.contains("success=true"));
        assert!(output.contains("worker_count=2"));
        assert!(output.contains("queue_capacity=128"));
        assert!(output.contains("status=200"));
        assert!(output.contains("status_code=126"));
        assert!(output.contains("connection_errors=3"));
        assert!(output.contains("operation=\"searxng-health-check\""));
        assert!(output.contains("failure_code=\"health-check-timeout\""));
        assert!(output.contains("rootless=false"));
        assert!(output.contains("engine_count=3"));
        assert!(output.contains("accepted_candidates=2"));
        assert!(output.contains("rejection_reason_count=4"));
        assert!(output.contains("sample_format=\"F32\""));
        assert!(output.contains("sample_rate=48000"));
        assert!(output.contains("callback_wait_ms=2.5"));
        assert!(output.contains("elapsed_ms=25"));
        assert!(output.contains("result_count=12"));
        assert!(output.contains("error=os error 13"));
        assert!(output.contains("error=permission denied"));
        assert!(output.contains("error=[redacted]"));
        assert!(output.contains("Could not read a track"));
        assert!(output.contains("Could not read a protected track"));
        assert!(output.contains("Could not read a private track"));
        assert!(!output.contains("failed to open"));
        assert!(!output.contains("private-track.flac"));
        assert!(!output.contains("private-user"));
        assert!(!output.contains("Private Artist"));
        assert!(!output.contains("Private audio device"));
        assert!(!output.contains("Private search terms"));
        assert!(!output.contains("Private service response"));
        assert!(!output.contains("private-source.rs"));
    }

    #[test]
    fn repeated_warnings_are_suppressed_without_dropping_other_events() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::new(Mutex::new(HashMap::new()));
        let mut writer = RateLimitedWriter {
            inner: SharedBufferWriter(Arc::clone(&output)),
            state,
            buffer: Vec::new(),
        };

        writer
            .write_all(b"2026-11-27T00:00:00Z WARN neyva::test: repeated warning\n")
            .expect("first warning should be written");
        writer
            .write_all(b"2026-11-27T00:00:01Z WARN neyva::test: repeated warning\n")
            .expect("duplicate warning should be suppressed");
        writer
            .write_all(b"2026-11-27T00:00:01Z ERROR neyva::test: distinct failure\n")
            .expect("a distinct error should be written");
        writer.flush().expect("writer should flush");

        let output = String::from_utf8(
            output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
        .expect("test log output should be valid UTF-8");

        assert_eq!(output.matches("repeated warning").count(), 1);
        assert!(output.contains("distinct failure"));
    }
}
