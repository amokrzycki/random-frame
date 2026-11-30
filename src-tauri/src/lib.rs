mod error;
mod nearby;
mod persistence;
mod rate_limit;
mod secure_storage;
mod snapshot;
mod sources;
mod sync;
mod sync_code;
mod sync_crypto;
mod sync_membership_crypto;
mod sync_protocol;
mod sync_transport;
#[cfg(test)]
mod test_support;
mod thumbnail_cache;
mod time;

use chrono::Local;
use error::{AppError, ErrorKind};
#[cfg(test)]
use persistence::SeenStore;
use persistence::{
    activity_day, ActivityStore, CollectionEditorRequest, ExplorationStore, FavoriteItem,
    FavoriteStore, FrameView, HistoryItem, HistorySnapshot, HistoryStore, PersistentState,
    RemoveSavedRequest, RemovedFrame, RemovedSaved, SavedLibrary, SavedUndo, UserPreferences,
};
use reqwest::StatusCode;
use secure_storage::SecureStorage;
use serde::Serialize;
use sources::{prntsc, prntsc::FetchedFrame, prntsc::Prntsc, select_source, Source};
#[cfg(desktop)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    error::Error,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use sync::{CreateSyncResult, JoinMode, LocalSyncSummary, SyncEngine, SyncError, SyncStatus};
use tauri::{ipc::Response, Manager, State};
use tokio::sync::watch;

struct PendingFrame {
    source: String,
    id: String,
    bytes: Arc<Vec<u8>>,
}

/// Only invalid responses, timeouts and network errors count; one good frame resets the count.
const SOURCE_FAILURE_LIMIT: u32 = 3;
const SOURCE_PAUSE_MS: u64 = 60_000;
const SOURCE_PAUSE_MESSAGE: &str =
    "Prnt.sc seems unavailable or has changed. Update the app, or try again later.";

#[derive(Default)]
struct SourceHealth {
    consecutive: u32,
    paused_until: Option<std::time::Instant>,
}

struct AppState {
    data: Arc<PersistentState>,
    #[cfg(desktop)]
    shutdown_started: AtomicBool,
    #[cfg(desktop)]
    shutdown_finished: AtomicBool,
    prntsc: Prntsc,
    nearby: nearby::Nearby,
    history: Arc<HistoryStore>,
    favorites: Arc<FavoriteStore>,
    explored: Arc<ExplorationStore>,
    #[cfg(test)]
    seen: Arc<SeenStore>,
    sync: Option<SyncEngine<SecureStorage>>,
    activity: Arc<ActivityStore>,
    // UI loads one frame at a time; use a keyed cache if concurrent consumers are added.
    pending: Mutex<Option<PendingFrame>>,
    source_health: Mutex<SourceHealth>,
    cancel_draw: watch::Sender<u64>,
    _profile_lock: std::fs::File,
}

/// Held while a test spawns a child process. Until the child execs, it holds a duplicate of every
/// open descriptor, and a `flock` outlives the parent's `close` while any duplicate exists, so
/// another test's drop-then-reopen of a profile would fail with "would block". A fixture that waits
/// for its child should hold the guard for the child's whole life; a server fixture only needs it
/// across `spawn`, which returns after exec.
#[cfg(test)]
static CHILD_SPAWN: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn child_spawn_guard() -> std::sync::MutexGuard<'static, ()> {
    CHILD_SPAWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl AppState {
    fn new(data_directory: &Path, app_handle: Option<tauri::AppHandle>) -> Result<Self, AppError> {
        Self::build(
            data_directory,
            |data| Prntsc::new(Arc::clone(data)),
            app_handle,
        )
    }

    #[cfg(test)]
    fn new_with_test_source(
        data_directory: &Path,
        make_source: impl FnOnce(&Arc<PersistentState>) -> Result<Prntsc, AppError>,
    ) -> Result<Self, AppError> {
        Self::build(data_directory, make_source, None)
    }

    fn build(
        data_directory: &Path,
        make_source: impl FnOnce(&Arc<PersistentState>) -> Result<Prntsc, AppError>,
        app_handle: Option<tauri::AppHandle>,
    ) -> Result<Self, AppError> {
        #[cfg(test)]
        drop(child_spawn_guard());
        std::fs::create_dir_all(data_directory).map_err(AppError::persistence)?;
        let profile_lock = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(data_directory.join("profile.lock"))
            .map_err(AppError::persistence)?;
        profile_lock.try_lock().map_err(|error| {
            AppError::persistence(format!(
                "Cannot lock app data; another Random Frame may be running: {error}"
            ))
        })?;
        let data = Arc::new(PersistentState::new(data_directory)?);
        let prntsc = make_source(&data)?;
        let explored = Arc::clone(&data.explored);
        let activity = Arc::clone(&data.activity);
        let history = Arc::clone(&data.history);
        #[cfg(test)]
        let seen = Arc::clone(&data.seen);
        let favorites = Arc::clone(&data.favorites);

        let sync = Some(SyncEngine::new(
            data_directory,
            Arc::clone(&data),
            SecureStorage::default(),
            std::env::var("RANDOM_FRAME_SYNC_BASE_URL")
                .ok()
                .as_deref()
                .or(option_env!("RANDOM_FRAME_SYNC_BASE_URL")),
            app_handle,
        ));
        Ok(Self {
            prntsc,
            nearby: nearby::Nearby::default(),
            data,
            #[cfg(desktop)]
            shutdown_started: AtomicBool::new(false),
            #[cfg(desktop)]
            shutdown_finished: AtomicBool::new(false),
            history,
            favorites,
            explored,
            #[cfg(test)]
            seen,
            sync,
            activity,
            pending: Mutex::new(None),
            source_health: Mutex::new(SourceHealth::default()),
            cancel_draw: watch::channel(0).0,
            _profile_lock: profile_lock,
        })
    }

    /// The pause error while the shared pause is active; clears an expired pause.
    fn paused_error(&self) -> Option<AppError> {
        let mut health = self
            .source_health
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match health.paused_until {
            Some(until) if until > std::time::Instant::now() => {
                Some(AppError::new(ErrorKind::SourcePaused, SOURCE_PAUSE_MESSAGE))
            }
            _ => {
                health.paused_until = None;
                None
            }
        }
    }

    /// Records one bad source response; returns true when it is the failure that pauses.
    fn note_source_failure(&self) -> bool {
        let mut health = self
            .source_health
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        health.consecutive += 1;
        if health.consecutive >= SOURCE_FAILURE_LIMIT {
            health.consecutive = 0;
            health.paused_until =
                Some(std::time::Instant::now() + Duration::from_millis(SOURCE_PAUSE_MS));
            true
        } else {
            false
        }
    }

    fn reset_source_failures(&self) {
        self.source_health
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .consecutive = 0;
    }

    #[cfg(test)]
    fn consecutive_source_failures(&self) -> u32 {
        self.source_health
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .consecutive
    }

    /// Aborts the running draw; the attempt is abandoned, not counted as a failure.
    fn request_cancel(&self) {
        self.cancel_draw
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    async fn flush_before_exit(&self) {
        // One bounded final attempt; an interrupted publication stays durable for the next start.
        if let Some(sync) = &self.sync {
            let _ = sync.flush_pending().await;
        }
    }

    fn store_pending(&self, frame: &mut FetchedFrame) {
        let pending = PendingFrame {
            source: frame.item.source.clone(),
            id: frame.item.id.clone(),
            bytes: std::mem::take(&mut frame.bytes),
        };
        *self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pending);
    }

    fn take_pending(&self, source: &str, id: &str) -> Option<Arc<Vec<u8>>> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending
            .as_ref()
            .is_some_and(|frame| frame.source == source && frame.id == id)
        {
            pending.take().map(|frame| frame.bytes)
        } else {
            None
        }
    }
}

