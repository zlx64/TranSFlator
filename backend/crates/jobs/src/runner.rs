//! Job execution: the `JobRunner` abstraction and the real pipeline
//! (probe → extract → normalize → llm-subtrans → output).

use crate::events::{EventSink, JobEvent, JobEventEnvelope};
use crate::model::Job;
use crate::store::JobStore;
use futures_util::future::BoxFuture;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;
use transflator_config::app_config::OverwriteBehavior;
use transflator_config::settings::{keys, validate_language, validate_output_pattern};
use transflator_config::{AppConfig, Secrets, SettingsStore};
use transflator_media::classify;
use transflator_media::disk::ensure_space;
use transflator_media::encoding::normalize_file_in_place;
use transflator_media::ffmpeg::Ffmpeg;
use transflator_media::ffprobe::Ffprobe;
use transflator_media::model::{Selection, StreamKind, SubtitleKind};
use transflator_media::PathGuard;
use transflator_translate::{
    build_command, classify_failure, kill_tree, parse_progress_line, spawn_translation, validate,
    FailureClass, Provider, TranslateOptions,
};

/// Minimum free space required before extraction (subtitles are small; this
/// catches a full disk early, §6.5).
const MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;

/// Bounded auto-retry for transient translation failures (§6.6). The
/// llm-subtrans project file resumes in place, so a retry continues progress.
const MAX_ATTEMPTS: u32 = 3;

/// Outcome of a job run. `Ok(output_path)` on success.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The job was canceled (FR-17); not an error state.
    #[error("job canceled")]
    Canceled,
    /// The job failed with a user-presentable message.
    #[error("{0}")]
    Failed(String),
}

/// Executes a single job. Abstracted so the queue can be tested with a fake
/// runner (no ffmpeg/python needed).
pub trait JobRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        job: &'a Job,
        cancel: &'a CancellationToken,
        events: &'a EventSink,
    ) -> BoxFuture<'a, Result<String, RunError>>;
}

/// The real pipeline: ffprobe → ffmpeg extraction → UTF-8 normalization →
/// llm-subtrans subprocess.
pub struct PipelineRunner {
    pub config: AppConfig,
    pub secrets: Secrets,
    pub pool: sqlx::sqlite::SqlitePool,
    pub guard: PathGuard,
}

impl PipelineRunner {
    /// The directory where extracted subtitle files live (data dir is RW even
    /// when media roots are read-only).
    pub fn extracted_dir(&self) -> PathBuf {
        self.config.data_dir.join("extracted")
    }

    fn extracted_path(&self, job_id: &str) -> PathBuf {
        self.extracted_dir().join(format!("{job_id}.srt"))
    }

    /// Resolve the output path per the effective `output_pattern` + overwrite
    /// behavior (§6.8). Reads the stored settings (UI values override env).
    async fn resolve_output(
        &self,
        source: &Path,
        target_language: &str,
    ) -> Result<PathBuf, RunError> {
        let settings = SettingsStore::new(&self.pool, &self.secrets);
        let eff = settings
            .effective(&self.config)
            .await
            .map_err(|e| RunError::Failed(format!("settings read failed: {e}")))?;
        resolve_output_path(
            &eff.output_pattern,
            eff.overwrite_behavior,
            source,
            target_language,
        )
        .map_err(RunError::Failed)
    }

    /// Resolve the API key: encrypted settings first, then the process env.
    async fn resolve_api_key(&self, provider: Provider) -> Result<Option<String>, RunError> {
        let settings = SettingsStore::new(&self.pool, &self.secrets);
        if let Some(key) = settings
            .get_secret(&format!("api_key.{}", provider.as_str()))
            .await
            .map_err(|e| RunError::Failed(format!("settings read failed: {e}")))?
        {
            if !key.trim().is_empty() {
                return Ok(Some(key));
            }
        }
        if let Some(env_key) = provider.env_key() {
            if let Ok(v) = std::env::var(env_key) {
                if !v.trim().is_empty() {
                    return Ok(Some(v));
                }
            }
        }
        Ok(None)
    }

    /// Best-effort discovery of the llm-subtrans project file written next to
    /// the input file (FR-18). Works for both extracted (`{job_id}.srt`) and
    /// uploaded external subtitles.
    fn find_project_file(&self, input: &Path) -> Option<PathBuf> {
        let dir = input.parent()?;
        let stem = input.file_stem()?.to_string_lossy().to_string();
        let entries = std::fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(&stem) && !name.ends_with(".srt") {
                return Some(entry.path());
            }
        }
        None
    }
}

