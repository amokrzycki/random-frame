use super::*;

#[test]
fn activity_backup_is_not_replaced_with_empty_state_on_another_platform() -> Result<(), AppError> {
    for torn_temporary in [false, true] {
        let directory = test_directory("activity-cross-platform-backup");
        fs::create_dir_all(&directory).map_err(AppError::persistence)?;
        let store = ActivityStore::new(&directory)?;
        for day in ["2026-09-19", "2026-09-20"] {
            store.record(ExplorationOutcome::Viewed, day)?;
            store.record(ExplorationOutcome::Rejected, day)?;
        }
        let operations = store.sync_state().0;
        assert_eq!(store.viewed_total(), 2);
        drop(store);
        // The Windows atomic replacement protocol can leave this durable file.
        // Opening that profile on Linux must also recover it.
        fs::rename(
            directory.join("activity-v2.json"),
            directory.join("activity-v2.json.bak"),
        )
        .map_err(AppError::persistence)?;
        if torn_temporary {
            fs::write(directory.join("activity-v2.json.tmp"), b"{\"version\":")
                .map_err(AppError::persistence)?;
        }
        let recovered = ActivityStore::new(&directory)?;
        assert_eq!(recovered.viewed_total(), 2);
        assert!(
            recovered.sync_state().0 == operations,
            "recovery must retain the recorded operations"
        );
        drop(recovered);
        let restarted = ActivityStore::new(&directory)?;
        assert_eq!(restarted.viewed_total(), 2);
        assert_eq!(restarted.sync_state().0, operations);
        // Another device can already hold the same operations. Merging them again
        // is a union of the same operations, not a double count.
        restarted.merge_sync_state(operations, Vec::new())?;
        assert_eq!(restarted.viewed_total(), 2);
        fs::remove_dir_all(directory).map_err(AppError::persistence)?;
    }
    Ok(())
}

#[test]
fn cleared_activity_backup_preserves_tombstones() -> Result<(), AppError> {
    let directory = test_directory("activity-cleared-backup");
    fs::create_dir_all(&directory).map_err(AppError::persistence)?;
    let store = ActivityStore::new(&directory)?;
    store.record(ExplorationOutcome::Viewed, "2026-09-19")?;
    store.clear()?;
    let removed = store.sync_state().1;
    assert_eq!(removed.len(), 1);
    drop(store);
    fs::rename(
        directory.join("activity-v2.json"),
        directory.join("activity-v2.json.bak"),
    )
    .map_err(AppError::persistence)?;
    let recovered = ActivityStore::new(&directory)?;
    assert_eq!(recovered.viewed_total(), 0);
    assert!(
        recovered.sync_state().1 == removed,
        "clear must survive backup recovery"
    );
    fs::remove_dir_all(directory).map_err(AppError::persistence)
}

#[test]
fn corrupt_committed_backup_fails_closed_instead_of_exporting_empty_activity(
) -> Result<(), AppError> {
    let directory = test_directory("activity-corrupt-backup");
    fs::create_dir_all(&directory).map_err(AppError::persistence)?;
    fs::write(directory.join("activity-v2.json.bak"), b"{\"version\":")
        .map_err(AppError::persistence)?;
    assert!(ActivityStore::new(&directory).is_err());
    assert!(!directory.join("activity-v2.json").exists());
    fs::remove_dir_all(directory).map_err(AppError::persistence)
}

fn moved_file(directory: &std::path::Path, prefix: &str) -> Result<String, AppError> {
    for entry in fs::read_dir(directory).map_err(AppError::persistence)? {
        let name = entry
            .map_err(AppError::persistence)?
            .file_name()
            .to_string_lossy()
            .into_owned();
        if name.starts_with(prefix) {
            return Ok(name);
        }
    }
    Err(AppError::persistence("moved file not found"))
}

#[test]
fn corrupt_store_is_renamed_and_defaults_are_returned() -> Result<(), AppError> {
    let _span = crate::test_support::notice_span();
    let directory = test_directory("corrupt-store-rename");
    fs::create_dir_all(&directory).map_err(AppError::persistence)?;
    let bytes = b"{\"version\":";
    fs::write(directory.join("history-v3.json"), bytes).map_err(AppError::persistence)?;
    let store = HistoryStore::new(&directory)?;
    assert_eq!(store.snapshot().history, Vec::new());
    let moved = moved_file(&directory, "history-v3.json.corrupt-")?;
    assert_eq!(
        fs::read(directory.join(&moved)).map_err(AppError::persistence)?,
        bytes.to_vec(),
        "the damaged bytes are kept under the moved name"
    );
    assert_eq!(take_corrupt_notice().as_deref(), Some(moved.as_str()));
    fs::remove_dir_all(directory).map_err(AppError::persistence)
}

#[test]
fn corrupt_journal_is_renamed_and_startup_continues() -> Result<(), AppError> {
    let _span = crate::test_support::notice_span();
    let directory = test_directory("corrupt-journal-rename");
    let state = PersistentState::new(&directory)?;
    state.record_check(1, ExplorationOutcome::Viewed)?;
    drop(state);
    let journal = directory.join("state-transaction.json");
    assert!(journal.exists());
    let bytes = b"{\"version\":";
    fs::write(&journal, bytes).map_err(AppError::persistence)?;
    let state = PersistentState::new(&directory)?;
    assert_eq!(
        state.explored.count(),
        1,
        "committed stores survive a damaged journal"
    );
    assert!(!journal.exists());
    let moved = moved_file(&directory, "state-transaction.json.corrupt-")?;
    assert_eq!(
        fs::read(directory.join(&moved)).map_err(AppError::persistence)?,
        bytes.to_vec()
    );
    assert_eq!(take_corrupt_notice().as_deref(), Some(moved.as_str()));
    drop(state);
    fs::remove_dir_all(directory).map_err(AppError::persistence)
}
