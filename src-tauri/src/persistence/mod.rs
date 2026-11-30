mod activity;
pub(crate) mod device;
mod exploration;
mod favorites;
mod history;
mod io;
mod preferences;
pub(crate) mod transaction;
pub use history::FrameView;
pub use preferences::{PreferenceStore, UserPreferences};
pub use transaction::PersistentState;
mod seen;
mod sync_ops;

#[allow(unused_imports, reason = "preserve the persistence module API")]
pub use activity::{activity_day, day_key, ActivityStore, DailyActivitySnapshot};
pub use exploration::{ExplorationOutcome, ExplorationStore};
#[allow(unused_imports, reason = "preserve the persistence module API")]
pub use favorites::{
    CollectionEditorRequest, FavoriteItem, FavoriteStore, FavoriteSyncState, RemoveSavedRequest,
    RemovedSaved, SavedFrameRef, SavedLibrary, SavedUndo,
};
#[allow(unused_imports, reason = "preserve the persistence module API")]
pub use history::{HistoryItem, HistorySnapshot, HistoryStore, HistorySyncState, RemovedFrame};
#[cfg(unix)]
pub(crate) use io::sync_parent;
pub(crate) use io::{load_json, promote_json, save_json, take_corrupt_notice};
pub use seen::SeenStore;

#[cfg(test)]
mod tests;