const LEGACY_ID_SPACE_SIZE: u64 = 4_773_622_240;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExplorationStats {
    explored: usize,
    total: u64,
    viewable: usize,
    unavailable: usize,
    unclassified: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum RetryDecision {
    RetryNow,
    RetryAfter(Duration),
    Abort,
}

fn retry_decision(attempt: usize, error: &AppError) -> RetryDecision {
    if attempt >= 19
        || error.is_upstream_status(StatusCode::FORBIDDEN)
        || error.is_upstream_status(StatusCode::TOO_MANY_REQUESTS)
    {
        RetryDecision::Abort
    } else if matches!(error.kind, ErrorKind::NotFound | ErrorKind::NoNewFrame) {
        RetryDecision::RetryNow
    } else {
        RetryDecision::RetryAfter(Duration::from_millis(150 * (attempt as u64 + 1)))
    }
}

async fn random_frame(source: Source, state: &AppState) -> Result<FetchedFrame, AppError> {
    if let Some(error) = state.paused_error() {
        return Err(error);
    }
    let mut canceled = state.cancel_draw.subscribe();
    let mut attempt = 0;
    loop {
        let result = match source {
            Source::Prntsc => {
                tokio::select! {
                    result = state.prntsc.get_random_frame() => result,
                    _ = canceled.changed() => {
                        return Err(AppError::invalid_input("Draw canceled"));
                    }
                }
            }
            Source::InternetArchive => Err(AppError::new(
                ErrorKind::UnavailableSource,
                "Internet Archive source is not available yet",
            )),
        };
        match result {
            Ok(frame) => {
                state.reset_source_failures();
                return Ok(frame);
            }
            Err(error) => match retry_decision(attempt, &error) {
                RetryDecision::Abort => return Err(error),
                RetryDecision::RetryNow => state.reset_source_failures(),
                RetryDecision::RetryAfter(delay) => {
                    if matches!(
                        error.kind,
                        ErrorKind::InvalidResponse | ErrorKind::Timeout | ErrorKind::Network
                    ) && state.note_source_failure()
                    {
                        return Err(AppError::new(ErrorKind::SourcePaused, SOURCE_PAUSE_MESSAGE));
                    }
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        _ = canceled.changed() => {
                            return Err(AppError::invalid_input("Draw canceled"));
                        }
                    }
                }
            },
        }
        attempt += 1;
    }
}

#[tauri::command]
async fn get_random_frame(
    source: Option<String>,
    state: State<'_, AppState>,
) -> Result<prntsc::RandomItem, AppError> {
    let source = select_source(source.as_deref().unwrap_or("prntsc"))?;
    let mut frame = random_frame(source, &state).await?;
    let item = frame.item.clone();
    state.store_pending(&mut frame);
    Ok(item)
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
fn cancel_draw(state: State<'_, AppState>) {
    state.request_cancel();
}

#[derive(Serialize)]
struct StorageNotice {
    file: String,
}

/// Reports once that a damaged store was moved aside at startup, then never again.
#[tauri::command]
fn take_storage_notice() -> Option<StorageNotice> {
    persistence::take_corrupt_notice().map(|file| StorageNotice { file })
}

#[tauri::command]
async fn get_frame_by_id(
    source: Option<String>,
    id: String,
    intent: Option<String>,
    state: State<'_, AppState>,
) -> Result<prntsc::RandomItem, AppError> {
    let source = select_source(source.as_deref().unwrap_or("prntsc"))?;
    prntsc::validate_item_id(&id)?;
    let mut frame = match source {
        Source::Prntsc => {
            if nearby_intent(intent.as_deref())? {
                if let Some(frame) = state.nearby.take_handoff(&id) {
                    frame
                } else {
                    nearby_full(&state, &id).await?
                }
            } else {
                state.prntsc.get_frame(&id).await?
            }
        }
        Source::InternetArchive => {
            return Err(AppError::new(
                ErrorKind::UnavailableSource,
                "Internet Archive source is not available yet",
            ));
        }
    };
    let item = frame.item.clone();
    state.store_pending(&mut frame);
    Ok(item)
}

#[tauri::command]
async fn get_frame_image(
    source: Option<String>,
    id: String,
    intent: Option<String>,
    state: State<'_, AppState>,
) -> Result<Response, AppError> {
    let source = select_source(source.as_deref().unwrap_or("prntsc"))?;
    prntsc::validate_item_id(&id)?;
    if let Some(bytes) = state.take_pending(source.id(), &id) {
        return Ok(Response::new((*bytes).clone()));
    }

    let frame = match source {
        Source::Prntsc => {
            if nearby_intent(intent.as_deref())? {
                if let Some(frame) = state.nearby.take_handoff(&id) {
                    frame
                } else {
                    nearby_full(&state, &id).await?
                }
            } else {
                state.prntsc.get_frame(&id).await?
            }
        }
        Source::InternetArchive => {
            return Err(AppError::new(
                ErrorKind::UnavailableSource,
                "Internet Archive source is not available yet",
            ));
        }
    };
    Ok(Response::new((*frame.bytes).clone()))
}

fn nearby_intent(intent: Option<&str>) -> Result<bool, AppError> {
    match intent {
        None | Some("standard") => Ok(false),
        Some("nearby") => Ok(true),
        _ => Err(AppError::invalid_input("Invalid fetch intent")),
    }
}
async fn nearby_full(state: &AppState, id: &str) -> Result<FetchedFrame, AppError> {
    let result = state.prntsc.fetch_outcome(id, false, true).await?;
    if matches!(&result, prntsc::FetchOutcome::ConfirmedUnavailable { .. }) {
        state.data.record_check(
            prntsc::item_id_value(id)?,
            persistence::ExplorationOutcome::Rejected,
        )?;
    }
    result.into_frame()
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri commands require owned arguments and state extractors"
)]
fn set_nearby_window(
    session_id: String,
    generation: u64,
    center_id: String,
    anchor_id: String,
    state: State<'_, AppState>,
) -> Result<nearby::WindowState, AppError> {
    state
        .nearby
        .set_window(&session_id, generation, &center_id, &anchor_id, &state.data)
}
#[tauri::command]
async fn resolve_nearby_frame(
    session_id: String,
    generation: u64,
    id: String,
    retry: Option<bool>,
    state: State<'_, AppState>,
    files: State<'_, thumbnail_cache::ThumbnailCache>,
) -> Result<nearby::Resolution, AppError> {
    state
        .nearby
        .resolve(
            &session_id,
            generation,
            &id,
            retry.unwrap_or(false),
            &state.prntsc,
            &state.data,
            &files,
        )
        .await
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri commands require owned arguments and state extractors"
)]
fn get_nearby_thumbnail(
    session_id: String,
    thumbnail_handle: String,
    state: State<'_, AppState>,
) -> Result<Response, AppError> {
    state
        .nearby
        .thumbnail(&session_id, &thumbnail_handle)
        .map(Response::new)
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri commands require owned arguments and state extractors"
)]
fn close_nearby(
    session_id: String,
    selected_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    state.nearby.close(&session_id, selected_id.as_deref())
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri commands require owned arguments and state extractors"
)]
fn record_nearby_history_item(
    item: HistoryItem,
    state: State<'_, AppState>,
) -> Result<HistorySnapshot, AppError> {
    state.data.accept_nearby(&item)
}

