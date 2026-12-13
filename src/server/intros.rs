//! Server-only intro and outro/credits detection HTTP endpoints and background job manager.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, Semaphore};

use crate::error::{NotflixError, Result};
use crate::ffmpeg_bin::{resolve_ffmpeg, FfmpegManager};
use crate::intro_detector::{
    detect_chapters_server, detect_show_server_with_callbacks, ChapterScanResult, IntroSpan,
    ServerEpisodeInput,
};
use crate::linked_list::{EpisodeLinkedList, LinkedListJson};
use crate::storage::{ShowRecord, UserScope};

use super::auth::AuthScope;
use super::{json_no_store, lock_unpoisoned, parse_json, run_blocking, AppState};

const FFMPEG_WAIT_MAX_SECS: u32 = 180;

/// Live progress and outcome snapshot for a show's server-side intro/outro detection job.
#[derive(Debug, Clone, Serialize)]
pub struct IntroJobStatus {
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
    fn queued(show_id: String) -> Self {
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

    fn done(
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

    fn error(show_id: String, total: usize, err: impl Into<String>) -> Self {
        Self::done(show_id, 0, total, 0, 0, String::new(), Some(err.into()))
    }

    fn idle(show_id: String, show: &ShowRecord, ll: &EpisodeLinkedList) -> Self {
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

struct JobEntry {
    gen: u64,
    chapters_checked: bool,
    rescan_pending: bool,
    rescan_force: bool,
    status: IntroJobStatus,
}

/// Coordinates background intro/outro scan jobs (at most one active scan at a time).
pub struct IntroJobManager {
    jobs: StdMutex<HashMap<String, JobEntry>>,
    next_gen: AtomicU64,
    semaphore: Arc<Semaphore>,
    done_notify: Arc<Notify>,
}

impl IntroJobManager {
    pub(super) fn new() -> Self {
        Self {
            jobs: StdMutex::new(HashMap::new()),
            next_gen: AtomicU64::new(1),
            semaphore: Arc::new(Semaphore::new(1)),
            done_notify: Arc::new(Notify::new()),
        }
    }

    pub(super) fn status_for(&self, show_id: &str) -> Option<IntroJobStatus> {
        lock_unpoisoned(&self.jobs)
            .get(show_id)
            .map(|entry| entry.status.clone())
    }

    fn scanning_if_chapters_checked(&self, show_id: &str) -> Option<IntroJobStatus> {
        lock_unpoisoned(&self.jobs)
            .get(show_id)
            .filter(|entry| entry.chapters_checked && entry.status.scanning)
            .map(|entry| entry.status.clone())
    }

    fn is_current_gen(&self, show_id: &str, gen: u64) -> bool {
        lock_unpoisoned(&self.jobs).get(show_id).map(|e| e.gen) == Some(gen)
    }

    fn is_rescan_pending(&self, show_id: &str, gen: u64) -> bool {
        lock_unpoisoned(&self.jobs)
            .get(show_id)
            .is_some_and(|e| e.gen == gen && e.rescan_pending)
    }

    fn mark_chapters_checked(&self, show_id: &str, gen: u64) {
        let mut jobs = lock_unpoisoned(&self.jobs);
        if let Some(entry) = jobs.get_mut(show_id) {
            if entry.gen == gen {
                entry.chapters_checked = true;
            }
        }
    }

    fn update_status_if_gen(&self, show_id: &str, gen: u64, f: impl FnOnce(&mut IntroJobStatus)) {
        let mut jobs = lock_unpoisoned(&self.jobs);
        if let Some(entry) = jobs.get_mut(show_id) {
            if entry.gen == gen {
                f(&mut entry.status);
            }
        }
    }

    fn finish_if_gen(&self, show_id: &str, gen: u64, finished: IntroJobStatus) {
        let mut updated = false;
        {
            let mut jobs = lock_unpoisoned(&self.jobs);
            if let Some(entry) = jobs.get_mut(show_id) {
                if entry.gen == gen {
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
    fn try_finish_or_take_rescan(
        &self,
        show_id: &str,
        gen: u64,
        finished: IntroJobStatus,
    ) -> Option<bool> {
        let mut updated = false;
        let mut next_rescan = None;
        {
            let mut jobs = lock_unpoisoned(&self.jobs);
            if let Some(entry) = jobs.get_mut(show_id) {
                if entry.gen == gen {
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
        let gen = self.next_gen.fetch_add(1, Ordering::Relaxed);
        {
            lock_unpoisoned(&self.jobs).insert(
                status.show_id.clone(),
                JobEntry {
                    gen,
                    chapters_checked: true,
                    rescan_pending: false,
                    rescan_force: false,
                    status,
                },
            );
        }
        self.done_notify.notify_waiters();
    }

    pub(super) fn remove(&self, show_id: &str) {
        {
            lock_unpoisoned(&self.jobs).remove(show_id);
        }
        self.done_notify.notify_waiters();
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DetectIntrosReq {
    force: Option<bool>,
}

#[derive(Serialize)]
struct DetectIntrosResponse {
    show: ShowRecord,
    linked_list: LinkedListJson,
    #[serde(flatten)]
    status: IntroJobStatus,
}

fn build_server_inputs(ll: &EpisodeLinkedList) -> Vec<ServerEpisodeInput> {
    let non_extras: Vec<_> = ll.iter().filter(|n| !n.is_extra).collect();
    let targets = if non_extras.len() >= 2 {
        non_extras
    } else {
        ll.iter().collect()
    };
    targets
        .into_iter()
        .map(|n| ServerEpisodeInput {
            id: n.id.clone(),
            path: PathBuf::from(&n.file_path),
            duration_sec: n.duration_sec,
            season: n.season,
        })
        .collect()
}

fn friendly_phase_label(phase: &str) -> String {
    match phase {
        "chapters" => "Checking chapters…".to_string(),
        "audio_refs" | "audio_match" => "Analyzing episode audio".to_string(),
        "visual_refs" | "visual_match" => "Analyzing episode video".to_string(),
        "outro_audio" | "outro_visual" => "Detecting credits / outro".to_string(),
        _ => "Analyzing episodes".to_string(),
    }
}

fn chapters_sufficient(
    chapters: &ChapterScanResult,
    total: usize,
    ffmpeg_manager: &FfmpegManager,
) -> bool {
    let ffmpeg_unavailable = resolve_ffmpeg().is_none() && !ffmpeg_manager.is_any_downloading();
    total > 0
        && chapters.intros.len() >= total
        && (ffmpeg_unavailable || chapters.outros.len() >= total)
}

async fn persist_show_detection(
    state: &AppState,
    show_id: &str,
    scope: Option<&UserScope>,
    intros_map: HashMap<String, IntroSpan>,
    outros_map: HashMap<String, IntroSpan>,
    force: bool,
    mark_scanned: bool,
) -> Result<Option<(ShowRecord, EpisodeLinkedList)>> {
    let sid = show_id.to_string();
    let scope = scope.cloned();
    state
        .with_store(move |store| {
            let Some((mut updated_show, mut updated_ll)) =
                store.save_show_intros(&sid, &intros_map, !force, mark_scanned)?
            else {
                return Ok(None);
            };

            if !outros_map.is_empty() {
                if let Some((s, l)) = store.save_show_outros(&sid, &outros_map, !force)? {
                    updated_show = s;
                    updated_ll = l;
                }
            }

            if let Some(sc) = scope.as_ref().filter(|s| !s.is_local()) {
                if let Some((s, l)) = store.get_show_for(&sid, sc)? {
                    updated_show = s;
                    updated_ll = l;
                }
            }
            Ok(Some((updated_show, updated_ll)))
        })
        .await
}

fn detect_intros_response(
    show: ShowRecord,
    ll: EpisodeLinkedList,
    status: IntroJobStatus,
) -> Response {
    json_no_store(
        StatusCode::OK,
        DetectIntrosResponse {
            show,
            linked_list: ll.to_json(),
            status,
        },
    )
}

/// Enqueue a server-side background intro/outro scan for `show_id` and await completion.
pub(super) async fn scan_show_and_wait(state: &AppState, show_id: String, force: bool) {
    let initial = enqueue_background_scan(state, show_id.clone(), force);
    if !initial.scanning {
        return;
    }

    loop {
        let notified = state.intro_jobs.done_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let still_scanning = state
            .intro_jobs
            .status_for(&show_id)
            .map(|st| st.scanning)
            .unwrap_or(false);
        if !still_scanning {
            return;
        }
        notified.await;
    }
}

/// Queue a deduplicated server-side background intro/outro scan for `show_id`.
///
/// If a scan is already running for `show_id`, returns its existing [`IntroJobStatus`]
/// without spawning a duplicate task.
pub(super) fn enqueue_background_scan(
    state: &AppState,
    show_id: String,
    force: bool,
) -> IntroJobStatus {
    enqueue_background_scan_with_chapters(state, show_id, None, force)
}

fn enqueue_background_scan_with_chapters(
    state: &AppState,
    show_id: String,
    precomputed_chapters: Option<ChapterScanResult>,
    force: bool,
) -> IntroJobStatus {
    let (gen, initial) = {
        let mut jobs = lock_unpoisoned(&state.intro_jobs.jobs);
        if let Some(existing) = jobs.get_mut(&show_id) {
            if existing.status.scanning {
                if precomputed_chapters.is_some() {
                    existing.chapters_checked = true;
                }
                existing.rescan_pending = true;
                existing.rescan_force |= force;
                return existing.status.clone();
            }
        }
        let gen = state.intro_jobs.next_gen.fetch_add(1, Ordering::Relaxed);
        let initial = IntroJobStatus::queued(show_id.clone());
        jobs.insert(
            show_id.clone(),
            JobEntry {
                gen,
                chapters_checked: precomputed_chapters.is_some(),
                rescan_pending: false,
                rescan_force: false,
                status: initial.clone(),
            },
        );
        (gen, initial)
    };

    let state = state.clone();
    tokio::spawn(async move {
        let _permit = match state.intro_jobs.semaphore.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => {
                state.intro_jobs.finish_if_gen(
                    &show_id,
                    gen,
                    IntroJobStatus::error(show_id.clone(), 0, "Intro scan queue closed"),
                );
                return;
            }
        };

        let mut current_force = force;
        let mut current_precomputed = precomputed_chapters;

        loop {
            if !state.intro_jobs.is_current_gen(&show_id, gen) {
                return;
            }

            let sid = show_id.clone();
            let show_res = state.with_store(move |store| store.get_show(&sid)).await;
            let (show, ll) = match show_res {
                Ok(Some(pair)) => pair,
                Ok(None) => {
                    state.intro_jobs.finish_if_gen(
                        &show_id,
                        gen,
                        IntroJobStatus::done(show_id.clone(), 0, 0, 0, 0, "none", None),
                    );
                    return;
                }
                Err(e) => {
                    state.intro_jobs.finish_if_gen(
                        &show_id,
                        gen,
                        IntroJobStatus::error(show_id.clone(), 0, e.to_string()),
                    );
                    return;
                }
            };

            if show.media_type == "movie" || ll.len() < 2 {
                state.intro_jobs.finish_if_gen(
                    &show_id,
                    gen,
                    IntroJobStatus::done(
                        show_id.clone(),
                        0,
                        0,
                        0,
                        0,
                        "insufficient_episodes",
                        None,
                    ),
                );
                return;
            }

            let inputs = build_server_inputs(&ll);
            let total = inputs.len();
            state.intro_jobs.update_status_if_gen(&show_id, gen, |st| {
                st.total = total;
            });

            // Parse chapters before waiting on an active ffmpeg download when not already scanned.
            if current_precomputed.is_none() && state.ffmpeg_manager.is_any_downloading() {
                let chapter_inputs = inputs.clone();
                if let Ok(chapter_result) =
                    run_blocking(move || detect_chapters_server(&chapter_inputs)).await
                {
                    if chapters_sufficient(&chapter_result, total, &state.ffmpeg_manager) {
                        if !state.intro_jobs.is_current_gen(&show_id, gen) {
                            return;
                        }
                        let detected_count = chapter_result.intros.len();
                        let outro_detected_count = chapter_result.outros.len();
                        let mark_scanned = !state.intro_jobs.is_rescan_pending(&show_id, gen);
                        let err = persist_show_detection(
                            &state,
                            &show_id,
                            None,
                            chapter_result.intros,
                            chapter_result.outros,
                            current_force,
                            mark_scanned,
                        )
                        .await
                        .err()
                        .map(|e| e.to_string());
                        if let Some(next_force) = state.intro_jobs.try_finish_or_take_rescan(
                            &show_id,
                            gen,
                            IntroJobStatus::done(
                                show_id.clone(),
                                total,
                                total,
                                detected_count,
                                outro_detected_count,
                                "chapters",
                                err,
                            ),
                        ) {
                            current_force = next_force;
                            current_precomputed = None;
                            continue;
                        }
                        return;
                    }
                    current_precomputed = Some(chapter_result);
                    state.intro_jobs.mark_chapters_checked(&show_id, gen);
                }
            }

            // Wait cleanly for any active background ffmpeg/ffprobe download if needed.
            let ffmpeg_ready = if state.ffmpeg_manager.is_any_downloading() {
                let pct = state.ffmpeg_manager.snapshot().progress_pct;
                state.intro_jobs.update_status_if_gen(&show_id, gen, |st| {
                    st.phase = "Downloading audio engine…".to_string();
                    st.ffmpeg_downloading = true;
                    st.ffmpeg_progress = pct;
                });
                let mgr = Arc::clone(&state.ffmpeg_manager);
                let ready = run_blocking(move || {
                    mgr.wait_until_ready(Duration::from_secs(FFMPEG_WAIT_MAX_SECS as u64), true)
                })
                .await
                .unwrap_or(false);
                state.intro_jobs.update_status_if_gen(&show_id, gen, |st| {
                    st.ffmpeg_downloading = false;
                    st.ffmpeg_progress = None;
                });
                ready
            } else {
                resolve_ffmpeg().is_some()
            };

            if !state.intro_jobs.is_current_gen(&show_id, gen) {
                return;
            }

            let max_workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .max(1);

            let jobs = Arc::clone(&state.intro_jobs);
            let store = state.store.clone();
            let sid = show_id.clone();
            let precomputed_for_pass = current_precomputed.take();
            let pass_force = current_force;
            let mut persisted_intros: HashSet<String> = HashSet::new();
            let mut persisted_outros: HashSet<String> = HashSet::new();
            let report_res = run_blocking(move || {
                detect_show_server_with_callbacks(
                    &inputs,
                    precomputed_for_pass,
                    true,
                    true,
                    max_workers,
                    |prog| {
                        if prog.phase != "chapters" {
                            jobs.mark_chapters_checked(&sid, gen);
                        }
                        let phase_label = friendly_phase_label(&prog.phase);
                        jobs.update_status_if_gen(&sid, gen, |st| {
                            st.phase = phase_label;
                            st.completed = prog.completed;
                            st.total = prog.total;
                        });
                    },
                    |batch_intros, batch_outros| {
                        if !jobs.is_current_gen(&sid, gen) {
                            return;
                        }
                        if !batch_intros.is_empty()
                            && store
                                .save_show_intros(&sid, batch_intros, !pass_force, false)
                                .is_ok()
                        {
                            persisted_intros.extend(batch_intros.keys().cloned());
                        }
                        if !batch_outros.is_empty()
                            && store
                                .save_show_outros(&sid, batch_outros, !pass_force)
                                .is_ok()
                        {
                            persisted_outros.extend(batch_outros.keys().cloned());
                        }
                        let intro_count = persisted_intros.len();
                        let outro_count = persisted_outros.len();
                        jobs.update_status_if_gen(&sid, gen, |st| {
                            st.detected_count = intro_count;
                            st.outro_detected_count = outro_count;
                        });
                    },
                )
            })
            .await;

            let report = match report_res {
                Ok(r) => r,
                Err(e) => {
                    state.intro_jobs.finish_if_gen(
                        &show_id,
                        gen,
                        IntroJobStatus::error(show_id.clone(), total, e.to_string()),
                    );
                    return;
                }
            };

            if !state.intro_jobs.is_current_gen(&show_id, gen) {
                return;
            }

            let detected_count = report.intros.len();
            let outro_detected_count = report.outros.len();
            let pending_before_persist = state.intro_jobs.is_rescan_pending(&show_id, gen);
            let mark_scanned =
                !pending_before_persist && (ffmpeg_ready || (total > 0 && detected_count >= total));
            let err = persist_show_detection(
                &state,
                &show_id,
                None,
                report.intros,
                report.outros,
                current_force,
                mark_scanned,
            )
            .await
            .err()
            .map(|e| e.to_string());

            if let Some(next_force) = state.intro_jobs.try_finish_or_take_rescan(
                &show_id,
                gen,
                IntroJobStatus::done(
                    show_id.clone(),
                    total,
                    total,
                    detected_count,
                    outro_detected_count,
                    report.method,
                    err,
                ),
            ) {
                current_force = next_force;
                current_precomputed = None;
                continue;
            }
            return;
        }
    });

    initial
}

pub(super) async fn handle_detect_intros(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: DetectIntrosReq = parse_json(&body)?;
    let force = req.force.unwrap_or(false);

    let sid = show_id.clone();
    let sc = scope.clone();
    let (show, ll) = state
        .with_store(move |store| {
            let (show, ll) = store
                .get_show_for(&sid, &sc)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
            if !sc.can_manage_show(&show) {
                return Err(NotflixError::Forbidden(
                    "You do not have permission to detect intros for this show".to_string(),
                ));
            }
            Ok((show, ll))
        })
        .await?;

    if show.media_type == "movie" || ll.len() < 2 {
        let status = IntroJobStatus::done(show_id, 0, 0, 0, 0, "insufficient_episodes", None);
        state.intro_jobs.set_completed_sync(status.clone());
        return Ok(detect_intros_response(show, ll, status));
    }

    if !force {
        if let Some(existing) = state.intro_jobs.scanning_if_chapters_checked(&show_id) {
            return Ok(detect_intros_response(show, ll, existing));
        }
    }

    let inputs = build_server_inputs(&ll);
    let total = inputs.len();
    let chapter_inputs = inputs.clone();
    let chapter_result = run_blocking(move || detect_chapters_server(&chapter_inputs)).await?;

    if chapters_sufficient(&chapter_result, total, &state.ffmpeg_manager) {
        let detected_count = chapter_result.intros.len();
        let outro_detected_count = chapter_result.outros.len();
        let (updated_show, updated_ll) = persist_show_detection(
            &state,
            &show_id,
            Some(&scope),
            chapter_result.intros,
            chapter_result.outros,
            force,
            true,
        )
        .await?
        .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;

        let status = IntroJobStatus::done(
            show_id,
            total,
            total,
            detected_count,
            outro_detected_count,
            "chapters",
            None,
        );
        state.intro_jobs.set_completed_sync(status.clone());
        return Ok(detect_intros_response(updated_show, updated_ll, status));
    }

    let status =
        enqueue_background_scan_with_chapters(&state, show_id, Some(chapter_result), force);
    Ok(detect_intros_response(show, ll, status))
}

pub(super) async fn handle_intro_status(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
) -> Result<Response> {
    let sid = show_id.clone();
    let (show, ll) = state
        .with_store(move |store| {
            store
                .get_show_for(&sid, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))
        })
        .await?;

    let ffmpeg_downloading = state.ffmpeg_manager.is_downloading();
    let ffmpeg_progress = if ffmpeg_downloading {
        state.ffmpeg_manager.snapshot().progress_pct
    } else {
        None
    };

    let mut status = state
        .intro_jobs
        .status_for(&show_id)
        .unwrap_or_else(|| IntroJobStatus::idle(show_id, &show, &ll));

    if ffmpeg_downloading {
        status.ffmpeg_downloading = true;
        status.ffmpeg_progress = ffmpeg_progress;
    }

    Ok(json_no_store(StatusCode::OK, status))
}
