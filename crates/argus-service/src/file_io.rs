//! One leased kernel FileIo ETW reader. Recent changes stay in a bounded log
//! so idle clients let the session close, including after a GUI crash.

use std::time::{Duration, Instant};

use argus_core::file_process::{FileSnapshot, FileStartError, FileTracker};
use serde::{Deserialize, Serialize};

const IDLE: Duration = Duration::from_secs(15);
const POLICY: crate::snapshot::Policy = crate::snapshot::Policy {
    period: Duration::from_millis(250),
    max_age: Duration::from_secs(2),
    idle: IDLE,
};
const RESTART: Duration = Duration::from_secs(30);
/// Upper bound on changes carried by one reply; older entries are still in the
/// service log until the next request.
pub(crate) const MAX_FRAME_EVENTS: usize = 256;
const MAX_PATH_CHARS: usize = 320;
pub(crate) const SESSION: &str = if cfg!(debug_assertions) {
    "Argus Service Files (dev)"
} else {
    "Argus Service Files"
};

/// Tuples keep the reply compact: sequence, process ID, event time (us since
/// the epoch began), change kind code, file path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileFrame {
    pub epoch: String,
    pub elapsed_us: u64,
    pub events: Vec<(u64, u32, u64, u8, String)>,
}

/// One file change delivered to the host, with wall-clock time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStreamEvent {
    pub pid: u32,
    pub at: i64,
    pub kind: argus_core::file_process::FileChangeKind,
    pub path: String,
}

fn frame_from_snapshot(snapshot: FileSnapshot) -> FileFrame {
    let skip = snapshot.events.len().saturating_sub(MAX_FRAME_EVENTS);
    let events = snapshot
        .events
        .into_iter()
        .skip(skip)
        .map(|event| {
            let path: String = event.path.chars().take(MAX_PATH_CHARS).collect();
            (
                event.seq,
                event.pid,
                event.elapsed_us,
                event.kind.code(),
                path,
            )
        })
        .collect();
    FileFrame {
        epoch: snapshot.epoch,
        elapsed_us: snapshot.elapsed_us,
        events,
    }
}

pub(crate) struct FileMonitor {
    reader: crate::snapshot::Reader<Option<FileFrame>>,
}

impl FileMonitor {
    pub fn spawn() -> Self {
        Self {
            reader: crate::snapshot::Reader::spawn("argus-service-files", POLICY, || {
                NativeSource::with_factory(|| FileTracker::try_start(SESSION))
            }),
        }
    }

    pub fn snapshot(&self) -> Option<FileFrame> {
        self.reader.snapshot().and_then(|frame| (*frame).clone())
    }

    pub fn shutdown(&self) {
        self.reader.stop();
    }

    #[cfg(test)]
    pub fn disabled() -> Self {
        Self {
            reader: crate::snapshot::Reader::disabled(POLICY),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_reader(read: impl FnMut() -> Option<FileFrame> + Send + 'static) -> Self {
        Self {
            reader: crate::snapshot::Reader::spawn(
                "files-test",
                crate::snapshot::Policy {
                    period: Duration::from_millis(10),
                    ..POLICY
                },
                move || crate::snapshot::tests::Callback(read),
            ),
        }
    }
}

impl Drop for FileMonitor {
    fn drop(&mut self) {
        self.reader.stop_and_join();
    }
}

trait Changes {
    fn changes(&mut self) -> Option<FileSnapshot>;
}

impl Changes for FileTracker {
    fn changes(&mut self) -> Option<FileSnapshot> {
        self.snapshot()
    }
}

fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs(match failures {
        0 | 1 => 30,
        2 => 60,
        3 => 120,
        4 => 300,
        _ => 600,
    })
}

#[derive(Default)]
struct Retry {
    next: Option<Instant>,
    attempts: u32,
    started: Option<Instant>,
    reported: Option<Instant>,
}

impl Retry {
    fn due(&self, now: Instant) -> bool {
        self.next.is_none_or(|at| now >= at)
    }

    fn retry_on_next_request(&mut self) {
        self.next = None;
    }

    fn failed(&mut self, name: &str, error: FileStartError, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        self.started.get_or_insert(now);
        self.next = Some(now + retry_delay(self.attempts));
        if self.attempts == 1
            || self
                .reported
                .is_none_or(|reported| now.duration_since(reported) >= Duration::from_secs(3600))
        {
            self.reported = Some(now);
            argus_core::diagnostics::warn(
                "file I/O ETW unavailable",
                format!(
                    "session={name}; stage={}; code={}; attempts={}; elevated={}",
                    error.stage,
                    error.code,
                    self.attempts,
                    argus_core::privilege::is_elevated()
                ),
            );
        }
    }