#[tauri::command]
async fn get_thumbnail_image(
    source: Option<String>,
    id: String,
    state: State<'_, AppState>,
) -> Result<Response, AppError> {
    let source = select_source(source.as_deref().unwrap_or("prntsc"))?;
    prntsc::validate_item_id(&id)?;
    let frame = match source {
        Source::Prntsc => state.prntsc.get_thumbnail(&id).await?,
        Source::InternetArchive => {
            return Err(AppError::new(
                ErrorKind::UnavailableSource,
                "Internet Archive source is not available yet",
            ));
        }
    };
    Ok(Response::new((*frame.bytes).clone()))
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
fn get_history(state: State<'_, AppState>) -> Result<HistorySnapshot, AppError> {
    state.data.read(|| Ok(state.history.snapshot()))
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
fn record_history_item(
    item: HistoryItem,
    state: State<'_, AppState>,
) -> Result<HistorySnapshot, AppError> {
    record_accepted_frame(&item, &state)
}

fn record_accepted_frame(
    item: &HistoryItem,
    state: &AppState,
) -> Result<HistorySnapshot, AppError> {
    let source = select_source(&item.source)?;
    if source == Source::Prntsc {
        prntsc::item_id_value(&item.id)?;
    }
    state.data.accept(item)
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
fn select_history_item(
    index: usize,
    source: Option<String>,
    id: Option<String>,
    state: State<'_, AppState>,
) -> Result<HistorySnapshot, AppError> {
    state.data.read(|| match (source, id) {
        (Some(source), Some(id)) => state.history.select_frame(&source, &id),
        (None, None) => state.history.select(index),
        _ => Err(AppError::invalid_input("Incomplete frame identity")),
    })
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
// Like a clear, a single removal leaves favorites, seen frames, and stats alone.
fn remove_history_item(
    source: String,
    id: String,
    state: State<'_, AppState>,
) -> Result<RemovedFrame, AppError> {
    state.data.read(|| state.history.remove(&source, &id))
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
fn restore_history_item(
    item: HistoryItem,
    order_at: u64,
    last_view: crate::snapshot::ViewStamp,
    state: State<'_, AppState>,
) -> Result<HistorySnapshot, AppError> {
    state
        .data
        .read(|| state.history.restore(item, order_at, last_view))
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
// Favorites, seen frames, and classified exploration outlive a local history clear.
fn clear_history(state: State<'_, AppState>) -> Result<(), AppError> {
    clear_local_history(&state)
}

fn clear_local_history(state: &AppState) -> Result<(), AppError> {
    let request = state.data.prepare_clear()?;
    state.data.commit_clear(&request)
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
fn get_favorites(state: State<'_, AppState>) -> Result<Vec<FavoriteItem>, AppError> {
    state.data.read(|| Ok(state.favorites.snapshot()))
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
fn toggle_favorite(
    item: FavoriteItem,
    state: State<'_, AppState>,
) -> Result<Vec<FavoriteItem>, AppError> {
    let source = select_source(&item.source)?;
    if source == Source::Prntsc {
        prntsc::validate_item_id(&item.id)?;
    }
    state.data.read(|| state.favorites.toggle(item))
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
fn clear_favorites(state: State<'_, AppState>) -> Result<(), AppError> {
    state.data.read(|| state.favorites.clear())
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors are passed by value"
)]
fn get_saved_library(state: State<'_, AppState>) -> Result<SavedLibrary, AppError> {
    state.data.read(|| Ok(state.favorites.library()))
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors are passed by value"
)]
fn save_frame(
    item: FavoriteItem,
    collection_id: Option<snapshot::OperationId>,
    state: State<'_, AppState>,
) -> Result<SavedLibrary, AppError> {
    let source = select_source(&item.source)?;
    if source == Source::Prntsc {
        prntsc::validate_item_id(&item.id)?;
    }
    state
        .data
        .read(|| state.favorites.save_frame(item, collection_id))
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors are passed by value"
)]
fn commit_collection_editor(
    request: CollectionEditorRequest,
    state: State<'_, AppState>,
) -> Result<SavedLibrary, AppError> {
    state.data.read(|| state.favorites.commit_editor(request))
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command IPC arguments are passed by value"
)]
fn create_collection(name: String, state: State<'_, AppState>) -> Result<SavedLibrary, AppError> {
    state.data.read(|| state.favorites.create_collection(&name))
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command IPC arguments are passed by value"
)]
fn rename_collection(
    collection_id: snapshot::OperationId,
    name: String,
    state: State<'_, AppState>,
) -> Result<SavedLibrary, AppError> {
    state
        .data
        .read(|| state.favorites.rename_collection(collection_id, &name))
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors are passed by value"
)]
fn delete_collection(
    collection_id: snapshot::OperationId,
    state: State<'_, AppState>,
) -> Result<SavedLibrary, AppError> {
    state
        .data
        .read(|| state.favorites.delete_collection(collection_id))
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors are passed by value"
)]
fn remove_saved_frame(
    request: RemoveSavedRequest,
    state: State<'_, AppState>,
) -> Result<RemovedSaved, AppError> {
    if request.frames.len() != 1 {
        return Err(AppError::invalid_input("Expected one saved frame"));
    }
    state.data.read(|| state.favorites.remove_saved(request))
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors are passed by value"
)]
fn clear_saved_frames(
    request: RemoveSavedRequest,
    state: State<'_, AppState>,
) -> Result<RemovedSaved, AppError> {
    state.data.read(|| state.favorites.remove_saved(request))
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors are passed by value"
)]
fn restore_saved_frames(
    undo: SavedUndo,
    state: State<'_, AppState>,
) -> Result<SavedLibrary, AppError> {
    state.data.read(|| state.favorites.restore_saved(&undo))
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
fn get_exploration_stats(state: State<'_, AppState>) -> Result<ExplorationStats, AppError> {
    state.data.read(|| {
        let (explored, viewable, unavailable, unclassified) = state.explored.counts();
        Ok(ExplorationStats {
            explored,
            total: LEGACY_ID_SPACE_SIZE,
            viewable,
            unavailable,
            unclassified,
        })
    })
}

// Half a year keeps the heatmap compact; a full year would force tiny cells or widen the dialog.
// Acts as a rolling-window cap, not a fixed size: `ActivityStore::recent_days` never renders days
// before tracking started, so a fresh install shows fewer days until it grows into this window.
const ACTIVITY_WINDOW_DAYS: u32 = 183;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DailyActivity {
    date: String,
    viewed: u64,
    rejected: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ViewingActivity {
    viewed_total: u64,
    days: Vec<DailyActivity>,
    local_view_times: Vec<Option<u64>>,
    frame_views: Vec<FrameView>,
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
fn get_viewing_activity(state: State<'_, AppState>) -> Result<ViewingActivity, AppError> {
    state.data.read(|| {
        let today = activity_day(&Local::now());
        let days = state
            .activity
            .recent_days(today, ACTIVITY_WINDOW_DAYS)
            .into_iter()
            .map(|(date, daily)| DailyActivity {
                date,
                viewed: daily.viewed,
                rejected: daily.rejected,
            })
            .collect();
        let frame_views = state.activity.draw_frame_views();
        Ok(ViewingActivity {
            viewed_total: state.activity.viewed_total(),
            days,
            local_view_times: draw_view_times(&state.history.snapshot().history, &frame_views),
            frame_views,
        })
    })
}

fn draw_view_times(history: &[HistoryItem], frame_views: &[FrameView]) -> Vec<Option<u64>> {
    let normalized_id = |source: &str, id: &str| {
        if source == "prntsc" {
            prntsc::item_id_value(id).map_or_else(|_| id.to_owned(), prntsc::value_to_base36)
        } else {
            id.to_owned()
        }
    };
    let mut times = std::collections::HashMap::with_capacity(frame_views.len());
    for view in frame_views {
        // Preserve the first discovery, including historical leading-zero aliases.
        times
            .entry((view.source.as_str(), normalized_id(&view.source, &view.id)))
            .or_insert(view.at_ms);
    }
    history
        .iter()
        .map(|item| {
            times
                .get(&(item.source.as_str(), normalized_id(&item.source, &item.id)))
                .copied()
        })
        .collect()
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors are passed by value"
)]
fn prepare_history_clear(state: State<'_, AppState>) -> Result<String, AppError> {
    state.data.prepare_clear()
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command arguments must be passed by value"
)]
fn commit_history_clear(request_id: String, state: State<'_, AppState>) -> Result<(), AppError> {
    state.data.commit_clear(&request_id)
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command arguments must be passed by value"
)]
fn cancel_history_clear(request_id: String, state: State<'_, AppState>) -> Result<(), AppError> {
    state.data.cancel_clear(&request_id)
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command arguments must be passed by value"
)]
fn get_user_preferences(state: State<'_, AppState>) -> Result<UserPreferences, AppError> {
    state.data.read(|| Ok(state.data.preferences.get()))
}
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command arguments must be passed by value"
)]
fn set_user_preferences(
    preferences: UserPreferences,
    state: State<'_, AppState>,
) -> Result<UserPreferences, AppError> {
    state.data.read(|| state.data.preferences.set(preferences))
}

