//! UI-free executor for [`library_dedupe::MergePlan`].
//!
//! A plan refers to copies by index into the dedupe input; this module binds
//! those indices to database ids, re-reads the affected rows through a
//! [`MergeStore`], and turns the plan into one ordered batch of writes with a
//! matching undo batch. Nothing here opens a database, writes a file or touches
//! GPUI: the store owns all I/O and is expected to apply a batch transactionally.
//! If it cannot, the executor supplies the undo batch on failure so a caller can
//! still restore the pre-merge state.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as StdError;
use std::fmt;
use std::path::Path;

use crate::artwork_bridge::{role_from_name, ArtworkRole};
use crate::artwork_chooser::ArtworkPlan;
use crate::library::LocalMetadata;
use crate::library_db::{ManualMatch, WatchState};
use crate::library_dedupe::MergePlan;

/// One planned copy: the item id plus the facts observed when the plan was made.
/// `path` is the normalized identity key from `DedupeItem::identity_key`; the
/// executor compares both fields against the store before writing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeItemRef {
    pub id: i64,
    pub path: String,
    pub revision: u64,
}

/// Current facts for an item, read from the store at execution time.
#[derive(Debug, Clone, PartialEq)]
pub struct MergeItemState {
    /// Normalized identity key, in the same form as `MergeItemRef::path`.
    pub path: String,
    pub revision: u64,
    /// Whether the copy is hidden (the DB `items.missing` flag).
    pub hidden: bool,
    pub metadata: LocalMetadata,
    pub manual_match: Option<ManualMatch>,
    pub watch: Option<WatchState>,
}

/// Persistence boundary. `&self` matches the DB facade, so an adapter can own
/// the connection with interior mutability.
pub trait MergeStore {
    fn snapshot(&self, item_id: i64) -> std::result::Result<Option<MergeItemState>, String>;
    /// Apply ops in order. Implementations should commit them together; if a
    /// partial application is possible, the caller must be able to pass the
    /// executor's undo batch to the same method to restore the prior state.
    // shortcut: undo is a second batch, so readers can observe an intermediate
    // state if the adapter is not transactional; upgrade with a store-side token.
    fn apply(&self, ops: &[MergeOp]) -> std::result::Result<(), String>;
}

