//! In-memory state tracking for deduplicated server-side intro/outro scan jobs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde::Serialize;
use tokio::sync::{Notify, Semaphore};

use crate::linked_list::EpisodeLinkedList;
use crate::server::http::lock_unpoisoned;
use crate::storage::ShowRecord;

/// Live progress and outcome snapshot for a show's server-side intro/outro detection job.
#[derive(Debug, Clone, Serialize)]
pub(in crate::server) struct IntroJobStatus {
    pub show_id: String,
    pub scanning: bool,
    pub phase: String,
    pub completed: usize,
    pub total: usize,
    pub detected_count: usize,
    pub outro_detected_count: usize,
    pub method: String,
    pub error: Option<String>,
    pub ffmpeg_downloading: bool,
    pub ffmpeg_progress: Option<u8>,
}

impl IntroJobStatus {
    pub(super) fn queued(show_id: String) -> Self {
        Self {
            show_id,
            scanning: true,
            phase: "Queued…".to_string(),
            completed: 0,
            total: 0,
            detected_count: 0,
            outro_detected_count: 0,
            method: String::new(),
            error: None,
            ffmpeg_downloading: false,
            ffmpeg_progress: None,
        }
    }

    pub(super) fn done(
        show_id: String,
        completed: usize,
        total: usize,
        detected_count: usize,
        outro_detected_count: usize,
        method: impl Into<String>,
        error: Option<String>,
    ) -> Self {
        Self {
            show_id,
            scanning: false,
            phase: "Done".to_string(),
            completed,
            total,
            detected_count,
            outro_detected_count,
            method: method.into(),
            error,
            ffmpeg_downloading: false,
            ffmpeg_progress: None,
        }
    }

    pub(super) fn error(show_id: String, total: usize, err: impl Into<String>) -> Self {
        Self::done(show_id, 0, total, 0, 0, String::new(), Some(err.into()))
    }

    pub(super) fn idle(show_id: String, show: &ShowRecord, ll: &EpisodeLinkedList) -> Self {
        Self {
            show_id,
            scanning: false,
            phase: if show.intro_scanned_at.is_some() {
                "Done".to_string()
            } else {
                "Idle".to_string()
            },
            completed: 0,
            total: ll.len(),
            detected_count: ll
                .iter()
                .filter(|ep| ep.intro_start_sec.is_some() && ep.intro_end_sec.is_some())
                .count(),
            outro_detected_count: ll.iter().filter(|ep| ep.outro_start_sec.is_some()).count(),
            method: String::new(),
            error: None,
            ffmpeg_downloading: false,
            ffmpeg_progress: None,
        }
    }
}

pub(super) struct JobEntry {
    pub(super) generation: u64,
    pub(super) chapters_checked: bool,
    pub(super) rescan_pending: bool,
    pub(super) rescan_force: bool,
    pub(super) status: IntroJobStatus,
}

/// Coordinates background intro/outro scan jobs (at most one active scan at a time).
pub(in crate::server) struct IntroJobManager {
    jobs: StdMutex<HashMap<String, JobEntry>>,
    next_generation: AtomicU64,
    pub(super) semaphore: Arc<Semaphore>,
    pub(super) done_notify: Arc<Notify>,
}

impl IntroJobManager {
    pub(in crate::server) fn new() -> Self {
        Self {
            jobs: StdMutex::new(HashMap::new()),
            next_generation: AtomicU64::new(1),
            semaphore: Arc::new(Semaphore::new(1)),
            done_notify: Arc::new(Notify::new()),
        }
    }

