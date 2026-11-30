use super::*;

#[test]
fn replacing_synchronized_state_drops_the_seen_log_and_survives_restart() -> Result<(), AppError> {
    let directory = test_directory("replace-seen-log");
    let state = PersistentState::new(&directory)?;
    // A pre-join local view lives only in the append log.
    state.seen.insert(41)?;
    state.seen.merge([40])?;
    let target = snapshot::SyncSnapshot {
        seen: vec![1, 2],
        ..snapshot::SyncSnapshot::default()
    };
    let generation = state.generation();
    state.replace_synchronized(&target)?;
    assert_ne!(state.generation(), generation);
    assert_eq!(state.snapshot()?.0.seen, vec![1, 2]);
    drop(state);
    let reopened = PersistentState::new(&directory)?;
    assert_eq!(reopened.snapshot()?.0.seen, vec![1, 2]);
    assert!(!reopened.seen.contains(41));
    // Replacing with the state already held is a no-op for every store generation.
    let generation = reopened.generation();
    reopened.replace_synchronized(&reopened.snapshot()?.0)?;
    assert_eq!(reopened.generation(), generation);
    fs::remove_dir_all(directory).map_err(AppError::persistence)
}

#[test]
fn restore_receipt_survives_restart_and_preserves_subsequent_collection_edits(
) -> Result<(), AppError> {
    let directory = test_directory("restore-receipt");
    let state = PersistentState::new(&directory)?;
    state.favorites.create_collection("Restored")?;
    let target = state.snapshot()?.0;
    state.replace_synchronized_once(&target, Some([42; 16]))?;
    state.favorites.create_collection("After Restore")?;
    let expected = state.snapshot()?.0;
    drop(state);
    let reopened = PersistentState::new(&directory)?;
    let generation = reopened.generation();
    reopened.replace_synchronized_once(&target, Some([42; 16]))?;
    assert_eq!(reopened.snapshot()?.0, expected);
    assert_eq!(reopened.generation(), generation);
    // A different Restore remains authoritative and replaces all represented domains.
    reopened.replace_synchronized_once(&target, Some([43; 16]))?;
    assert_eq!(reopened.snapshot()?.0, target);
    fs::remove_dir_all(directory).map_err(AppError::persistence)
}

fn restore_snapshots(directory: &std::path::Path) -> Result<Vec<(u128, String)>, AppError> {
    let mut names: Vec<(u128, String)> = fs::read_dir(directory)
        .map_err(AppError::persistence)?
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let stamp = name
                .strip_prefix("restore-snapshot-")?
                .strip_suffix(".json")?
                .parse::<u128>()
                .ok()?;
            Some((stamp, name))
        })
        .collect();
    names.sort_unstable();
    Ok(names)
}

#[test]
fn restore_writes_pre_restore_snapshots_and_keeps_the_newest_three() -> Result<(), AppError> {
    let directory = test_directory("restore-snapshots");
    let state = PersistentState::new(&directory)?;
    for seen in 0..4u64 {
        state.replace_synchronized(&snapshot::SyncSnapshot {
            seen: vec![seen],
            ..snapshot::SyncSnapshot::default()
        })?;
    }
    let snapshots = restore_snapshots(&directory)?;
    assert_eq!(
        snapshots.len(),
        3,
        "only the newest three snapshots survive"
    );
    // Newest snapshot predates the last Restore.
    let newest: snapshot::SyncSnapshot = serde_json::from_slice(
        &fs::read(
            directory.join(
                &snapshots
                    .last()
                    .ok_or_else(|| AppError::persistence("expected a snapshot"))?
                    .1,
            ),
        )
        .map_err(AppError::persistence)?,
    )
    .map_err(AppError::persistence)?;
    assert_eq!(newest.seen, vec![2]);
    fs::remove_dir_all(directory).map_err(AppError::persistence)
}

#[test]
fn failed_restore_leaves_the_newest_snapshot_intact() -> Result<(), AppError> {
    let directory = test_directory("restore-snapshot-failure");
    let state = PersistentState::new(&directory)?;
    state.replace_synchronized(&snapshot::SyncSnapshot {
        seen: vec![7],
        ..snapshot::SyncSnapshot::default()
    })?;
    let snapshots = restore_snapshots(&directory)?;
    assert_eq!(snapshots.len(), 1);
    // An unsorted target fails validation before a new snapshot is written.
    let invalid = snapshot::SyncSnapshot {
        seen: vec![2, 1],
        ..snapshot::SyncSnapshot::default()
    };
    assert!(state.replace_synchronized(&invalid).is_err());
    assert_eq!(
        restore_snapshots(&directory)?,
        snapshots,
        "the existing snapshot is untouched by the failed Restore"
    );
    fs::remove_dir_all(directory).map_err(AppError::persistence)
}