/// One primitive write. No variant performs work in this module.
#[derive(Debug, Clone, PartialEq)]
pub enum MergeOp {
    /// Replace the primary's local metadata with the winning NFO copy's, with
    /// the plan's deduplicated artwork list attached.
    UpdateMetadata {
        item_id: i64,
        metadata: LocalMetadata,
    },
    /// Hide a secondary without deleting it.
    SetHidden {
        item_id: i64,
        hidden: bool,
    },
    /// Store the merged watch state on the primary.
    SetWatch {
        item_id: i64,
        state: WatchState,
    },
    /// Bind one artwork role on the primary (first planned path for the role).
    Artwork {
        item_id: i64,
        plan: ArtworkPlan,
    },
    /// Reassign the user's manual match to the primary.
    SetManualMatch {
        item_id: i64,
        value: ManualMatch,
    },
    /// Undo variants; only emitted in the undo batch.
    ClearWatch {
        item_id: i64,
    },
    ClearArtwork {
        item_id: i64,
        role: ArtworkRole,
    },
    ClearManualMatch {
        item_id: i64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergeBatch {
    pub ops: Vec<MergeOp>,
    /// Inverses of `ops`, in reverse order.
    pub undo: Vec<MergeOp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualMatchOutcome {
    /// The primary already had one; nothing was written.
    Kept,
    /// A secondary's match was moved to the primary by item id.
    Transferred(i64),
    NoMatch,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergeReport {
    pub dry_run: bool,
    pub primary_id: i64,
    pub hidden_ids: Vec<i64>,
    /// Writes performed, or planned for a dry run.
    pub operations: usize,
    pub watch: WatchState,
    pub artwork: Vec<ArtworkPlan>,
    pub manual_match: ManualMatchOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeError {
    InvalidPlan(String),
    MissingItem(i64),
    /// The primary's path or revision no longer matches the plan.
    StalePrimary {
        item_id: i64,
        expected_path: String,
        actual_path: String,
        expected_revision: u64,
        actual_revision: u64,
    },
    /// A secondary changed since the plan, so hiding it is unsafe.
    Conflict {
        item_id: i64,
        expected_revision: u64,
        actual_revision: u64,
        path_changed: bool,
    },
    Store(String),
    RolledBack {
        cause: String,
        failures: Vec<String>,
    },
}

impl fmt::Display for MergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPlan(message) => write!(f, "invalid merge plan: {message}"),
            Self::MissingItem(id) => write!(f, "planned item {id} no longer exists"),
            Self::StalePrimary {
                item_id,
                expected_path,
                actual_path,
                expected_revision,
                actual_revision,
            } => write!(
                f,
                "primary {item_id} changed since planning ({expected_path}@{expected_revision} -> {actual_path}@{actual_revision})"
            ),
            Self::Conflict {
                item_id,
                expected_revision,
                actual_revision,
                path_changed,
            } => write!(
                f,
                "secondary {item_id} changed since planning (rev {expected_revision} -> {actual_revision}, path changed: {path_changed})"
            ),
            Self::Store(message) => write!(f, "merge store failed: {message}"),
            Self::RolledBack { cause, failures } => {
                write!(f, "merge rolled back after {cause}; undo failures: {failures:?}")
            }
        }
    }
}

impl StdError for MergeError {}

type Result<T> = std::result::Result<T, MergeError>;

#[derive(Debug)]
struct Validated {
    /// Plan index -> (item id, current state).
    states: BTreeMap<usize, (i64, MergeItemState)>,
}

/// Validate a plan against current store state, then apply or inspect its batch.
pub struct MergeExecutor<'a, S: MergeStore> {
    plan: &'a MergePlan,
    items: &'a [MergeItemRef],
    store: &'a S,
}

impl<'a, S: MergeStore> MergeExecutor<'a, S> {
    pub fn new(plan: &'a MergePlan, items: &'a [MergeItemRef], store: &'a S) -> Self {
        Self { plan, items, store }
    }

    /// Re-read the plan's rows. Passes when the plan is still applicable.
    pub fn validate(&self) -> Result<()> {
        self.validated().map(|_| ())
    }

    /// Validate, build the batch, and describe it without any writes.
    pub fn dry_run(&self) -> Result<MergeReport> {
        let (batch, validated) = self.prepare()?;
        Ok(self.report(&batch, &validated, true))
    }

    /// Validate and apply the batch. A failed write triggers the undo batch;
    /// a later call retries from fresh store state, so transient failures can
    /// be retried with the same plan while stale plans must be regenerated.
    pub fn execute(&self) -> Result<MergeReport> {
        let (batch, validated) = self.prepare()?;
        if let Err(cause) = self.store.apply(&batch.ops) {
            let failures = match self.store.apply(&batch.undo) {
                Ok(()) => Vec::new(),
                Err(error) => vec![error],
            };
            return Err(MergeError::RolledBack { cause, failures });
        }
        Ok(self.report(&batch, &validated, false))
    }

    /// Retry after a failed or interrupted attempt, re-reading store state.
    pub fn retry(&self) -> Result<MergeReport> {
        self.execute()
    }

    fn prepare(&self) -> Result<(MergeBatch, Validated)> {
        let validated = self.validated()?;
        let batch = self.batch(&validated);
        Ok((batch, validated))
    }