    fn recovered(&mut self, now: Instant) -> Option<String> {
        self.next = None;
        let attempts = std::mem::take(&mut self.attempts);
        let started = self.started.take()?;
        Some(format!(
            "attempts={attempts}; duration_s={}",
            now.duration_since(started).as_secs()
        ))
    }
}

struct NativeSource<F, T> {
    factory: F,
    tracker: Option<T>,
    retry: Retry,
    restart_at: Option<Instant>,
}

impl<F: FnMut() -> Result<T, FileStartError>, T: Changes> NativeSource<F, T> {
    fn with_factory(factory: F) -> Self {
        Self {
            factory,
            tracker: None,
            retry: Retry::default(),
            restart_at: None,
        }
    }

    fn read_at(&mut self, now: Instant) -> Option<FileFrame> {
        if self.tracker.is_none() {
            if !self.retry.due(now) || self.restart_at.is_some_and(|at| now < at) {
                return None;
            }
            self.restart_at = Some(now + RESTART);
            match (self.factory)() {
                Ok(tracker) => {
                    if let Some(summary) = self.retry.recovered(now) {
                        argus_core::diagnostics::warn("file I/O ETW recovered", summary);
                    }
                    self.tracker = Some(tracker);
                }
                Err(error) => {
                    self.retry.failed(SESSION, error, now);
                    return None;
                }
            }
        }
        let Some(snapshot) = self.tracker.as_mut().and_then(|tracker| tracker.changes()) else {
            self.tracker = None;
            self.retry.failed(
                SESSION,
                FileStartError {
                    stage: "consumer",
                    code: 0,
                },
                now,
            );
            return None;
        };
        Some(frame_from_snapshot(snapshot))
    }
}

impl<F: FnMut() -> Result<T, FileStartError> + 'static, T: Changes + 'static>
    crate::snapshot::Source for NativeSource<F, T>
{
    type Value = Option<FileFrame>;
    fn read(&mut self) -> Self::Value {
        self.read_at(Instant::now())
    }

    fn idle(&mut self) {
        self.tracker = None;
        self.retry.retry_on_next_request();
        self.restart_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use argus_core::file_process::{FileChangeKind, FileEvent};

    #[test]
    fn frames_keep_the_newest_changes_and_bound_long_paths() {
        let mut events: Vec<FileEvent> = (0..MAX_FRAME_EVENTS + 10)
            .map(|index| FileEvent {
                seq: index as u64 + 1,
                pid: 42,
                elapsed_us: index as u64,
                kind: FileChangeKind::Edit,
                path: format!(r"C:\Work\{}", "x".repeat(MAX_PATH_CHARS + 50)),
            })
            .collect();
        events[0].kind = FileChangeKind::Add;
        let frame = frame_from_snapshot(FileSnapshot {
            epoch: "epoch".into(),
            elapsed_us: 100,
            events,
        });
        assert_eq!(frame.events.len(), MAX_FRAME_EVENTS);
        assert_eq!(frame.events[0].0, 11);
        assert!(
            frame
                .events
                .iter()
                .all(|event| event.4.chars().count() <= MAX_PATH_CHARS)
        );
        let reply = crate::Reply::Files(Some(frame));
        assert!(serde_json::to_vec(&reply).unwrap().len() < crate::protocol::MAX_REPLY);
    }

    #[test]
    fn denied_trace_returns_unavailable_without_elevation() {
        assert!(FileMonitor::disabled().snapshot().is_none());
    }

    #[test]
    fn monitor_serves_a_frame_from_its_reader() {
        let monitor = FileMonitor::with_reader(|| {
            Some(FileFrame {
                epoch: "epoch".into(),
                elapsed_us: 5,
                events: vec![(1, 42, 4, 0, r"C:\Work\main.rs".into())],
            })
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut frame = monitor.snapshot();
        while frame.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            frame = monitor.snapshot();
        }
        let frame = frame.expect("frame");
        assert_eq!(frame.epoch, "epoch");
        assert_eq!(frame.events.len(), 1);
        assert_eq!(frame.events[0].1, 42);
    }

    #[test]
    fn new_lease_retries_and_keeps_backoff_until_recovery() {
        use crate::snapshot::Source;
        struct Fake;
        impl Changes for Fake {
            fn changes(&mut self) -> Option<FileSnapshot> {
                Some(FileSnapshot {
                    epoch: "e".into(),
                    elapsed_us: 1,
                    events: Vec::new(),
                })
            }
        }
        let fail = FileStartError {
            stage: "start",
            code: 5,
        };
        let mut attempts = [Err(fail), Err(fail), Ok(Fake), Ok(Fake)].into_iter();
        let mut source =
            NativeSource::with_factory(move || attempts.next().expect("unexpected attempt"));
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert!(source.read_at(start).is_none());
        source.idle();
        assert!(source.read_at(at(16)).is_none());
        assert!(source.read_at(at(75)).is_none());
        assert!(source.read_at(at(76)).is_some());
        source.idle();
        assert!(source.read_at(at(110)).is_some());
    }
}
