//! Background worker phases for server-side intro/outro detection.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::error::Result;
use crate::ffmpeg_bin::resolve_ffmpeg;
use crate::intro_detector::{
    detect_chapters_server, detect_show_server_with_callbacks, ChapterScanResult, IntroSpan,
    ServerDetectionReport, ServerEpisodeInput,
};
use crate::linked_list::EpisodeLinkedList;
use crate::server::http::{available_cores, run_blocking};
use crate::server::AppState;
use crate::storage::{ShowRecord, UserScope};

use super::manager::IntroJobStatus;
use super::{build_server_inputs, chapters_sufficient};

const FFMPEG_WAIT_MAX_SECS: u32 = 180;

fn friendly_phase_label(phase: &str) -> String {
    match phase {
        "chapters" => "Checking chapters…".to_string(),
        "audio_refs" | "audio_match" => "Analyzing episode audio".to_string(),
        "visual_refs" | "visual_match" => "Analyzing episode video".to_string(),
        "outro_audio" | "outro_visual" => "Detecting credits / outro".to_string(),
        _ => "Analyzing episodes".to_string(),
    }
}

pub(super) async fn persist_show_detection(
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

async fn load_show_for_scan(
    state: &AppState,
    show_id: &str,
    generation: u64,
) -> Option<Vec<ServerEpisodeInput>> {
    let sid = show_id.to_string();
    let (show, ll) = match state.with_store(move |store| store.get_show(&sid)).await {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            state.intro_jobs.finish_if_generation(
                show_id,
                generation,
                IntroJobStatus::done(show_id.to_string(), 0, 0, 0, 0, "none", None),
            );
            return None;
        }
        Err(e) => {
            state.intro_jobs.finish_if_generation(
                show_id,
                generation,
                IntroJobStatus::error(show_id.to_string(), 0, e.to_string()),
            );
            return None;
        }
    };

    if show.media_type == "movie" || ll.len() < 2 {
        state.intro_jobs.finish_if_generation(
            show_id,
            generation,
            IntroJobStatus::done(
                show_id.to_string(),
                0,
                0,
                0,
                0,
                "insufficient_episodes",
                None,
            ),
        );
        return None;
    }

    let inputs = build_server_inputs(&ll);
    let total = inputs.len();
    state
        .intro_jobs
        .update_status_if_generation(show_id, generation, |st| {
            st.total = total;
        });
    Some(inputs)
}

enum FastChapterOutcome {
    Continue(Option<ChapterScanResult>),
    Restart(bool),
    Stop,
}

async fn try_fast_chapter_scan(
    state: &AppState,
    show_id: &str,
    generation: u64,
    inputs: &[ServerEpisodeInput],
    current_precomputed: Option<ChapterScanResult>,
    current_force: bool,
) -> FastChapterOutcome {
    if current_precomputed.is_some() || !state.ffmpeg_manager.is_any_downloading() {
        return FastChapterOutcome::Continue(current_precomputed);
    }

    let total = inputs.len();
    let chapter_inputs = inputs.to_vec();
    let Ok(chapter_result) = run_blocking(move || detect_chapters_server(&chapter_inputs)).await
    else {
        return FastChapterOutcome::Continue(None);
    };

    if !chapters_sufficient(&chapter_result, total, &state.ffmpeg_manager) {
        state.intro_jobs.mark_chapters_checked(show_id, generation);
        return FastChapterOutcome::Continue(Some(chapter_result));
    }

    if !state.intro_jobs.is_current_generation(show_id, generation) {
        return FastChapterOutcome::Stop;
    }

    let detected_count = chapter_result.intros.len();
    let outro_detected_count = chapter_result.outros.len();
    let mark_scanned = !state.intro_jobs.is_rescan_pending(show_id, generation);
    let err = persist_show_detection(
        state,
        show_id,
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
        show_id,
        generation,
        IntroJobStatus::done(
            show_id.to_string(),
            total,
            total,
            detected_count,
            outro_detected_count,
            "chapters",
            err,
        ),
    ) {
        FastChapterOutcome::Restart(next_force)
    } else {
        FastChapterOutcome::Stop
    }
}

