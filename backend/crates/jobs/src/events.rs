//! Job event types, forwarded to the API layer for WebSocket fan-out (§10, FR-17).

use serde::{Deserialize, Serialize};

/// A single job event. Tagged `type` field for the JSON wire format.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JobEvent {
    /// Status changed (mirrors the `jobs.status` column).
    Status { status: String },
    /// Progress updated (0–100).
    Progress { pct: i32 },
    /// A new line of job output (also retained in `log_tail`). `seq` numbers
    /// the job's lines (1, 2, 3, …) so a client can drop duplicates; it is
    /// assigned by [`EventSink`], so senders pass 0.
    Log {
        #[serde(default)]
        seq: u64,
        line: String,
    },
    /// The job's recent log, sent first on every (re)connect and whenever the
    /// log restarts (retry). Replaces whatever the client shows; later `log`
    /// events continue from `last_seq`.
    History { lines: Vec<String>, last_seq: u64 },
    /// Job finished successfully.
    Done { output_path: String },
    /// Job failed (or was canceled).
    Failed { message: String },
}

/// Event envelope carrying the job id (spec §10 `/api/jobs/:id/events`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobEventEnvelope {
    pub job_id: String,
    pub event: JobEvent,
}

impl JobEvent {
    /// True if this event represents a terminal job state (the stream can stop).
    pub fn is_terminal(&self) -> bool {
        match self {
            Self::Done { .. } | Self::Failed { .. } => true,
            Self::Status { status } => {
                crate::model::JobStatus::parse(status).is_some_and(|s| s.is_terminal())
            }
            Self::Progress { .. } | Self::Log { .. } | Self::History { .. } => false,
        }
    }
}

impl JobEventEnvelope {
    pub fn new(job_id: impl Into<String>, event: JobEvent) -> Self {
        Self {
            job_id: job_id.into(),
            event,
        }
    }
}

/// Lines of recent output kept in memory per job (what a reconnecting client
/// gets back).
pub const HISTORY_LINES: usize = 1000;
/// Jobs whose history is kept in memory; older ones fall back to `log_tail`.
const HISTORY_JOBS: usize = 32;

#[derive(Default)]
struct JobLog {
    lines: std::collections::VecDeque<String>,
    last_seq: u64,
    touched: u64,
}

#[derive(Default)]
struct Histories {
    jobs: std::collections::HashMap<String, JobLog>,
    clock: u64,
}

/// The one place job events are sent from. It numbers each job's log lines,
/// keeps the most recent ones in memory, and broadcasts every event, all
/// under one lock so the numbering matches the broadcast order.
///
/// A WebSocket subscribes, then takes [`EventSink::history`]: everything up to
/// `last_seq` is in the snapshot and every later line arrives as an event, so
/// nothing is lost or shown twice.
pub struct EventSink {
    tx: tokio::sync::broadcast::Sender<JobEventEnvelope>,
    histories: std::sync::Mutex<Histories>,
}

impl EventSink {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(capacity);
        Self {
            tx,
            histories: std::sync::Mutex::new(Histories::default()),
        }
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<JobEventEnvelope> {
        self.tx.subscribe()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Histories> {
        self.histories.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Broadcast an event. A `Log` event gets the job's next line number and
    /// is remembered.
    pub fn send(
        &self,
        mut env: JobEventEnvelope,
    ) -> Result<usize, Box<tokio::sync::broadcast::error::SendError<JobEventEnvelope>>> {
        let mut h = self.lock();
        if let JobEvent::Log { seq, line } = &mut env.event {
            h.clock += 1;
            let clock = h.clock;
            let log = Self::entry(&mut h, &env.job_id);
            log.last_seq += 1;
            log.touched = clock;
            *seq = log.last_seq;
            log.lines.push_back(line.clone());
            while log.lines.len() > HISTORY_LINES {
                log.lines.pop_front();
            }
        }
        self.tx.send(env).map_err(Box::new)
    }

    fn entry<'a>(h: &'a mut Histories, job_id: &str) -> &'a mut JobLog {
        if !h.jobs.contains_key(job_id) && h.jobs.len() >= HISTORY_JOBS {
            if let Some(oldest) = h
                .jobs
                .iter()
                .min_by_key(|(_, l)| l.touched)
                .map(|(k, _)| k.clone())
            {
                h.jobs.remove(&oldest);
            }
        }
        h.jobs.entry(job_id.to_string()).or_default()
    }