#[tauri::command]
async fn get_sync_status(state: State<'_, AppState>) -> Result<SyncStatus, SyncError> {
    match &state.sync {
        Some(sync) => sync.status().await,
        None => Ok(SyncStatus::unsupported()),
    }
}

#[tauri::command]
async fn create_sync(state: State<'_, AppState>) -> Result<CreateSyncResult, SyncError> {
    match &state.sync {
        Some(sync) => sync.create().await,
        None => Err(SyncError::UnsupportedPlatform),
    }
}

#[tauri::command]
async fn join_sync(
    code: String,
    mode: JoinMode,
    state: State<'_, AppState>,
) -> Result<SyncStatus, SyncError> {
    match &state.sync {
        Some(sync) => sync.join(&code, mode).await,
        None => Err(SyncError::UnsupportedPlatform),
    }
}

#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command state extractors must be passed by value"
)]
fn get_sync_join_summary(state: State<'_, AppState>) -> Result<LocalSyncSummary, SyncError> {
    match &state.sync {
        Some(sync) => sync.local_summary(),
        None => Err(SyncError::UnsupportedPlatform),
    }
}

#[tauri::command]
async fn sync_now(state: State<'_, AppState>) -> Result<SyncStatus, SyncError> {
    match &state.sync {
        Some(sync) => sync.sync_now().await,
        None => Err(SyncError::UnsupportedPlatform),
    }
}