async fn wait_for_ffmpeg(state: &AppState, show_id: &str, generation: u64) -> bool {
    if !state.ffmpeg_manager.is_any_downloading() {
        return resolve_ffmpeg().is_some();
    }

    let pct = state.ffmpeg_manager.snapshot().progress_pct;
    state
        .intro_jobs
        .update_status_if_generation(show_id, generation, |st| {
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
    state
        .intro_jobs
        .update_status_if_generation(show_id, generation, |st| {
            st.ffmpeg_downloading = false;
            st.ffmpeg_progress = None;
        });
    ready
}

async fn run_detection_pass(
    state: &AppState,
    show_id: &str,
    generation: u64,
    inputs: Vec<ServerEpisodeInput>,
    precomputed: Option<ChapterScanResult>,
    pass_force: bool,
) -> Result<ServerDetectionReport> {
    let max_workers = available_cores();
    let jobs = Arc::clone(&state.intro_jobs);
    let store = state.store.clone();
    let sid = show_id.to_string();
    let mut persisted_intros: HashSet<String> = HashSet::new();
    let mut persisted_outros: HashSet<String> = HashSet::new();

    run_blocking(move || {
        detect_show_server_with_callbacks(
            &inputs,
            precomputed,
            true,
            true,
            max_workers,
            |prog| {
                if prog.phase != "chapters" {
                    jobs.mark_chapters_checked(&sid, generation);
                }
                let phase_label = friendly_phase_label(&prog.phase);
                jobs.update_status_if_generation(&sid, generation, |st| {
                    st.phase = phase_label;
                    st.completed = prog.completed;
                    st.total = prog.total;
                });
            },
            |batch_intros, batch_outros| {
                if !jobs.is_current_generation(&sid, generation) {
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
                jobs.update_status_if_generation(&sid, generation, |st| {
                    st.detected_count = intro_count;
                    st.outro_detected_count = outro_count;
                });
            },
        )
    })
    .await
}

async fn run_scan_loop(
    state: AppState,
    show_id: String,
    generation: u64,
    initial_precomputed: Option<ChapterScanResult>,
    initial_force: bool,
) {
    let _permit = match state.intro_jobs.semaphore.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            state.intro_jobs.finish_if_generation(
                &show_id,
                generation,
                IntroJobStatus::error(show_id.clone(), 0, "Intro scan queue closed"),
            );
            return;
        }
    };

    let mut current_force = initial_force;
    let mut current_precomputed = initial_precomputed;

    loop {
        if !state.intro_jobs.is_current_generation(&show_id, generation) {
            return;
        }

        let Some(inputs) = load_show_for_scan(&state, &show_id, generation).await else {
            return;
        };
        let total = inputs.len();

        current_precomputed = match try_fast_chapter_scan(
            &state,
            &show_id,
            generation,
            &inputs,
            current_precomputed,
            current_force,
        )
        .await
        {
            FastChapterOutcome::Continue(pre) => pre,
            FastChapterOutcome::Restart(next_force) => {
                current_force = next_force;
                current_precomputed = None;
                continue;
            }
            FastChapterOutcome::Stop => return,
        };

        let ffmpeg_ready = wait_for_ffmpeg(&state, &show_id, generation).await;
        if !state.intro_jobs.is_current_generation(&show_id, generation) {
            return;
        }

        let report = match run_detection_pass(
            &state,
            &show_id,
            generation,
            inputs,
            current_precomputed.take(),
            current_force,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                state.intro_jobs.finish_if_generation(
                    &show_id,
                    generation,
                    IntroJobStatus::error(show_id.clone(), total, e.to_string()),
                );
                return;
            }
        };

        if !state.intro_jobs.is_current_generation(&show_id, generation) {
            return;
        }

        let detected_count = report.intros.len();
        let outro_detected_count = report.outros.len();
        let pending_before_persist = state.intro_jobs.is_rescan_pending(&show_id, generation);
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
            generation,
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
}

/// Enqueue a server-side background intro/outro scan for `show_id` and await completion.
pub(in crate::server) async fn scan_show_and_wait(state: &AppState, show_id: String, force: bool) {
    let initial = enqueue_background_scan_with_chapters(state, show_id.clone(), None, force);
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
pub(super) fn enqueue_background_scan_with_chapters(
    state: &AppState,
    show_id: String,
    precomputed_chapters: Option<ChapterScanResult>,
    force: bool,
) -> IntroJobStatus {
    let Some((generation, initial)) =
        state
            .intro_jobs
            .register_or_mark_pending(&show_id, precomputed_chapters.is_some(), force)
    else {
        return state
            .intro_jobs
            .status_for(&show_id)
            .unwrap_or_else(|| IntroJobStatus::queued(show_id));
    };

    tokio::spawn(run_scan_loop(
        state.clone(),
        show_id,
        generation,
        precomputed_chapters,
        force,
    ));
    initial
}