/// Resolve the output path from the naming pattern + overwrite behavior (§6.8).
///
/// Placeholders: `{name}` (source file stem), `{lang}` (target language),
/// `{ext}` (`srt`). The output lives next to the source file.
pub fn resolve_output_path(
    pattern: &str,
    overwrite: OverwriteBehavior,
    source: &Path,
    target_language: &str,
) -> Result<PathBuf, String> {
    // Both values end up in a file name; re-check them here so an output can
    // never leave the source video's folder, whatever was stored earlier.
    validate_output_pattern(pattern).map_err(|e| format!("invalid output pattern: {e}"))?;
    validate_language(target_language).map_err(|e| format!("invalid target language: {e}"))?;

    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "subtitle".into());
    let dir = source.parent().unwrap_or(Path::new("."));
    let name = pattern
        .trim()
        .replace("{name}", &stem)
        .replace("{lang}", target_language.trim())
        .replace("{ext}", "srt");
    let mut components = Path::new(&name).components();
    if !matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    ) {
        return Err(format!("output name is not a plain file name: {name}"));
    }
    let mut candidate = dir.join(&name);

    match overwrite {
        OverwriteBehavior::Overwrite => {}
        OverwriteBehavior::Skip => {
            if candidate.exists() {
                return Err(format!(
                    "output already exists (skip): {}",
                    candidate.display()
                ));
            }
        }
        OverwriteBehavior::Suffix => {
            let ext = candidate
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("srt")
                .to_string();
            let base = candidate.with_extension("").to_string_lossy().to_string();
            for i in 2..=1000 {
                if !candidate.exists() {
                    break;
                }
                candidate = dir.join(format!("{base}-{i}.{ext}"));
            }
            if candidate.exists() {
                return Err(format!(
                    "no free output name (tried 1000 suffixes): {}",
                    candidate.display()
                ));
            }
        }
    }
    Ok(candidate)
}

/// Run `fut` unless the job is canceled first. Dropping the future kills its
/// subprocess (`kill_on_drop`), so cancel takes effect during probe/extract too.
async fn or_cancel<T>(
    cancel: &CancellationToken,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, RunError> {
    tokio::select! {
        _ = cancel.cancelled() => Err(RunError::Canceled),
        v = fut => Ok(v),
    }
}

/// Forward each line of a child pipe into `tx` until EOF. Never stops early
/// (see [`crate::output::LineSplitter`]), so the pipe is always drained.
fn spawn_line_reader<R>(
    pipe: Option<R>,
    is_stderr: bool,
    tx: tokio::sync::mpsc::Sender<(bool, String)>,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    use tokio::io::AsyncReadExt;
    let Some(mut pipe) = pipe else { return };
    tokio::spawn(async move {
        let mut splitter = crate::output::LineSplitter::new();
        let mut chunk = vec![0u8; 8192];
        let mut receiver_gone = false;
        loop {
            let n = match pipe.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            if receiver_gone {
                continue; // keep draining so the child never blocks on a full pipe
            }
            for line in splitter.push(&chunk[..n]) {
                if tx.send((is_stderr, line)).await.is_err() {
                    receiver_gone = true;
                    break;
                }
            }
        }
        if let Some(line) = splitter.finish_stream() {
            let _ = tx.send((is_stderr, line)).await;
        }
    });
}

/// True for a line worth showing as the reason a run failed: warnings,
/// errors and tracebacks, not llm-subtrans's routine `INFO:` progress.
fn is_error_line(line: &str) -> bool {
    !(line.starts_with("INFO:") || line.starts_with("DEBUG:"))
}

/// How often buffered log lines are written to the job row.
const LOG_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(750);
/// Flush early once this many lines are buffered.
const LOG_FLUSH_LINES: usize = 50;

/// Batches log lines so the job's `log_tail` is rewritten a few times a second
/// rather than once per output line.
struct LogBuffer {
    lines: Vec<String>,
    last_flush: std::time::Instant,
}

impl LogBuffer {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            last_flush: std::time::Instant::now(),
        }
    }
    fn push(&mut self, line: String) {
        self.lines.push(line);
    }
    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
    fn should_flush(&self) -> bool {
        self.lines.len() >= LOG_FLUSH_LINES || self.last_flush.elapsed() >= LOG_FLUSH_INTERVAL
    }
    async fn flush(&mut self, store: &JobStore, job_id: &str) {
        self.last_flush = std::time::Instant::now();
        if self.lines.is_empty() {
            return;
        }
        let lines = std::mem::take(&mut self.lines);
        store.append_logs(job_id, &lines).await.ok();
    }
}