    /// Register a new job generation, or mark an already-running job as needing a rescan.
    /// Returns `None` if an existing running scan absorbed the request.
    pub(super) fn register_or_mark_pending(
        &self,
        show_id: &str,
        chapters_checked: bool,
        force: bool,
    ) -> Option<(u64, IntroJobStatus)> {
        let mut jobs = lock_unpoisoned(&self.jobs);
        if let Some(existing) = jobs.get_mut(show_id) {
            if existing.status.scanning {
                if chapters_checked {
                    existing.chapters_checked = true;
                }
                existing.rescan_pending = true;
                existing.rescan_force |= force;
                return None;
            }
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let initial = IntroJobStatus::queued(show_id.to_string());
        jobs.insert(
            show_id.to_string(),
            JobEntry {
                generation,
                chapters_checked,
                rescan_pending: false,
                rescan_force: false,
                status: initial.clone(),
            },
        );
        Some((generation, initial))
    }

    pub(super) fn status_for(&self, show_id: &str) -> Option<IntroJobStatus> {
        lock_unpoisoned(&self.jobs)
            .get(show_id)
            .map(|entry| entry.status.clone())
    }

    pub(super) fn scanning_if_chapters_checked(&self, show_id: &str) -> Option<IntroJobStatus> {
        lock_unpoisoned(&self.jobs)
            .get(show_id)
            .filter(|entry| entry.chapters_checked && entry.status.scanning)
            .map(|entry| entry.status.clone())
    }

    pub(super) fn is_current_generation(&self, show_id: &str, generation: u64) -> bool {
        lock_unpoisoned(&self.jobs)
            .get(show_id)
            .map(|e| e.generation)
            == Some(generation)
    }

    pub(super) fn is_rescan_pending(&self, show_id: &str, generation: u64) -> bool {
        lock_unpoisoned(&self.jobs)
            .get(show_id)
            .is_some_and(|e| e.generation == generation && e.rescan_pending)
    }

    pub(super) fn mark_chapters_checked(&self, show_id: &str, generation: u64) {
        let mut jobs = lock_unpoisoned(&self.jobs);
        if let Some(entry) = jobs.get_mut(show_id) {
            if entry.generation == generation {
                entry.chapters_checked = true;
            }
        }
    }

    pub(super) fn update_status_if_generation(
        &self,
        show_id: &str,
        generation: u64,
        f: impl FnOnce(&mut IntroJobStatus),
    ) {
        let mut jobs = lock_unpoisoned(&self.jobs);
        if let Some(entry) = jobs.get_mut(show_id) {
            if entry.generation == generation {
                f(&mut entry.status);
            }
        }
    }

    pub(super) fn finish_if_generation(
        &self,
        show_id: &str,
        generation: u64,
        finished: IntroJobStatus,
    ) {
        let mut updated = false;
        {
            let mut jobs = lock_unpoisoned(&self.jobs);
            if let Some(entry) = jobs.get_mut(show_id) {
                if entry.generation == generation {
                    entry.chapters_checked = true;
                    entry.rescan_pending = false;
                    entry.rescan_force = false;
                    entry.status = finished;
                    updated = true;
                }
            }
        }
        if updated {
            self.done_notify.notify_waiters();
        }
    }

    /// Atomically finish the job if no rescan is queued, or consume the pending rescan flag
    /// and return `Some(next_force)` so the worker loops over freshly loaded episodes.
    pub(super) fn try_finish_or_take_rescan(
        &self,
        show_id: &str,
        generation: u64,
        finished: IntroJobStatus,
    ) -> Option<bool> {
        let mut updated = false;
        let mut next_rescan = None;
        {
            let mut jobs = lock_unpoisoned(&self.jobs);
            if let Some(entry) = jobs.get_mut(show_id) {
                if entry.generation == generation {
                    if entry.rescan_pending {
                        entry.rescan_pending = false;
                        let next_force = entry.rescan_force;
                        entry.rescan_force = false;
                        entry.chapters_checked = false;
                        next_rescan = Some(next_force);
                    } else {
                        entry.chapters_checked = true;
                        entry.status = finished;
                        updated = true;
                    }
                }
            }
        }
        if updated {
            self.done_notify.notify_waiters();
        }
        next_rescan
    }

    pub(super) fn set_completed_sync(&self, status: IntroJobStatus) {
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        {
            lock_unpoisoned(&self.jobs).insert(
                status.show_id.clone(),
                JobEntry {
                    generation,
                    chapters_checked: true,
                    rescan_pending: false,
                    rescan_force: false,
                    status,
                },
            );
        }
        self.done_notify.notify_waiters();
    }

    pub(in crate::server) fn remove(&self, show_id: &str) {
        {
            lock_unpoisoned(&self.jobs).remove(show_id);
        }
        self.done_notify.notify_waiters();
    }
}