    fn validated(&self) -> Result<Validated> {
        let plan = self.plan;
        let items = self.items;
        if plan.primary >= items.len() || plan.secondary.is_empty() {
            return Err(MergeError::InvalidPlan(
                "need a primary, at least one secondary and matching item refs".into(),
            ));
        }
        let selected: Vec<usize> = std::iter::once(plan.primary)
            .chain(plan.secondary.iter().copied())
            .collect();
        if selected.iter().any(|index| *index >= items.len())
            || selected.iter().collect::<BTreeSet<_>>().len() != selected.len()
        {
            return Err(MergeError::InvalidPlan(
                "duplicate or out-of-range selection".into(),
            ));
        }
        if plan
            .nfo_source
            .is_some_and(|index| !selected.contains(&index))
        {
            return Err(MergeError::InvalidPlan(
                "NFO source is not in the selection".into(),
            ));
        }
        let hidden: BTreeSet<&str> = plan.hidden.iter().map(String::as_str).collect();
        let expected: BTreeSet<&str> = plan
            .secondary
            .iter()
            .map(|index| items[*index].path.as_str())
            .collect();
        if hidden != expected {
            return Err(MergeError::InvalidPlan(
                "hidden keys do not match the secondary paths".into(),
            ));
        }
        if selected
            .iter()
            .map(|index| items[*index].id)
            .collect::<BTreeSet<_>>()
            .len()
            != selected.len()
        {
            return Err(MergeError::InvalidPlan(
                "selection maps two indices to one item id".into(),
            ));
        }

        let mut states = BTreeMap::new();
        for &index in &selected {
            let item = &items[index];
            let Some(state) = self.store.snapshot(item.id).map_err(MergeError::Store)? else {
                return Err(MergeError::MissingItem(item.id));
            };
            let path_changed = state.path != item.path;
            let revision_changed = state.revision != item.revision;
            if index == plan.primary {
                if path_changed || revision_changed {
                    return Err(MergeError::StalePrimary {
                        item_id: item.id,
                        expected_path: item.path.clone(),
                        actual_path: state.path,
                        expected_revision: item.revision,
                        actual_revision: state.revision,
                    });
                }
            } else if path_changed || revision_changed {
                return Err(MergeError::Conflict {
                    item_id: item.id,
                    expected_revision: item.revision,
                    actual_revision: state.revision,
                    path_changed,
                });
            }
            states.insert(index, (item.id, state));
        }
        Ok(Validated { states })
    }

    fn batch(&self, validated: &Validated) -> MergeBatch {
        let plan = self.plan;
        let (primary_id, primary_state) = &validated.states[&plan.primary];
        let primary_id = *primary_id;
        let winner = plan.nfo_source.unwrap_or(plan.primary);
        let mut metadata = validated.states[&winner].1.metadata.clone();
        metadata.artwork = plan.artwork.clone();

        let mut ops = Vec::new();
        let mut undo = Vec::new();
        let mut push = |op: MergeOp, inverse: MergeOp| {
            undo.push(inverse);
            ops.push(op);
        };

        push(
            MergeOp::UpdateMetadata {
                item_id: primary_id,
                metadata,
            },
            MergeOp::UpdateMetadata {
                item_id: primary_id,
                metadata: primary_state.metadata.clone(),
            },
        );

        let watch = plan.watch.to_db_state();
        let inverse_watch = match &primary_state.watch {
            Some(previous) => MergeOp::SetWatch {
                item_id: primary_id,
                state: previous.clone(),
            },
            None => MergeOp::ClearWatch {
                item_id: primary_id,
            },
        };
        push(
            MergeOp::SetWatch {
                item_id: primary_id,
                state: watch,
            },
            inverse_watch,
        );

        let previous_art: BTreeMap<&str, &Path> = primary_state
            .metadata
            .artwork
            .iter()
            .map(|path| (role_from_name(path).as_str(), path.as_path()))
            .collect();
        let mut seen = BTreeSet::new();
        for path in &plan.artwork {
            let role = role_from_name(path);
            if !crate::artwork_scan::is_image(path) || !seen.insert(role.as_str()) {
                continue;
            }
            let plan = ArtworkPlan::SetLocalArtwork {
                role,
                path: path.clone(),
            };
            let inverse = match previous_art.get(role.as_str()) {
                Some(previous) => MergeOp::Artwork {
                    item_id: primary_id,
                    plan: ArtworkPlan::SetLocalArtwork {
                        role,
                        path: (*previous).to_path_buf(),
                    },
                },
                None => MergeOp::ClearArtwork {
                    item_id: primary_id,
                    role,
                },
            };
            push(
                MergeOp::Artwork {
                    item_id: primary_id,
                    plan,
                },
                inverse,
            );
        }

        let previous_match = &primary_state.manual_match;
        if previous_match.is_none() {
            if let Some(source) = plan.secondary.iter().find_map(|index| {
                validated.states[index]
                    .1
                    .manual_match
                    .as_ref()
                    .map(|value| (*index, value.clone()))
            }) {
                push(
                    MergeOp::SetManualMatch {
                        item_id: primary_id,
                        value: source.1,
                    },
                    MergeOp::ClearManualMatch {
                        item_id: primary_id,
                    },
                );
            }
        }

        for index in &plan.secondary {
            let (id, state) = &validated.states[index];
            if state.hidden {
                continue;
            }
            push(
                MergeOp::SetHidden {
                    item_id: *id,
                    hidden: true,
                },
                MergeOp::SetHidden {
                    item_id: *id,
                    hidden: false,
                },
            );
        }

        undo.reverse();
        MergeBatch { ops, undo }
    }