impl JobRunner for PipelineRunner {
    fn run<'a>(
        &'a self,
        job: &'a Job,
        cancel: &'a CancellationToken,
        events: &'a EventSink,
    ) -> BoxFuture<'a, Result<String, RunError>> {
        Box::pin(async move {
            let store = JobStore::new(self.pool.clone());
            let emit = |event: JobEvent| {
                let _ = events.send(JobEventEnvelope::new(job.id.clone(), event));
            };
            tracing::info!(
                job = %job.id,
                source = %job.source_path.display(),
                "pipeline started"
            );

            // 1. Source must still be inside a media root.
            let within_root = self
                .guard
                .roots()
                .iter()
                .any(|root| job.source_path.starts_with(root));
            if !within_root {
                return Err(RunError::Failed(format!(
                    "source is not inside a media root: {}",
                    job.source_path.display()
                )));
            }

            // 2–4. Determine the input. An uploaded external subtitle (§6.1)
            // skips probe/extraction entirely; otherwise probe + extract.
            let input: PathBuf = if let Some(ext) = &job.external_subtitle_path {
                if !ext.exists() {
                    return Err(RunError::Failed(format!(
                        "uploaded subtitle file is missing: {}",
                        ext.display()
                    )));
                }
                let name = ext
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_default();
                let msg = format!("using uploaded subtitle: {name}");
                emit(JobEvent::Log {
                    seq: 0,
                    line: msg.clone(),
                });
                store.append_log(&job.id, &msg).await.ok();
                ext.clone()
            } else {
                // 2. Probe the file.
                let probe =
                    Ffprobe::new(&self.config.ffprobe_bin, self.config.ffprobe_timeout_secs);
                let info = or_cancel(cancel, probe.probe(&job.source_path))
                    .await?
                    .map_err(|e| RunError::Failed(format!("probe failed: {e}")))?;
                tracing::info!(
                    job = %job.id,
                    subtitles = info.subtitle_count,
                    audio = info.audio_count,
                    "probe completed"
                );

                // 3. Pick the subtitle stream.
                let stream_index = match job.subtitle_stream_index {
                    Some(idx) => {
                        let stream =
                            info.streams
                                .iter()
                                .find(|s| s.index == idx)
                                .ok_or_else(|| {
                                    RunError::Failed(format!(
                                        "subtitle stream #{idx} not found in file"
                                    ))
                                })?;
                        if stream.kind != StreamKind::Subtitle {
                            return Err(RunError::Failed(format!(
                                "stream #{idx} is not a subtitle stream"
                            )));
                        }
                        if stream.subtitle_kind == Some(SubtitleKind::Image) {
                            return Err(RunError::Failed(format!(
                                "stream #{idx} is image-based (OCR required) — pick a text track"
                            )));
                        }
                        idx
                    }
                    None => match classify::select_subtitle(&info.streams) {
                        Selection::Auto { stream_index } => stream_index,
                        Selection::Picker => {
                            return Err(RunError::Failed(
                                "file has multiple subtitle tracks — select one".into(),
                            ))
                        }
                        Selection::ImageOnly => {
                            return Err(RunError::Failed(
                                "only image-based subtitle tracks (OCR required)".into(),
                            ))
                        }
                        Selection::None => {
                            return Err(RunError::Failed("no subtitle tracks in file".into()))
                        }
                    },
                };
                emit(JobEvent::Log {
                    seq: 0,
                    line: format!("extracting subtitle stream #{stream_index}"),
                });
                store
                    .append_log(
                        &job.id,
                        &format!("extracting subtitle stream #{stream_index}"),
                    )
                    .await
                    .ok();
                tracing::info!(job = %job.id, stream = stream_index, "extracting subtitle stream");

                // 4. Extract to the data dir (media roots may be read-only).
                let extracted = self.extracted_path(&job.id);
                tokio::fs::create_dir_all(&self.extracted_dir())
                    .await
                    .map_err(|e| RunError::Failed(format!("cannot create extracted dir: {e}")))?;
                ensure_space(&self.extracted_dir(), MIN_FREE_BYTES)
                    .map_err(|e| RunError::Failed(format!("disk space check failed: {e}")))?;
                let ffmpeg = Ffmpeg::new(&self.config.ffmpeg_bin, self.config.ffmpeg_timeout_secs);
                let streams: Vec<transflator_media::model::Stream> = info.streams;
                let stream = streams
                    .iter()
                    .find(|s| s.index == stream_index)
                    .expect("stream index verified above");
                or_cancel(
                    cancel,
                    ffmpeg.extract_subtitle(&job.source_path, &streams, stream.index, &extracted),
                )
                .await?
                .map_err(|e| RunError::Failed(format!("extraction failed: {e}")))?
            };

            // 5. Normalize to UTF-8 in place.
            match normalize_file_in_place(&input) {
                Ok(n) if !n.was_utf8 => {
                    let msg = "normalized encoding to UTF-8".to_string();
                    emit(JobEvent::Log {
                        seq: 0,
                        line: msg.clone(),
                    });
                    store.append_log(&job.id, &msg).await.ok();
                }
                Ok(_) => {}
                Err(e) => {
                    return Err(RunError::Failed(format!(
                        "encoding normalization failed: {e}"
                    )))
                }
            }

            // 6. Resolve output path next to the source file.
            let output = self
                .resolve_output(&job.source_path, &job.target_language)
                .await?;
            // Defense in depth: the output must stay inside a media root.
            if !self
                .guard
                .roots()
                .iter()
                .any(|root| output.starts_with(root))
            {
                return Err(RunError::Failed(format!(
                    "output path is outside the media roots: {}",
                    output.display()
                )));
            }
            // Remember any existing file so a run that exits 0 without writing
            // is not mistaken for success (overwrite mode).
            let previous_mtime = std::fs::metadata(&output).and_then(|m| m.modified()).ok();

            // 7. Build the llm-subtrans command (fail fast on missing key).
            let provider = Provider::parse(&job.provider)
                .ok_or_else(|| RunError::Failed(format!("unknown provider: {}", job.provider)))?;
            let api_key = self.resolve_api_key(provider).await?;
            let mut opts = TranslateOptions {
                target_language: job.target_language.clone(),
                model: job.model.clone(),
                api_key,
                output: Some(output.clone()),
                movie_name: job.movie_name.clone(),
                description: job.description.clone(),
                ..TranslateOptions::default()
            };
            // Custom OpenAI-compatible endpoint settings (§11).
            if provider == Provider::Custom {
                let settings = SettingsStore::new(&self.pool, &self.secrets);
                opts.custom_server = settings
                    .get(keys::CUSTOM_SERVER_URL)
                    .await
                    .map_err(|e| RunError::Failed(format!("settings read failed: {e}")))?
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim().to_string());
                opts.custom_endpoint = settings
                    .get(keys::CUSTOM_ENDPOINT)
                    .await
                    .map_err(|e| RunError::Failed(format!("settings read failed: {e}")))?
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| {
                        let s = s.trim();
                        if s.starts_with('/') {
                            s.to_string()
                        } else {
                            format!("/{s}")
                        }
                    });
                opts.custom_chat = settings
                    .get(keys::CUSTOM_CHAT)
                    .await
                    .map_err(|e| RunError::Failed(format!("settings read failed: {e}")))?
                    .map(|s| s.trim() != "false")
                    .unwrap_or(true);
                if opts
                    .model
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    opts.model = settings
                        .get(keys::CUSTOM_MODEL)
                        .await
                        .map_err(|e| RunError::Failed(format!("settings read failed: {e}")))?
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| s.trim().to_string());
                }
            }
            // Retry mode mapping (FR-18).
            match job.retry_mode.as_str() {
                "retranslate" => opts.retranslate = true,
                "reparse" => opts.reparse = true,
                _ => {}
            }
            validate(provider, &opts).map_err(|e| RunError::Failed(e.to_string()))?;
            let spec = build_command(provider, &opts, &input);

            // 8. Spawn and stream output, retrying transient failures (§6.6).
            'attempt: for attempt in 1..=MAX_ATTEMPTS {
                let start_msg = if attempt == 1 {
                    format!(
                        "starting {} (target: {})",
                        provider.as_str(),
                        job.target_language
                    )
                } else {
                    format!(
                        "retrying {} (attempt {attempt}/{MAX_ATTEMPTS})",
                        provider.as_str()
                    )
                };
                emit(JobEvent::Log {
                    seq: 0,
                    line: start_msg.clone(),
                });
                store.append_log(&job.id, &start_msg).await.ok();
                tracing::info!(
                    job = %job.id,
                    provider = provider.as_str(),
                    attempt,
                    "starting translation subprocess"
                );

                if cancel.is_cancelled() {
                    return Err(RunError::Canceled);
                }
                let mut child = spawn_translation(
                    &self.config.llm_subtrans_home,
                    &self.config.python_bin,
                    &spec,
                )
                .await
                .map_err(|e| RunError::Failed(format!("failed to start llm-subtrans: {e}")))?;

                // Read stdout and stderr on their own tasks into one channel.
                // The channel closes only when BOTH pipes hit EOF, so every
                // line (including the final error lines) is processed before
                // the exit status is examined.
                let (line_tx, mut line_rx) = tokio::sync::mpsc::channel::<(bool, String)>(256);
                spawn_line_reader(child.stdout.take(), false, line_tx.clone());
                spawn_line_reader(child.stderr.take(), true, line_tx);

                let mut last_pct: i32 = -1;
                // Last stderr lines (all of them) and the last ones that look
                // like errors; the failure message prefers the latter.
                let mut stderr_all: Vec<String> = Vec::new();
                let mut stderr_tail: Vec<String> = Vec::new();
                let mut log_buf = LogBuffer::new();

                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            kill_tree(&mut child);
                            let _ = child.wait().await;
                            log_buf.flush(&store, &job.id).await;
                            return Err(RunError::Canceled);
                        }
                        _ = tokio::time::sleep(LOG_FLUSH_INTERVAL), if !log_buf.is_empty() => {
                            log_buf.flush(&store, &job.id).await;
                        }
                        msg = line_rx.recv() => {
                            let Some((is_stderr, l)) = msg else { break };
                            emit(JobEvent::Log { seq: 0, line: l.clone() });
                            if is_stderr {
                                stderr_all.push(l.clone());
                                if stderr_all.len() > 20 {
                                    stderr_all.remove(0);
                                }
                                if is_error_line(&l) {
                                    stderr_tail.push(l.clone());
                                    if stderr_tail.len() > 20 {
                                        stderr_tail.remove(0);
                                    }
                                }
                            }
                            // llm-subtrans logs progress to stderr ("INFO:
                            // Translated batch …"); accept it from either pipe.
                            if let Some(p) = parse_progress_line(&l) {
                                let pct = p.pct as i32;
                                if pct != last_pct {
                                    last_pct = pct;
                                    emit(JobEvent::Progress { pct });
                                    store.set_progress(&job.id, pct, None).await.ok();
                                }
                            }
                            log_buf.push(l);
                            if log_buf.should_flush() {
                                log_buf.flush(&store, &job.id).await;
                            }
                        }
                    }
                }
                log_buf.flush(&store, &job.id).await;

                let status = tokio::select! {
                    _ = cancel.cancelled() => {
                        kill_tree(&mut child);
                        let _ = child.wait().await;
                        return Err(RunError::Canceled);
                    }
                    res = child.wait() => {
                        res.map_err(|e| RunError::Failed(format!("process error: {e}")))?
                    }
                };

                if status.success() {
                    break 'attempt;
                }

                let code = status.code().unwrap_or(-1);
                let tail = if stderr_tail.is_empty() {
                    stderr_all.join("\n")
                } else {
                    stderr_tail.join("\n")
                };
                let class = classify_failure(code, &tail);
                if class == FailureClass::Transient && attempt < MAX_ATTEMPTS {
                    let backoff = std::time::Duration::from_secs(2u64.pow(attempt));
                    let wait_msg = format!("transient error — retrying in {}s", backoff.as_secs());
                    emit(JobEvent::Log {
                        seq: 0,
                        line: wait_msg.clone(),
                    });
                    store.append_log(&job.id, &wait_msg).await.ok();
                    tracing::warn!(
                        job = %job.id,
                        attempt,
                        backoff_secs = backoff.as_secs(),
                        "transient translation failure"
                    );
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            return Err(RunError::Canceled);
                        }
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    continue 'attempt;
                }

                let msg = if tail.is_empty() {
                    format!("{}: llm-subtrans exited with code {code}", class.label())
                } else {
                    format!(
                        "{}: llm-subtrans exited with code {code}: {tail}",
                        class.label()
                    )
                };
                store.set_error(&job.id, &msg).await.ok();
                tracing::error!(job = %job.id, error = %msg, "translation failed");
                return Err(RunError::Failed(msg));
            }

            // 9. Success: verify the output, record the project file.
            let current_mtime = std::fs::metadata(&output).and_then(|m| m.modified()).ok();
            if current_mtime.is_some()
                && previous_mtime.is_some()
                && current_mtime == previous_mtime
            {
                let msg = format!(
                    "llm-subtrans finished but did not rewrite the output: {}",
                    output.display()
                );
                store.set_error(&job.id, &msg).await.ok();
                return Err(RunError::Failed(msg));
            }
            if current_mtime.is_none() {
                let msg = format!(
                    "llm-subtrans finished but output is missing: {}",
                    output.display()
                );
                store.set_error(&job.id, &msg).await.ok();
                return Err(RunError::Failed(msg));
            }
            if let Some(project) = self.find_project_file(&input) {
                store
                    .set_project(&job.id, &project.to_string_lossy())
                    .await
                    .ok();
            }
            tracing::info!(job = %job.id, output = %output.display(), "pipeline completed");
            Ok(output.to_string_lossy().to_string())
        })
    }
}