    /// The job's remembered lines and the number of the last one, or `None`
    /// when this process has no log for the job (e.g. after a restart).
    pub fn history(&self, job_id: &str) -> Option<(Vec<String>, u64)> {
        let h = self.lock();
        h.jobs
            .get(job_id)
            .map(|l| (l.lines.iter().cloned().collect(), l.last_seq))
    }

    /// Start the job's log over (a retry) and tell connected clients to clear
    /// what they show. Line numbers keep counting up.
    pub fn restart_log(&self, job_id: &str) {
        let mut h = self.lock();
        h.clock += 1;
        let clock = h.clock;
        let log = Self::entry(&mut h, job_id);
        log.lines.clear();
        log.touched = clock;
        let last_seq = log.last_seq;
        let _ = self.tx.send(JobEventEnvelope::new(
            job_id,
            JobEvent::History {
                lines: Vec::new(),
                last_seq,
            },
        ));
    }

    /// Forget a deleted job.
    pub fn forget(&self, job_id: &str) {
        self.lock().jobs.remove(job_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(line: &str) -> JobEvent {
        JobEvent::Log {
            seq: 0,
            line: line.into(),
        }
    }

    #[test]
    fn lines_are_numbered_per_job_and_remembered() {
        let sink = EventSink::new(16);
        let mut rx = sink.subscribe();
        sink.send(JobEventEnvelope::new("a", log("a1"))).unwrap();
        sink.send(JobEventEnvelope::new("b", log("b1"))).unwrap();
        sink.send(JobEventEnvelope::new("a", log("a2"))).unwrap();
        let seqs: Vec<(String, u64)> = (0..3)
            .map(|_| {
                let e = rx.try_recv().unwrap();
                match e.event {
                    JobEvent::Log { seq, .. } => (e.job_id, seq),
                    _ => unreachable!(),
                }
            })
            .collect();
        assert_eq!(
            seqs,
            vec![("a".into(), 1), ("b".into(), 1), ("a".into(), 2)]
        );
        assert_eq!(
            sink.history("a"),
            Some((vec!["a1".to_string(), "a2".to_string()], 2))
        );
        assert_eq!(sink.history("nope"), None);
    }

    #[test]
    fn history_is_bounded_and_restart_clears_it() {
        let sink = EventSink::new(16);
        for i in 0..HISTORY_LINES + 5 {
            let _ = sink.send(JobEventEnvelope::new("a", log(&format!("l{i}"))));
        }
        let (lines, last) = sink.history("a").unwrap();
        assert_eq!(lines.len(), HISTORY_LINES);
        assert_eq!(lines[0], "l5");
        assert_eq!(last, (HISTORY_LINES + 5) as u64);

        let mut rx = sink.subscribe();
        sink.restart_log("a");
        assert!(matches!(
            rx.try_recv().unwrap().event,
            JobEvent::History { ref lines, last_seq } if lines.is_empty() && last_seq == last
        ));
        let _ = sink.send(JobEventEnvelope::new("a", log("again")));
        assert_eq!(
            sink.history("a"),
            Some((vec!["again".to_string()], last + 1))
        );
    }

    #[test]
    fn only_recent_jobs_are_kept() {
        let sink = EventSink::new(16);
        for j in 0..HISTORY_JOBS + 3 {
            let _ = sink.send(JobEventEnvelope::new(format!("job{j}"), log("x")));
        }
        assert!(sink.history("job0").is_none());
        assert!(sink.history(&format!("job{}", HISTORY_JOBS + 2)).is_some());
        sink.forget(&format!("job{}", HISTORY_JOBS + 2));
        assert!(sink.history(&format!("job{}", HISTORY_JOBS + 2)).is_none());
    }
}