    fn report(&self, batch: &MergeBatch, validated: &Validated, dry_run: bool) -> MergeReport {
        let plan = self.plan;
        let primary_id = self.items[plan.primary].id;
        let manual_match = if validated.states[&plan.primary].1.manual_match.is_some() {
            ManualMatchOutcome::Kept
        } else {
            plan.secondary
                .iter()
                .find(|index| validated.states[index].1.manual_match.is_some())
                .map(|index| ManualMatchOutcome::Transferred(self.items[*index].id))
                .unwrap_or(ManualMatchOutcome::NoMatch)
        };
        let artwork = batch
            .ops
            .iter()
            .filter_map(|op| match op {
                MergeOp::Artwork { plan, .. } => Some(plan.clone()),
                _ => None,
            })
            .collect();
        MergeReport {
            dry_run,
            primary_id,
            hidden_ids: plan
                .secondary
                .iter()
                .map(|index| self.items[*index].id)
                .collect(),
            operations: batch.ops.len(),
            watch: plan.watch.to_db_state(),
            artwork,
            manual_match,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::artwork_bridge::role_from_name;
    use crate::library::{LocalMetadata, MediaKind};
    use crate::library_dedupe::{plan_merge, DedupeWatch, SourceInfo};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[derive(Debug, Default)]
    struct FakeState {
        items: BTreeMap<i64, MergeItemState>,
        batches: Vec<Vec<MergeOp>>,
        applied_ops: usize,
        fail_at: Option<usize>,
        failed: bool,
    }

    #[derive(Debug, Default)]
    struct FakeStore(RefCell<FakeState>);

    impl FakeStore {
        fn insert(&self, id: i64, state: MergeItemState) {
            self.0.borrow_mut().items.insert(id, state);
        }

        fn state(&self, id: i64) -> MergeItemState {
            self.0.borrow().items[&id].clone()
        }

        fn states(&self) -> BTreeMap<i64, MergeItemState> {
            self.0.borrow().items.clone()
        }

        fn batches(&self) -> Vec<Vec<MergeOp>> {
            self.0.borrow().batches.clone()
        }

        fn fail_at(&self, index: usize) {
            let mut state = self.0.borrow_mut();
            state.fail_at = Some(index);
            state.failed = false;
        }

        fn clear_failure(&self) {
            let mut state = self.0.borrow_mut();
            state.fail_at = None;
            state.failed = false;
        }

        fn mutate(&self, id: i64, change: impl FnOnce(&mut MergeItemState)) {
            change(self.0.borrow_mut().items.get_mut(&id).unwrap());
        }
    }

    fn apply_op(items: &mut BTreeMap<i64, MergeItemState>, op: &MergeOp) {
        match op {
            MergeOp::UpdateMetadata { item_id, metadata } => {
                items.get_mut(item_id).unwrap().metadata = metadata.clone();
            }
            MergeOp::SetHidden { item_id, hidden } => {
                items.get_mut(item_id).unwrap().hidden = *hidden;
            }
            MergeOp::SetWatch { item_id, state } => {
                items.get_mut(item_id).unwrap().watch = Some(state.clone());
            }
            MergeOp::ClearWatch { item_id } => {
                items.get_mut(item_id).unwrap().watch = None;
            }
            MergeOp::Artwork { item_id, plan } => {
                if let ArtworkPlan::SetLocalArtwork { role, path } = plan {
                    let item = items.get_mut(item_id).unwrap();
                    item.metadata
                        .artwork
                        .retain(|existing| role_from_name(existing) != *role);
                    item.metadata.artwork.push(path.clone());
                }
            }
            MergeOp::ClearArtwork { item_id, role } => {
                items
                    .get_mut(item_id)
                    .unwrap()
                    .metadata
                    .artwork
                    .retain(|existing| role_from_name(existing) != *role);
            }
            MergeOp::SetManualMatch { item_id, value } => {
                items.get_mut(item_id).unwrap().manual_match = Some(value.clone());
            }
            MergeOp::ClearManualMatch { item_id } => {
                items.get_mut(item_id).unwrap().manual_match = None;
            }
        }
    }

    impl MergeStore for FakeStore {
        fn snapshot(&self, item_id: i64) -> std::result::Result<Option<MergeItemState>, String> {
            Ok(self.0.borrow().items.get(&item_id).cloned())
        }

        fn apply(&self, ops: &[MergeOp]) -> std::result::Result<(), String> {
            let mut state = self.0.borrow_mut();
            for op in ops {
                let index = state.applied_ops;
                state.applied_ops += 1;
                if state.fail_at == Some(index) && !state.failed {
                    state.failed = true;
                    return Err("injected store failure".into());
                }
                apply_op(&mut state.items, op);
            }
            state.batches.push(ops.to_vec());
            Ok(())
        }
    }

    fn watch(position: f64, duration: f64, speed: f64, completed: bool, last: i64) -> DedupeWatch {
        DedupeWatch {
            position_seconds: position,
            duration_seconds: Some(duration),
            playback_speed: speed,
            completed,
            last_played_at: last,
        }
    }

    fn db_watch(value: &DedupeWatch) -> WatchState {
        WatchState {
            position_seconds: value.position_seconds,
            duration_seconds: value.duration_seconds,
            playback_speed: value.playback_speed,
            completed: value.completed,
            last_played_at: value.last_played_at,
        }
    }

    fn match_value() -> ManualMatch {
        ManualMatch {
            kind: "movie".into(),
            provider: "tmdb".into(),
            provider_id: "603".into(),
            confidence: 100,
            revision: 1,
        }
    }

    fn fixture() -> (MergePlan, Vec<MergeItemRef>, FakeStore) {
        let watches = [
            watch(100.0, 6000.0, 1.0, false, 1),
            watch(3000.0, 7000.0, 1.25, true, 5),
            watch(2000.0, 6000.0, 1.5, false, 50),
        ];
        let artwork = [
            vec![
                PathBuf::from("C:/lib/poster.jpg"),
                PathBuf::from("C:/lib/readme.txt"),
            ],
            vec![
                PathBuf::from("C:/lib/fanart.jpg"),
                PathBuf::from("C:/lib/thumb.jpg"),
            ],
            vec![PathBuf::from("C:/lib/primary-poster.jpg")],
        ];
        let items: Vec<_> = (0..3)
            .map(|index| crate::library_dedupe::DedupeItem {
                path: PathBuf::from(format!("C:/lib/item-{index}.mkv")),
                kind: MediaKind::Movie,
                title: Some("Movie".into()),
                show_title: None,
                year: Some(2000),
                season: None,
                episode: None,
                runtime_secs: Some(6000),
                size_bytes: None,
                provider_ids: Vec::new(),
                has_nfo: index == 0,
                artwork: artwork[index].clone(),
                watch: watches[index].clone(),
                created_at: 1,
                source: SourceInfo::default(),
            })
            .collect();
        let plan = plan_merge(&items, &[0, 1, 2]).unwrap();
        let refs: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(index, item)| MergeItemRef {
                id: 100 + index as i64,
                path: item.identity_key(),
                revision: 1,
            })
            .collect();
        let store = FakeStore::default();
        for (index, item) in refs.iter().enumerate() {
            store.insert(
                item.id,
                MergeItemState {
                    path: item.path.clone(),
                    revision: item.revision,
                    hidden: false,
                    metadata: LocalMetadata {
                        title: Some(format!("title-{index}")),
                        artwork: artwork[index].clone(),
                        ..Default::default()
                    },
                    manual_match: None,
                    watch: Some(db_watch(&watches[index])),
                },
            );
        }
        (plan, refs, store)
    }

    #[test]
    fn happy_path_writes_one_batch_covering_every_part_of_the_plan() {
        let (plan, refs, store) = fixture();
        let primary = refs[plan.primary].id;
        let secondary = refs[plan.secondary[0]].id;
        store.mutate(secondary, |state| state.manual_match = Some(match_value()));

        let report = MergeExecutor::new(&plan, &refs, &store).execute().unwrap();

        assert!(!report.dry_run);
        assert_eq!(report.primary_id, primary);
        assert_eq!(
            report.hidden_ids,
            plan.secondary
                .iter()
                .map(|i| refs[*i].id)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            report.manual_match,
            ManualMatchOutcome::Transferred(secondary)
        );
        assert_eq!(report.operations, 8);
        assert_eq!(store.batches().len(), 1);

        let ops = &store.batches()[0];
        assert_eq!(
            ops[0],
            MergeOp::UpdateMetadata {
                item_id: primary,
                metadata: LocalMetadata {
                    title: Some("title-0".into()), // the NFO winner, not the primary
                    artwork: plan.artwork.clone(),
                    ..Default::default()
                },
            }
        );
        assert!(ops.iter().any(|op| matches!(
            op,
            MergeOp::SetHidden { item_id, hidden: true } if *item_id == secondary
        )));
        assert!(store.state(secondary).hidden);
        assert_eq!(store.state(primary).manual_match, Some(match_value()));
    }

    #[test]
    fn stale_primary_is_rejected_without_writes() {
        let (plan, refs, store) = fixture();
        let primary = refs[plan.primary].id;
        store.mutate(primary, |state| state.revision = 2);
        let executor = MergeExecutor::new(&plan, &refs, &store);

        assert_eq!(
            executor.validate(),
            Err(MergeError::StalePrimary {
                item_id: primary,
                expected_path: refs[plan.primary].path.clone(),
                actual_path: refs[plan.primary].path.clone(),
                expected_revision: 1,
                actual_revision: 2,
            })
        );
        assert!(executor.execute().is_err());

        store.mutate(primary, |state| {
            state.revision = 1;
            state.path = "c:/moved.mkv".into();
        });
        assert!(matches!(
            executor.execute(),
            Err(MergeError::StalePrimary { .. })
        ));
        assert!(store.batches().is_empty());
    }

    #[test]
    fn changed_secondary_is_a_conflict() {
        let (plan, refs, store) = fixture();
        let secondary = refs[plan.secondary[0]].id;
        let executor = MergeExecutor::new(&plan, &refs, &store);

        store.mutate(secondary, |state| state.revision = 2);
        assert_eq!(
            executor.validate(),
            Err(MergeError::Conflict {
                item_id: secondary,
                expected_revision: 1,
                actual_revision: 2,
                path_changed: false,
            })
        );

        store.mutate(secondary, |state| {
            state.revision = 1;
            state.path = "c:/moved.mkv".into();
        });
        assert_eq!(
            executor.validate(),
            Err(MergeError::Conflict {
                item_id: secondary,
                expected_revision: 1,
                actual_revision: 1,
                path_changed: true,
            })
        );
        assert!(store.batches().is_empty());
    }

    #[test]
    fn failed_write_is_rolled_back_and_can_be_retried() {
        let (plan, refs, store) = fixture();
        let before = store.states();
        let executor = MergeExecutor::new(&plan, &refs, &store);
        store.fail_at(2);

        let error = executor.execute().unwrap_err();
        assert_eq!(
            error,
            MergeError::RolledBack {
                cause: "injected store failure".into(),
                failures: Vec::new(),
            }
        );
        assert_eq!(store.states(), before);
        let batches = store.batches();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 7);
        assert!(matches!(
            batches[0].first(),
            Some(MergeOp::SetHidden { hidden: false, .. })
        ));

        store.clear_failure();
        assert!(executor.retry().unwrap().operations > 0);
        assert_eq!(store.batches().len(), 2);
        assert_ne!(store.states(), before);
    }