/// A test double for the queue: configurable success/failure/cancel behavior.
#[derive(Debug, Clone)]
pub struct FakeRunner {
    /// How long each run takes before it finishes.
    pub delay: std::time::Duration,
    /// If set, every run fails (FR-16 failure path).
    pub fail: bool,
    /// If set, runs hang until canceled (cancellation path).
    pub hang: bool,
}

impl FakeRunner {
    pub fn new() -> Self {
        Self {
            delay: std::time::Duration::from_millis(1),
            fail: false,
            hang: false,
        }
    }
}

impl Default for FakeRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl JobRunner for FakeRunner {
    fn run<'a>(
        &'a self,
        job: &'a Job,
        cancel: &'a CancellationToken,
        events: &'a EventSink,
    ) -> BoxFuture<'a, Result<String, RunError>> {
        let fail = self.fail;
        let hang = self.hang;
        let delay = self.delay;
        Box::pin(async move {
            let _ = events.send(JobEventEnvelope::new(
                job.id.clone(),
                JobEvent::Log {
                    seq: 0,
                    line: "fake: started".into(),
                },
            ));
            if hang {
                cancel.cancelled().await;
                return Err(RunError::Canceled);
            }
            tokio::time::sleep(delay).await;
            let _ = events.send(JobEventEnvelope::new(
                job.id.clone(),
                JobEvent::Progress { pct: 100 },
            ));
            if fail {
                return Err(RunError::Failed("fake: forced failure".into()));
            }
            Ok(format!("fake-output-{}.srt", job.id))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_pattern_or_language_never_leaves_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("E01.mkv");
        for (pattern, lang) in [
            ("../{name}.{lang}.srt", "de"),
            ("/tmp/{name}.srt", "de"),
            ("{name}.{lang}.srt", "../../x"),
            ("{name}.{lang}.srt", r"..\..\x"),
            ("{name}.{lang}.srt", "a/b"),
        ] {
            assert!(
                resolve_output_path(pattern, OverwriteBehavior::Overwrite, &source, lang).is_err(),
                "accepted pattern {pattern:?} with language {lang:?}"
            );
        }
    }

    /// The real pipeline against a fake llm-subtrans script (uploaded
    /// subtitle, so no ffmpeg needed). Skips when no python is installed.
    mod pipeline {
        use super::*;
        use transflator_config::db;

        fn python() -> Option<&'static str> {
            ["python3", "python"].into_iter().find(|p| {
                std::process::Command::new(p)
                    .arg("--version")
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
            })
        }

        const FAKE_SCRIPT: &str = r#"
import sys, time
args = sys.argv[1:]
out = args[args.index('-o') + 1]
inp = next(a for a in args if a.endswith('.srt') and a != out)
data = open(inp, encoding='utf-8').read()
if 'SLEEP' in data:
    time.sleep(30)
if 'NOWRITE' in data:
    sys.exit(0)
if 'FAIL' in data:
    for i in range(40):
        print('noise line %d' % i, file=sys.stderr)
    print('FINAL: the real error is here', file=sys.stderr)
    sys.exit(1)
if 'LIVE' in data:
    # Like the real tool: progress is logged to stderr; stdout is plain
    # print() with no flush (needs PYTHONUNBUFFERED to arrive live).
    print('INFO: Translated batch 1.1: 1/4 lines (25%)', file=sys.stderr, flush=True)
    print('stdout line without flush')
    time.sleep(1.5)
    sys.stderr.buffer.write(b'bad bytes \xff\xfe here\n')
    sys.stderr.write('\x1b[33mWARNING\x1b[0m: colored\r 50%\r 75%\n')
    sys.stderr.flush()
    print('INFO: Translated batch 1.2: 4/4 lines (100%)', file=sys.stderr, flush=True)
else:
    print('INFO: Translated batch 1.1: 1/2 lines (50%)', flush=True)
open(out, 'w', encoding='utf-8').write(data.replace('Hello', 'Hallo'))
"#;

        struct Fixture {
            runner: PipelineRunner,
            store: JobStore,
            media: PathBuf,
            _dir: tempfile::TempDir,
        }

        async fn fixture(py: &str) -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("llm");
            std::fs::create_dir_all(home.join("scripts")).unwrap();
            std::fs::write(home.join("scripts/llm-subtrans.py"), FAKE_SCRIPT).unwrap();
            let media = dir.path().join("media");
            std::fs::create_dir_all(&media).unwrap();
            std::fs::write(media.join("E01.mkv"), b"video").unwrap();
            let config = AppConfig {
                media_roots: vec![media.clone()],
                db_path: dir.path().join("t.db"),
                data_dir: dir.path().join("data"),
                app_secret: "s".into(),
                auth_token: String::new(),
                host: "127.0.0.1".into(),
                port: 0,
                llm_subtrans_home: home,
                python_bin: py.into(),
                ffmpeg_bin: "ffmpeg".into(),
                ffprobe_bin: "ffprobe".into(),
                concurrency: 1,
                output_pattern: "{name}.{lang}.srt".into(),
                overwrite_behavior: OverwriteBehavior::Overwrite,
                default_target_language: "German".into(),
                ffprobe_timeout_secs: 10,
                ffmpeg_timeout_secs: 30,
                web_root: dir.path().to_path_buf(),
                log_level: "info".into(),
                auth_enabled: false,
                cookie_secure: false,
                allowed_origins: Vec::new(),
            };
            let pool = db::init_pool(&config.db_path).await.unwrap();
            let secrets = Secrets::from_app_secret("s");
            SettingsStore::new(&pool, &secrets)
                .set(keys::CUSTOM_SERVER_URL, "http://localhost:1")
                .await
                .unwrap();
            let guard = PathGuard::new(&config.media_roots).unwrap();
            let media = guard.roots()[0].clone();
            Fixture {
                runner: PipelineRunner {
                    config,
                    secrets,
                    pool: pool.clone(),
                    guard,
                },
                store: JobStore::new(pool),
                media,
                _dir: dir,
            }
        }

        async fn job_with_subtitle(f: &Fixture, body: &str) -> Job {
            let sub = f
                .media
                .parent()
                .unwrap()
                .join(format!("{}.srt", uuid::Uuid::new_v4()));
            std::fs::write(&sub, body).unwrap();
            f.store
                .create(&crate::model::NewJob {
                    source_path: f.media.join("E01.mkv"),
                    subtitle_stream_index: None,
                    source_language: None,
                    target_language: "German".into(),
                    provider: "custom".into(),
                    model: Some("m".into()),
                    external_subtitle_path: Some(sub),
                    movie_name: None,
                    description: None,
                    start_now: false,
                })
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn success_writes_output_next_to_video() {
            let Some(py) = python() else { return };
            let f = fixture(py).await;
            let job = job_with_subtitle(&f, "1\n00:00:01,000 --> 00:00:02,000\nHello\n").await;
            let tx = EventSink::new(1024);
            let out = f
                .runner
                .run(&job, &CancellationToken::new(), &tx)
                .await
                .unwrap();
            assert!(out.ends_with("E01.German.srt"), "{out}");
            assert!(std::fs::read_to_string(&out).unwrap().contains("Hallo"));
        }

        #[tokio::test]
        async fn output_streams_live_with_progress_from_stderr() {
            let Some(py) = python() else { return };
            let f = fixture(py).await;
            let job = job_with_subtitle(&f, "1\n00:00:01,000 --> 00:00:02,000\nHello LIVE\n").await;
            let tx = EventSink::new(1024);
            let mut rx = tx.subscribe();
            let started = std::time::Instant::now();
            let cancel = CancellationToken::new();
            let run = f.runner.run(&job, &cancel, &tx);
            tokio::pin!(run);
            // Collect events while the job runs, noting when each arrived.
            let mut events: Vec<(std::time::Duration, JobEvent)> = Vec::new();
            let out = loop {
                tokio::select! {
                    r = &mut run => break r.unwrap(),
                    Ok(e) = rx.recv() => events.push((started.elapsed(), e.event)),
                }
            };
            while let Ok(e) = rx.try_recv() {
                events.push((started.elapsed(), e.event));
            }
            assert!(out.ends_with("E01.German.srt"));
            let pcts: Vec<i32> = events
                .iter()
                .filter_map(|(_, e)| match e {
                    JobEvent::Progress { pct } => Some(*pct),
                    _ => None,
                })
                .collect();
            assert_eq!(pcts, vec![25, 100], "progress comes from stderr");
            let logs: Vec<(std::time::Duration, u64, String)> = events
                .iter()
                .filter_map(|(t, e)| match e {
                    JobEvent::Log { seq, line } => Some((*t, *seq, line.clone())),
                    _ => None,
                })
                .collect();
            let find = |needle: &str| {
                logs.iter()
                    .find(|(_, _, l)| l.contains(needle))
                    .unwrap_or_else(|| panic!("missing {needle:?} in {logs:?}"))
            };
            // The unflushed stdout line arrives well before the run ends.
            let (t_stdout, _, _) = find("stdout line without flush");
            let (t_last, _, _) = find("4/4 lines");
            assert!(
                *t_last - *t_stdout >= std::time::Duration::from_millis(1000),
                "stdout was buffered until exit"
            );
            find("bad bytes");
            find("WARNING: colored");
            find(" 75%");
            assert!(logs.iter().all(|(_, _, l)| !l.contains('\u{1b}')));
            let seqs: Vec<u64> = logs.iter().map(|(_, s, _)| *s).collect();
            assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "{seqs:?}");
            let (hist, last) = tx.history(&job.id).unwrap();
            assert_eq!(last, *seqs.last().unwrap());
            assert_eq!(hist.len(), logs.len());
        }

        #[tokio::test]
        async fn failure_reports_the_last_stderr_lines() {
            let Some(py) = python() else { return };
            let f = fixture(py).await;
            let job = job_with_subtitle(&f, "1\n00:00:01,000 --> 00:00:02,000\nFAIL\n").await;
            let tx = EventSink::new(1024);
            let err = f
                .runner
                .run(&job, &CancellationToken::new(), &tx)
                .await
                .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("the real error is here"), "{msg}");
            let log = f.store.get(&job.id).await.unwrap().log_tail;
            assert!(log.contains("noise line 39"), "log tail missing lines");
        }

        #[tokio::test]
        async fn cancel_stops_a_running_translation_quickly() {
            let Some(py) = python() else { return };
            let f = fixture(py).await;
            let job = job_with_subtitle(&f, "1\n00:00:01,000 --> 00:00:02,000\nSLEEP\n").await;
            let tx = EventSink::new(1024);
            let cancel = CancellationToken::new();
            let c2 = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                c2.cancel();
            });
            let start = std::time::Instant::now();
            let res = f.runner.run(&job, &cancel, &tx).await;
            assert!(matches!(res, Err(RunError::Canceled)));
            assert!(start.elapsed() < std::time::Duration::from_secs(10));
        }

        #[tokio::test]
        async fn overwrite_mode_rejects_a_run_that_did_not_rewrite_output() {
            let Some(py) = python() else { return };
            let f = fixture(py).await;
            let existing = f.media.join("E01.German.srt");
            std::fs::write(&existing, "old").unwrap();
            // Make sure the mtime check can tell the files apart.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let job = job_with_subtitle(&f, "1\n00:00:01,000 --> 00:00:02,000\nNOWRITE\n").await;
            let tx = EventSink::new(1024);
            let err = f
                .runner
                .run(&job, &CancellationToken::new(), &tx)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("did not rewrite"), "{err}");
            assert_eq!(std::fs::read_to_string(&existing).unwrap(), "old");
        }

        #[tokio::test]
        async fn overwrite_mode_replaces_existing_output() {
            let Some(py) = python() else { return };
            let f = fixture(py).await;
            let existing = f.media.join("E01.German.srt");
            std::fs::write(&existing, "old").unwrap();
            let job = job_with_subtitle(&f, "1\n00:00:01,000 --> 00:00:02,000\nHello\n").await;
            let tx = EventSink::new(1024);
            f.runner
                .run(&job, &CancellationToken::new(), &tx)
                .await
                .unwrap();
            assert!(std::fs::read_to_string(&existing)
                .unwrap()
                .contains("Hallo"));
        }
    }

    #[test]
    fn pattern_placeholders_substituted() {
        let out = resolve_output_path(
            "{name}.{lang}.srt",
            OverwriteBehavior::Overwrite,
            Path::new("C:\\media\\Show\\E01.mkv"),
            "de",
        )
        .unwrap();
        assert_eq!(out, Path::new("C:\\media\\Show\\E01.de.srt"));
    }

    #[test]
    fn overwrite_returns_existing_path() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("E01.mkv");
        std::fs::write(&source, b"x").unwrap();
        let expected = dir.path().join("E01.de.srt");
        std::fs::write(&expected, b"old").unwrap();
        let out = resolve_output_path(
            "{name}.{lang}.srt",
            OverwriteBehavior::Overwrite,
            &source,
            "de",
        )
        .unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn suffix_finds_free_name() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("E01.mkv");
        std::fs::write(&source, b"x").unwrap();
        std::fs::write(dir.path().join("E01.de.srt"), b"old").unwrap();
        std::fs::write(dir.path().join("E01.de-2.srt"), b"old2").unwrap();
        let out = resolve_output_path(
            "{name}.{lang}.srt",
            OverwriteBehavior::Suffix,
            &source,
            "de",
        )
        .unwrap();
        assert_eq!(out, dir.path().join("E01.de-3.srt"));
    }

    #[test]
    fn skip_errors_on_existing() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("E01.mkv");
        std::fs::write(&source, b"x").unwrap();
        std::fs::write(dir.path().join("E01.de.srt"), b"old").unwrap();
        let err = resolve_output_path("{name}.{lang}.srt", OverwriteBehavior::Skip, &source, "de")
            .unwrap_err();
        assert!(err.contains("skip"), "{err}");
    }

    #[test]
    fn skip_ok_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("E01.mkv");
        std::fs::write(&source, b"x").unwrap();
        let out = resolve_output_path("{name}.{lang}.srt", OverwriteBehavior::Skip, &source, "de")
            .unwrap();
        assert_eq!(out, dir.path().join("E01.de.srt"));
    }
}