#[tauri::command]
async fn startup_sync(state: State<'_, AppState>) -> Result<SyncStatus, SyncError> {
    match &state.sync {
        Some(sync) => sync.startup_sync().await,
        None => Ok(SyncStatus::unsupported()),
    }
}

#[tauri::command]
async fn leave_sync(state: State<'_, AppState>) -> Result<SyncStatus, SyncError> {
    match &state.sync {
        Some(sync) => sync.leave().await,
        None => Err(SyncError::UnsupportedPlatform),
    }
}

#[tauri::command]
async fn get_sync_code(state: State<'_, AppState>) -> Result<String, SyncError> {
    match &state.sync {
        Some(sync) => sync.show_code().await,
        None => Err(SyncError::UnsupportedPlatform),
    }
}

#[tauri::command]
async fn new_sync_code(state: State<'_, AppState>) -> Result<String, SyncError> {
    match &state.sync {
        Some(sync) => sync.new_code().await,
        None => Err(SyncError::UnsupportedPlatform),
    }
}

#[tauri::command]
async fn remove_sync_device(
    member_id: String,
    state: State<'_, AppState>,
) -> Result<SyncStatus, SyncError> {
    match &state.sync {
        Some(sync) => sync.remove_device(&member_id).await,
        None => Err(SyncError::UnsupportedPlatform),
    }
}

#[tauri::command]
async fn dissolve_sync(state: State<'_, AppState>) -> Result<SyncStatus, SyncError> {
    match &state.sync {
        Some(sync) => sync.dissolve_group().await,
        None => Err(SyncError::UnsupportedPlatform),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(
    clippy::struct_excessive_bools,
    reason = "Each flag is an independent platform feature read by the frontend"
)]
struct PlatformCapabilities {
    platform: &'static str,
    sync: bool,
    desktop_window_controls: bool,
    updater: bool,
    image_clipboard: bool,
}

#[tauri::command]
fn get_platform_capabilities() -> PlatformCapabilities {
    PlatformCapabilities {
        platform: std::env::consts::OS,
        sync: true,
        desktop_window_controls: cfg!(desktop),
        updater: cfg!(desktop),
        image_clipboard: cfg!(desktop),
    }
}

/// Finishes the activity, as the system Back does from the first screen. Tauri's own exit kills the
/// process instead, and its `plugin:app|exit` is not exposed to the frontend.
#[cfg(target_os = "android")]
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri command extractors must be passed by value"
)]
async fn exit_app(webview: tauri::Webview, state: State<'_, AppState>) -> tauri::Result<()> {
    state.flush_before_exit().await;
    webview.with_webview(|platform| {
        platform.jni_handle().exec(|env, activity, _webview| {
            let _ = env.call_method(activity, "finish", "()V", &[]);
        });
    })
}

#[cfg(desktop)]
fn focus_running_window(app: &tauri::AppHandle, _argv: Vec<String>, _cwd: String) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// A failed start has no window to show the error in; a native dialog stands in.
fn show_start_failure(handle: &tauri::AppHandle, error: &AppError) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
    handle
        .dialog()
        .message(error.to_string())
        .kind(MessageDialogKind::Error)
        .title("Random Frame")
        .show(|_| std::process::exit(1));
}

#[cfg(mobile)]
#[tauri::mobile_entry_point]
fn mobile_main() {
    // Android has no caller to report to; a failed start ends with the activity.
    let _ = run();
}

#[cfg(desktop)]
fn request_shutdown(app: &tauri::AppHandle, code: i32) {
    let state = app.state::<AppState>();
    if state.shutdown_started.swap(true, Ordering::AcqRel) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        state.flush_before_exit().await;
        state.shutdown_finished.store(true, Ordering::Release);
        app.exit(code);
    });
}

fn handle_lifecycle(app: &tauri::AppHandle, event: tauri::RunEvent) {
    #[cfg(desktop)]
    match event {
        tauri::RunEvent::WindowEvent {
            event: tauri::WindowEvent::CloseRequested { api, .. },
            ..
        } => {
            api.prevent_close();
            request_shutdown(app, 0);
        }
        tauri::RunEvent::ExitRequested { api, code, .. }
            if !app
                .state::<AppState>()
                .shutdown_finished
                .load(Ordering::Acquire) =>
        {
            api.prevent_exit();
            request_shutdown(app, code.unwrap_or(0));
        }
        _ => {}
    }
    #[cfg(mobile)]
    let _ = (app, event);
}