    #[test]
    fn watch_union_is_written_to_the_primary() {
        let (plan, refs, store) = fixture();
        let report = MergeExecutor::new(&plan, &refs, &store).dry_run().unwrap();

        assert_eq!(
            report.watch,
            WatchState {
                position_seconds: 3000.0,
                duration_seconds: Some(7000.0),
                playback_speed: 1.25,
                completed: true,
                last_played_at: 50,
            }
        );
        assert!(store.batches().is_empty());
    }

    #[test]
    fn artwork_choice_binds_each_role_once_and_skips_non_images() {
        let (plan, refs, store) = fixture();
        let report = MergeExecutor::new(&plan, &refs, &store).dry_run().unwrap();

        assert_eq!(
            report.artwork,
            vec![
                ArtworkPlan::SetLocalArtwork {
                    role: ArtworkRole::Fanart,
                    path: PathBuf::from("C:/lib/fanart.jpg"),
                },
                ArtworkPlan::SetLocalArtwork {
                    role: ArtworkRole::Thumb,
                    path: PathBuf::from("C:/lib/thumb.jpg"),
                },
                ArtworkPlan::SetLocalArtwork {
                    role: ArtworkRole::Poster,
                    path: PathBuf::from("C:/lib/primary-poster.jpg"),
                },
            ]
        );
        assert!(!report.artwork.iter().any(|plan| matches!(
            plan,
            ArtworkPlan::SetLocalArtwork { path, .. }
                if path.extension().and_then(|value| value.to_str()) == Some("txt")
        )));
    }