/// Starts the application.
///
/// # Errors
///
/// Returns an error when the HTTP client or Tauri runtime cannot be initialized.
pub fn run() -> Result<(), Box<dyn Error>> {
    let builder = tauri::Builder::default();
    // A second launch must never reach setup; it raises the running window instead.
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(focus_running_window));
    let builder = builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_opener::init());
    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build());
    builder
        .setup(|app| {
            let data_directory = app.path().app_data_dir()?;
            let handle = app.handle().clone();
            let state = match AppState::new(&data_directory, Some(handle.clone())) {
                Ok(state) => state,
                Err(error) => {
                    // Exit from the dialog callback: the dialog needs the event loop alive.
                    show_start_failure(&handle, &error);
                    return Ok(());
                }
            };
            app.manage(state);
            thumbnail_cache::setup(app)?;
            // Background publication starts once state exists; edits made during a
            // mutation, focus/resume or restart retrigger it.
            let changes = app.state::<AppState>().data.subscribe_changes();
            tauri::async_runtime::spawn(async move {
                let state = handle.state::<AppState>();
                if let Some(sync) = &state.sync {
                    sync.run_background(changes).await;
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_platform_capabilities,
            #[cfg(target_os = "android")]
            exit_app,
            set_nearby_window,
            resolve_nearby_frame,
            get_nearby_thumbnail,
            close_nearby,
            record_nearby_history_item,
            get_random_frame,
            cancel_draw,
            take_storage_notice,
            get_frame_by_id,
            get_frame_image,
            get_thumbnail_image,
            thumbnail_cache::list_thumbnail_cache,
            thumbnail_cache::read_thumbnail_cache,
            thumbnail_cache::save_thumbnail_cache,
            get_history,
            record_history_item,
            select_history_item,
            remove_history_item,
            restore_history_item,
            clear_history,
            prepare_history_clear,
            commit_history_clear,
            cancel_history_clear,
            get_user_preferences,
            set_user_preferences,
            get_favorites,
            toggle_favorite,
            clear_favorites,
            get_saved_library,
            save_frame,
            commit_collection_editor,
            create_collection,
            rename_collection,
            delete_collection,
            remove_saved_frame,
            clear_saved_frames,
            restore_saved_frames,
            get_exploration_stats,
            get_viewing_activity,
            get_sync_status,
            create_sync,
            join_sync,
            get_sync_join_summary,
            get_sync_code,
            new_sync_code,
            remove_sync_device,
            dissolve_sync,
            sync_now,
            startup_sync,
            leave_sync
        ])
        .build(tauri::generate_context!())?
        .run(handle_lifecycle);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_lock_blocks_other_processes_until_exit() -> Result<(), Box<dyn Error>> {
        const DIRECTORY: &str = "RF_TEST_LOCK_DIRECTORY";
        if let Some(directory) = std::env::var_os(DIRECTORY) {
            let state = AppState::new(Path::new(&directory), None);
            assert_eq!(
                state.is_ok(),
                std::env::var_os("RF_TEST_LOCK_AVAILABLE").is_some()
            );
            return Ok(());
        }
        let directory = test_state_directory("profile-lock");
        let state = AppState::new(&directory, None)?;
        record_accepted_frame(&history_item("abc123"), &state)?;
        let history = std::fs::read(directory.join("history-v3.json"))?;
        let child = |available: bool| {
            let _spawning = child_spawn_guard();
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command.args([
                "--exact",
                "tests::profile_lock_blocks_other_processes_until_exit",
            ]);
            command.env(DIRECTORY, &directory);
            command.env_remove("RF_TEST_LOCK_AVAILABLE");
            if available {
                command.env("RF_TEST_LOCK_AVAILABLE", "1");
            }
            command.output()
        };
        let output = child(false)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(std::fs::read(directory.join("history-v3.json"))?, history);
        drop(state);
        assert!(child(true)?.status.success());
        assert!(AppState::new(&directory, None)?
            .history
            .snapshot()
            .history
            .iter()
            .any(|x| x.id == "abc123"));
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn preserves_retry_decisions_and_linear_backoff() {
        let missing = AppError::upstream("source", StatusCode::NOT_FOUND);
        let forbidden = AppError::upstream("source", StatusCode::FORBIDDEN);
        let limited = AppError::upstream("source", StatusCode::TOO_MANY_REQUESTS);
        let network = AppError::new(ErrorKind::Network, "network");

        assert_eq!(retry_decision(0, &missing), RetryDecision::RetryNow);
        assert_eq!(retry_decision(0, &forbidden), RetryDecision::Abort);
        assert_eq!(retry_decision(0, &limited), RetryDecision::Abort);
        assert_eq!(
            retry_decision(2, &network),
            RetryDecision::RetryAfter(Duration::from_millis(450))
        );
        assert_eq!(retry_decision(19, &missing), RetryDecision::Abort);
        let no_new_frame = AppError::new(ErrorKind::NoNewFrame, "No new frame");
        assert_eq!(retry_decision(0, &no_new_frame), RetryDecision::RetryNow);
        assert_eq!(retry_decision(19, &no_new_frame), RetryDecision::Abort);
    }

    #[test]
    fn desktop_capabilities_keep_desktop_features() -> Result<(), serde_json::Error> {
        assert_eq!(
            serde_json::to_value(get_platform_capabilities())?,
            serde_json::json!({
                "platform": std::env::consts::OS,
                "sync": true,
                "desktopWindowControls": true,
                "updater": true,
                "imageClipboard": true,
            })
        );
        Ok(())
    }

    pub(super) fn test_state_directory(name: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        std::env::temp_dir().join(format!(
            "random-frame-lib-{name}-{}-{nonce}",
            std::process::id()
        ))
    }

    fn history_item(id: &str) -> HistoryItem {
        HistoryItem {
            source: "prntsc".to_owned(),
            id: id.to_owned(),
            source_page_url: format!("https://prnt.sc/{id}"),
            viewed_at: 42,
        }
    }

    #[test]
    fn startup_seen_follows_history_but_never_exploration_evidence() -> Result<(), AppError> {
        let directory = test_state_directory("seen-startup");
        let state = AppState::new(&directory, None)?;
        state.data.merge(&crate::snapshot::SyncSnapshot {
            exploration: vec![crate::snapshot::ExplorationRecord {
                source: "prntsc".into(),
                id: "abc123".into(),
                evidence: 1,
            }],
            ..crate::snapshot::SyncSnapshot::default()
        })?;
        let id = prntsc::item_id_value("abc123")?;
        assert!(!state.seen.contains(id));
        drop(state);
        // Restarting must not reinterpret exploration evidence as a view either.
        let state = AppState::new(&directory, None)?;
        assert!(!state.seen.contains(id));
        record_accepted_frame(&history_item("abc123"), &state)?;
        assert!(state.seen.contains(id));
        std::fs::remove_dir_all(directory).map_err(AppError::persistence)
    }

    #[test]
    fn clear_preserves_seen_and_restart_keeps_it() -> Result<(), AppError> {
        let directory = test_state_directory("seen-clear-restart");
        let state = AppState::new(&directory, None)?;
        record_accepted_frame(&history_item("abc123"), &state)?;
        let id = prntsc::item_id_value("abc123")?;
        assert!(state.seen.contains(id));

        record_accepted_frame(&history_item("abc124"), &state)?;
        record_accepted_frame(&history_item("abc124"), &state)?;
        assert!(state.seen.contains(prntsc::item_id_value("abc124")?));
        assert_eq!(state.activity.viewed_total(), 2);
        clear_local_history(&state)?;
        assert_eq!(state.history.snapshot().history, vec![]);
        assert_eq!(state.explored.count(), 2);
        assert_eq!(state.explored.viewable_count(), 2);
        assert_eq!(state.activity.viewed_total(), 0);
        assert!(state.seen.contains(id));
        drop(state);
        let restarted = AppState::new(&directory, None)?;
        assert!(restarted.seen.contains(id));
        assert_eq!(restarted.explored.count(), 2);
        assert_eq!(restarted.explored.viewable_count(), 2);
        assert_eq!(restarted.activity.viewed_total(), 0);
        drop(restarted);
        std::fs::remove_dir_all(directory).map_err(AppError::persistence)
    }

    #[test]
    fn accepted_manual_frame_is_seen_once_without_blocking_reopen() -> Result<(), AppError> {
        let directory = test_state_directory("manual-seen");
        let state = AppState::new(&directory, None)?;
        let id = prntsc::item_id_value("abc123")?;
        record_accepted_frame(&history_item("abc123"), &state)?;
        assert!(state.seen.contains(id));
        assert_eq!(state.explored.viewable_count(), 1);
        record_accepted_frame(&history_item("abc123"), &state)?;
        assert_eq!(state.history.snapshot().history.len(), 1);
        assert_eq!(state.activity.viewed_total(), 1);
        drop(state);
        std::fs::remove_dir_all(directory).map_err(AppError::persistence)
    }

    #[test]
    fn remote_snapshot_changes_only_seen() -> Result<(), AppError> {
        let directory = test_state_directory("remote-seen");
        let state = AppState::new(&directory, None)?;
        let history_before = state.history.snapshot();
        assert_eq!(state.seen.merge([42_u64])?, 1);
        assert!(state.seen.contains(42));
        assert_eq!(state.explored.count(), 0);
        assert_eq!(state.activity.viewed_total(), 0);
        assert_eq!(
            state.history.snapshot().history.len(),
            history_before.history.len()
        );
        drop(state);
        let restarted = AppState::new(&directory, None)?;
        assert!(restarted.seen.contains(42));
        assert_eq!(restarted.explored.count(), 0);
        drop(restarted);
        std::fs::remove_dir_all(directory).map_err(AppError::persistence)
    }

    #[tokio::test(start_paused = true)]
    async fn internet_archive_source_never_touches_exploration_or_activity_state(
    ) -> Result<(), AppError> {
        // InternetArchive must short-circuit before state.prntsc, or its ids leak into Prnt.sc counters.
        let directory = test_state_directory("internet-archive");
        let state = AppState::new(&directory, None)?;

        let result = random_frame(Source::InternetArchive, &state).await;

        assert!(matches!(
            result,
            Err(AppError {
                kind: ErrorKind::UnavailableSource,
                ..
            })
        ));
        assert_eq!(state.explored.count(), 0);
        assert_eq!(state.activity.viewed_total(), 0);
        drop(state);
        std::fs::remove_dir_all(directory).map_err(AppError::persistence)
    }
}

#[cfg(test)]
mod startup_guard_tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn early_close_flush_is_bounded_and_does_not_block_a_clean_state() -> Result<(), AppError>
    {
        let path = tests::test_state_directory("early-close");
        let state = AppState::new(&path, None)?;
        let started = tokio::time::Instant::now();
        state.flush_before_exit().await;
        // A clean state has nothing to publish; the close budget is never consumed.
        assert_eq!(started.elapsed(), Duration::ZERO);
        drop(state);
        std::fs::remove_dir_all(path).map_err(AppError::persistence)?;
        Ok(())
    }
}

#[cfg(test)]
mod source_pause_tests {
    use super::*;
    use crate::test_support::{application_request, notice_span, ApplicationRequest};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    const PAGE: &str = "<img id='screenshot-image' src='https://i.imgur.com/test.png'>";

    #[derive(Clone)]
    enum PageReply {
        Status(&'static str),
        Good,
        Hang,
    }

    struct Fixture {
        base: String,
        pages: Arc<AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
        release: Arc<tokio::sync::Notify>,
    }

    impl Fixture {
        async fn start(replies: Vec<PageReply>) -> Result<Self, Box<dyn std::error::Error>> {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?.to_string();
            let pages = Arc::new(AtomicUsize::new(0));
            let replies = Arc::new(std::sync::Mutex::new(VecDeque::from(replies)));
            let release = Arc::new(tokio::sync::Notify::new());
            let server = {
                let (pages, replies, release) = (
                    Arc::clone(&pages),
                    Arc::clone(&replies),
                    Arc::clone(&release),
                );
                tokio::spawn(async move {
                    while let Ok((mut stream, _)) = listener.accept().await {
                        let (pages, replies, release) = (
                            Arc::clone(&pages),
                            Arc::clone(&replies),
                            Arc::clone(&release),
                        );
                        tokio::spawn(async move {
                            let mut request = [0; 2048];
                            let n = stream.read(&mut request).await.unwrap_or(0);
                            let text = String::from_utf8_lossy(&request[..n]).into_owned();
                            let response = match application_request(&text) {
                                Some((ApplicationRequest::Page, _)) => {
                                    pages.fetch_add(1, Ordering::SeqCst);
                                    let reply = {
                                        let mut queue = replies
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                                        queue.pop_front().unwrap_or(PageReply::Good)
                                    };
                                    match reply {
                                        PageReply::Status(line) => format!(
                                            "HTTP/1.1 {line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        ),
                                        PageReply::Good => format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PAGE}",
                                            PAGE.len()
                                        ),
                                        PageReply::Hang => {
                                            release.notified().await;
                                            return;
                                        }
                                    }
                                }
                                Some((ApplicationRequest::Asset, _)) => "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc".to_owned(),
                                None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    .to_owned(),
                            };
                            let _ = stream.write_all(response.as_bytes()).await;
                        });
                    }
                })
            };
            crate::test_support::probe(&address).await?;
            Ok(Self {
                base: format!("http://{address}"),
                pages,
                server,
                release,
            })
        }

        fn stop(self) {
            self.release.notify_waiters();
            self.server.abort();
        }
    }

    fn state_with(directory: &Path, base: String) -> Result<AppState, crate::error::AppError> {
        AppState::new_with_test_source(directory, move |data| {
            Prntsc::new(Arc::clone(data)).map(|source| source.with_test_base(base))
        })
    }

    #[tokio::test]
    async fn three_consecutive_bad_responses_pause_and_refuse_the_next_draw(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let directory = tests::test_state_directory("circuit-pause");
        let fixture = Fixture::start(vec![PageReply::Status("502 Bad Gateway"); 8]).await?;
        let state = state_with(&directory, fixture.base.clone())?;
        let error = random_frame(Source::Prntsc, &state)
            .await
            .err()
            .ok_or("expected the draw to pause")?;
        assert_eq!(error.kind, ErrorKind::SourcePaused);
        assert_eq!(error.message, SOURCE_PAUSE_MESSAGE);
        assert_eq!(
            fixture.pages.load(Ordering::SeqCst),
            3,
            "the draw stops at the third consecutive bad response"
        );
        let refused = random_frame(Source::Prntsc, &state)
            .await
            .err()
            .ok_or("expected a refusal")?;
        assert_eq!(refused.kind, ErrorKind::SourcePaused);
        assert_eq!(fixture.pages.load(Ordering::SeqCst), 3);
        fixture.stop();
        drop(state);
        std::fs::remove_dir_all(&directory)?;
        Ok(())
    }

    #[tokio::test]
    async fn a_good_response_resets_the_consecutive_failure_count(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let directory = tests::test_state_directory("circuit-reset");
        let fixture = Fixture::start(vec![
            PageReply::Status("502 Bad Gateway"),
            PageReply::Status("502 Bad Gateway"),
            PageReply::Good,
            PageReply::Status("502 Bad Gateway"),
            PageReply::Status("502 Bad Gateway"),
            PageReply::Status("502 Bad Gateway"),
        ])
        .await?;
        let state = state_with(&directory, fixture.base.clone())?;
        // Two bad responses, then a good frame: the count starts over.
        let frame = random_frame(Source::Prntsc, &state).await?;
        drop(frame);
        assert_eq!(state.consecutive_source_failures(), 0);
        let before = fixture.pages.load(Ordering::SeqCst);
        let error = random_frame(Source::Prntsc, &state)
            .await
            .err()
            .ok_or("expected the second draw to pause")?;
        assert_eq!(error.kind, ErrorKind::SourcePaused);
        assert_eq!(fixture.pages.load(Ordering::SeqCst) - before, 3);
        fixture.stop();
        drop(state);
        std::fs::remove_dir_all(&directory)?;
        Ok(())
    }

    #[tokio::test]
    async fn forbidden_and_rate_limited_responses_still_abort_without_a_pause(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for status in ["403 Forbidden", "429 Too Many Requests"] {
            let directory = tests::test_state_directory("circuit-abort");
            let fixture = Fixture::start(vec![PageReply::Status(status); 8]).await?;
            let state = state_with(&directory, fixture.base.clone())?;
            let error = random_frame(Source::Prntsc, &state)
                .await
                .err()
                .ok_or("expected an abort")?;
            let expected = if status.starts_with("403") {
                ErrorKind::UpstreamForbidden
            } else {
                ErrorKind::UpstreamRateLimited
            };
            assert_eq!(error.kind, expected);
            assert_eq!(fixture.pages.load(Ordering::SeqCst), 1);
            assert!(state.paused_error().is_none());
            fixture.stop();
            drop(state);
            std::fs::remove_dir_all(&directory)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancel_draw_aborts_the_attempt_without_counting_a_failure(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let directory = tests::test_state_directory("cancel-draw");
        let fixture = Fixture::start(vec![PageReply::Hang]).await?;
        let state = Arc::new(state_with(&directory, fixture.base.clone())?);
        let draw = {
            let state = Arc::clone(&state);
            tokio::spawn(async move { random_frame(Source::Prntsc, &state).await })
        };
        for _ in 0..500 {
            if fixture.pages.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(fixture.pages.load(Ordering::SeqCst), 1);
        state.request_cancel();
        let error = draw.await?.err().ok_or("expected a quiet cancel error")?;
        assert_eq!(error.kind, ErrorKind::InvalidInput);
        assert_eq!(state.consecutive_source_failures(), 0);
        assert!(state.paused_error().is_none());
        fixture.stop();
        drop(state);
        std::fs::remove_dir_all(&directory)?;
        Ok(())
    }

    #[test]
    fn take_storage_notice_reports_one_moved_file_once() -> Result<(), AppError> {
        let _span = notice_span();
        let directory = tests::test_state_directory("storage-notice");
        std::fs::create_dir_all(&directory).map_err(AppError::persistence)?;
        let path = directory.join("notice-store.json");
        std::fs::write(&path, b"{ not json").map_err(AppError::persistence)?;
        let loaded: u64 = persistence::load_json(&path)?;
        assert_eq!(loaded, 0);
        assert!(!path.exists());
        let notice =
            take_storage_notice().ok_or_else(|| AppError::persistence("missing notice"))?;
        assert!(
            notice.file.starts_with("notice-store.json.corrupt-"),
            "unexpected notice name: {}",
            notice.file
        );
        assert_eq!(
            std::fs::read(directory.join(&notice.file)).map_err(AppError::persistence)?,
            b"{ not json".to_vec()
        );
        assert!(take_storage_notice().is_none());
        std::fs::remove_dir_all(&directory).map_err(AppError::persistence)
    }
}

#[cfg(test)]
mod stats_performance_tests {
    use super::*;
    #[test]
    fn stats_join_preserves_first_draw_aliases_and_provider_boundaries() {
        let history: Vec<_> = [
            ("prntsc", "0b"),
            ("prntsc", "b"),
            ("other", "0b"),
            ("other", "b"),
            ("prntsc", "c"),
        ]
        .into_iter()
        .map(|(source, id)| HistoryItem {
            source: source.into(),
            id: id.into(),
            source_page_url: String::new(),
            viewed_at: 999,
        })
        .collect();
        let views: Vec<_> = [
            ("prntsc", "b", 10),
            ("prntsc", "0b", 20),
            ("other", "b", 30),
        ]
        .into_iter()
        .map(|(source, id, at_ms)| FrameView {
            source: source.into(),
            id: id.into(),
            at_ms,
            day: "2026-10-19".into(),
            day_inferred: false,
        })
        .collect();
        assert_eq!(
            draw_view_times(&history, &views),
            vec![Some(10), Some(10), None, Some(30), None]
        );
    }
    #[test]
    #[ignore = "manual stats read benchmark"]
    #[allow(
        clippy::print_stderr,
        reason = "measurement is reported from an ignored test"
    )]
    fn stats_join_timing() {
        let history: Vec<_> = (0..10_000)
            .map(|i| HistoryItem {
                source: "prntsc".into(),
                id: format!("a{i:06}"),
                source_page_url: String::new(),
                viewed_at: 0,
            })
            .collect();
        let views: Vec<_> = history
            .iter()
            .enumerate()
            .map(|(i, x)| FrameView {
                source: x.source.clone(),
                id: x.id.clone(),
                at_ms: i as u64,
                day: "2026-10-19".into(),
                day_inferred: false,
            })
            .collect();
        let start = std::time::Instant::now();
        let times = std::hint::black_box(draw_view_times(&history, &views));
        assert_eq!(times.last(), Some(&Some(9_999)));
        eprintln!("stats 10k history/view join: {:?}", start.elapsed());
    }
}