    #[test]
    fn existing_primary_manual_match_is_kept_untouched() {
        let (plan, refs, store) = fixture();
        let primary = refs[plan.primary].id;
        store.mutate(primary, |state| state.manual_match = Some(match_value()));

        let report = MergeExecutor::new(&plan, &refs, &store).execute().unwrap();
        assert_eq!(report.manual_match, ManualMatchOutcome::Kept);
        assert_eq!(store.state(primary).manual_match, Some(match_value()));
        assert!(!store.batches()[0].iter().any(|op| matches!(
            op,
            MergeOp::SetManualMatch { .. } | MergeOp::ClearManualMatch { .. }
        )));
    }

    #[test]
    fn dry_run_reports_the_batch_without_writing() {
        let (plan, refs, store) = fixture();
        let before = store.states();
        let report = MergeExecutor::new(&plan, &refs, &store).dry_run().unwrap();

        assert!(report.dry_run);
        assert_eq!(report.operations, 7);
        assert!(store.batches().is_empty());
        assert_eq!(store.states(), before);
    }

    #[test]
    fn structurally_broken_plans_are_rejected() {
        let (mut plan, refs, store) = fixture();
        plan.primary = 99;
        assert_eq!(
            MergeExecutor::new(&plan, &refs, &store).validate(),
            Err(MergeError::InvalidPlan(
                "need a primary, at least one secondary and matching item refs".into()
            ))
        );

        let (mut plan, refs, store) = fixture();
        plan.hidden.clear();
        assert!(matches!(
            MergeExecutor::new(&plan, &refs, &store).validate(),
            Err(MergeError::InvalidPlan(_))
        ));

        let (mut plan, refs, store) = fixture();
        plan.nfo_source = Some(99);
        assert!(matches!(
            MergeExecutor::new(&plan, &refs, &store).validate(),
            Err(MergeError::InvalidPlan(_))
        ));

        let (plan, refs, store) = fixture();
        let mut duplicate = refs.clone();
        duplicate[2].id = duplicate[0].id;
        assert!(matches!(
            MergeExecutor::new(&plan, &duplicate, &store).validate(),
            Err(MergeError::InvalidPlan(_))
        ));
    }

    #[test]
    fn missing_row_is_reported_instead_of_writing() {
        let (plan, refs, store) = fixture();
        let id = refs[plan.secondary[0]].id;
        store.0.borrow_mut().items.remove(&id);
        assert_eq!(
            MergeExecutor::new(&plan, &refs, &store).validate(),
            Err(MergeError::MissingItem(id))
        );
        assert!(store.batches().is_empty());
    }
}
