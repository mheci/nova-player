//! UI-free adapter binding [`MergeStore`] to [`LibraryDb`].
//!
//! Schema v4 has no item revision column, so the revision in a snapshot is a
//! fingerprint of the row and the side tables a merge can change. That makes a
//! plan stale as soon as any of its observed facts change, even within the same
//! second. `apply` validates that every referenced item still exists, then runs
//! all ops on one connection transaction: a failure rolls the whole batch back.
//!
//! The public `execute`-based DB methods (`set_item_missing`, `save_watch_state`,
//! `save_manual_match`, `clear_manual_match`) join the open transaction; methods
//! that open their own transaction (`save_provider_metadata`) cannot, so their
//! writes are mirrored on the transaction directly. NFO-only metadata has no
//! local table, so it is stored as a synthetic inactive-by-age `local` provider
//! snapshot; artwork and provider ids stay in their normalized tables.
//!
//! No GPUI, no file I/O and no network access.

use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeSet;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{params, OptionalExtension, Transaction};

use crate::artwork_chooser::ArtworkPlan;
use crate::library::LocalMetadata;
use crate::library_db::{self, LibraryDb};
use crate::library_merge_executor::{MergeItemState, MergeOp, MergeStore};
use crate::player::path_key;

const LOCAL_PROVIDER: &str = "local";
const MAX_PROVIDER_BYTES: usize = 32;
const MAX_ID_BYTES: usize = 64;
const MAX_TEXT_BYTES: usize = 4096;
const MAX_PATH_BYTES: usize = 1024;
const MAX_GENRES: usize = 32;
const MAX_GENRE_BYTES: usize = 64;

#[derive(Debug)]
enum Error {
    Sql(rusqlite::Error),
    Db(library_db::Error),
    Message(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(error) => error.fmt(f),
            Self::Db(error) => error.fmt(f),
            Self::Message(message) => f.write_str(message),
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

impl From<library_db::Error> for Error {
    fn from(error: library_db::Error) -> Self {
        Self::Db(error)
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self::Message(message.to_owned())
    }
}

type Result<T> = std::result::Result<T, Error>;
type LocalSnapshot = (
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<i64>,
    String,
);

/// Production [`MergeStore`]. The connection is shared with the rest of the
/// library host through a mutex, as in `CollectionDbAdapter`.
pub struct MergeDbAdapter {
    db: Arc<Mutex<LibraryDb>>,
}

impl MergeDbAdapter {
    pub fn new(db: Arc<Mutex<LibraryDb>>) -> Self {
        Self { db }
    }

    fn lock(&self) -> MutexGuard<'_, LibraryDb> {
        self.db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl MergeStore for MergeDbAdapter {
    fn snapshot(&self, item_id: i64) -> std::result::Result<Option<MergeItemState>, String> {
        let db = self.lock();
        let tx = db
            .connection()
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        let mut state = load_snapshot(&tx, &db, item_id).map_err(|error| error.to_string())?;
        if let Some(state) = &mut state {
            state.revision = revision(state);
        }
        Ok(state)
    }

    fn apply(&self, ops: &[MergeOp]) -> std::result::Result<(), String> {
        let db = self.lock();
        let tx = db
            .connection()
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        let apply = (|| -> Result<()> {
            let ids: BTreeSet<i64> = ops.iter().map(op_item_id).collect();
            for id in ids {
                if !item_exists(&tx, id)? {
                    return Err(format!("item {id} no longer exists").into());
                }
            }
            for op in ops {
                apply_op(&tx, &db, op)?;
            }
            Ok(())
        })();
        apply.map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
    }
}

fn op_item_id(op: &MergeOp) -> i64 {
    match op {
        MergeOp::UpdateMetadata { item_id, .. }
        | MergeOp::SetHidden { item_id, .. }
        | MergeOp::SetWatch { item_id, .. }
        | MergeOp::Artwork { item_id, .. }
        | MergeOp::SetManualMatch { item_id, .. }
        | MergeOp::ClearWatch { item_id }
        | MergeOp::ClearArtwork { item_id, .. }
        | MergeOp::ClearManualMatch { item_id } => *item_id,
    }
}

fn item_exists(tx: &Transaction<'_>, item_id: i64) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
        params![item_id],
        |row| row.get::<_, bool>(0),
    )?)
}

fn apply_op(tx: &Transaction<'_>, db: &LibraryDb, op: &MergeOp) -> Result<()> {
    match op {
        MergeOp::SetHidden { item_id, hidden } => {
            db.set_item_missing(*item_id, *hidden)?;
        }
        MergeOp::SetWatch { item_id, state } => {
            db.save_watch_state(*item_id, state)?;
        }
        MergeOp::ClearWatch { item_id } => {
            tx.execute(
                "DELETE FROM watch_state WHERE item_id = ?1",
                params![item_id],
            )?;
        }
        MergeOp::SetManualMatch { item_id, value } => {
            db.save_manual_match(*item_id, value)?;
        }
        MergeOp::ClearManualMatch { item_id } => {
            db.clear_manual_match(*item_id)?;
        }
        MergeOp::Artwork { item_id, plan } => apply_artwork(tx, *item_id, plan)?,
        MergeOp::ClearArtwork { item_id, role } => {
            tx.execute(
                "DELETE FROM artwork WHERE item_id = ?1 AND kind = ?2",
                params![item_id, role.as_str()],
            )?;
        }
        MergeOp::UpdateMetadata { item_id, metadata } => {
            apply_metadata(tx, *item_id, metadata)?;
        }
    }
    Ok(())
}

fn apply_artwork(tx: &Transaction<'_>, item_id: i64, plan: &ArtworkPlan) -> Result<()> {
    match plan {
        ArtworkPlan::SetLocalArtwork { role, path } => {
            validate_path(path)?;
            let kind = role.as_str();
            tx.execute(
                "UPDATE artwork SET is_primary = 0 WHERE item_id = ?1 AND kind = ?2",
                params![item_id, kind],
            )?;
            tx.execute(
                "INSERT INTO artwork (item_id, kind, path, is_primary)
                 VALUES (?1, ?2, ?3, 1)
                 ON CONFLICT(item_id, kind, path) DO UPDATE SET is_primary = 1",
                params![item_id, kind, path.to_string_lossy()],
            )?;
        }
        ArtworkPlan::Clear { role } => {
            tx.execute(
                "DELETE FROM artwork WHERE item_id = ?1 AND kind = ?2",
                params![item_id, role.as_str()],
            )?;
        }
        ArtworkPlan::Download { .. } | ArtworkPlan::CopyLocal { .. } => {
            return Err("artwork fetch/copy plans need an I/O owner".into());
        }
    }
    Ok(())
}

fn apply_metadata(tx: &Transaction<'_>, item_id: i64, metadata: &LocalMetadata) -> Result<()> {
    let kind: String = tx.query_row(
        "SELECT kind FROM items WHERE id = ?1",
        params![item_id],
        |row| row.get(0),
    )?;
    if metadata.year.is_some_and(|year| year == 0) {
        return Err("metadata year must be positive".into());
    }
    if metadata
        .runtime_secs
        .is_some_and(|runtime| runtime > i64::MAX as u64)
    {
        return Err("metadata runtime is out of range".into());
    }
    let genres = serde_json::to_string(&metadata.genres).map_err(|error| error.to_string())?;
    if metadata.genres.len() > MAX_GENRES
        || metadata
            .genres
            .iter()
            .any(|genre| genre.len() > MAX_GENRE_BYTES)
    {
        return Err("metadata genre list is too large".into());
    }
    let title = bounded_text(metadata.title.clone(), MAX_TEXT_BYTES)?;
    let plot = bounded_text(metadata.plot.clone(), MAX_TEXT_BYTES)?;
    let provider_id = item_id.to_string();

    tx.execute(
        "UPDATE items SET title = ?2 WHERE id = ?1",
        params![item_id, title],
    )?;
    tx.execute(
        "UPDATE provider_metadata SET is_active = 0
         WHERE item_id = ?1 AND provider = ?2 AND provider_id <> ?3 AND is_active = 1",
        params![item_id, LOCAL_PROVIDER, provider_id],
    )?;
    tx.execute(
        "INSERT INTO provider_metadata
             (item_id, kind, provider, provider_id, title, year, overview, rating,
              runtime_seconds, genres, poster_path, backdrop_path, fetched_at, revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, NULL, NULL, 0, 1)
         ON CONFLICT(item_id, provider, provider_id) DO UPDATE SET
             kind = excluded.kind,
             title = excluded.title,
             year = excluded.year,
             overview = excluded.overview,
             runtime_seconds = excluded.runtime_seconds,
             genres = excluded.genres,
             is_active = 1",
        params![
            item_id,
            kind,
            LOCAL_PROVIDER,
            provider_id,
            title,
            metadata.year.map(i64::from),
            plot,
            metadata.runtime_secs.map(|value| value as i64),
            genres,
        ],
    )?;
    for (provider, value) in &metadata.provider_ids {
        if provider.is_empty()
            || provider.len() > MAX_PROVIDER_BYTES
            || value.is_empty()
            || value.len() > MAX_ID_BYTES
            || provider.chars().any(char::is_control)
            || value.chars().any(char::is_control)
        {
            return Err("invalid provider id in merged metadata".into());
        }
        tx.execute(
            "INSERT OR IGNORE INTO provider_ids (item_id, provider, provider_id)
             VALUES (?1, ?2, ?3)",
            params![item_id, provider, value],
        )?;
    }
    Ok(())
}

fn bounded_text(value: Option<String>, max: usize) -> Result<Option<String>> {
    match value {
        Some(text) if text.len() > max => Err(format!("metadata text exceeds {max} bytes").into()),
        Some(text) => Ok(Some(text)),
        None => Ok(None),
    }
}

fn validate_path(path: &std::path::Path) -> Result<()> {
    let text = path.to_string_lossy();
    if text.trim().is_empty() || text.len() > MAX_PATH_BYTES {
        return Err("artwork path is empty or too long".into());
    }
    Ok(())
}

fn load_snapshot(
    tx: &Transaction<'_>,
    db: &LibraryDb,
    item_id: i64,
) -> Result<Option<MergeItemState>> {
    let row: Option<(String, i64, i64, String, Option<String>)> = tx
        .query_row(
            "SELECT substr(path, 1, 1025), missing, updated_at, kind, title
             FROM items WHERE id = ?1",
            params![item_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((path, missing, updated_at, _kind, title)) = row else {
        return Ok(None);
    };
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return Err(format!("invalid path for item {item_id}").into());
    }
    let row_version = u64::try_from(updated_at).unwrap_or_default();
    let state = MergeItemState {
        path: path_key(std::path::Path::new(&path)),
        revision: row_version,
        hidden: missing != 0,
        metadata: load_metadata(tx, item_id, title.as_deref())?,
        manual_match: db.load_manual_match(item_id)?,
        watch: db.load_watch_state(item_id)?,
    };
    Ok(Some(state))
}

fn load_metadata(
    tx: &Transaction<'_>,
    item_id: i64,
    item_title: Option<&str>,
) -> Result<LocalMetadata> {
    let provider_id = item_id.to_string();
    let snapshot: Option<LocalSnapshot> = tx
        .query_row(
            "SELECT substr(title, 1, 4097), year, substr(overview, 1, 4097), \
                    runtime_seconds, substr(genres, 1, 4097)
             FROM provider_metadata
             WHERE item_id = ?1 AND provider = ?2 AND provider_id = ?3 AND is_active = 1",
            params![item_id, LOCAL_PROVIDER, provider_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let mut metadata = LocalMetadata::default();
    if let Some((title, year, plot, runtime, genres)) = snapshot {
        metadata.title = title
            .filter(|value| value.len() <= MAX_TEXT_BYTES)
            .or_else(|| item_title.map(str::to_owned));
        metadata.year = year
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0);
        metadata.plot = plot.filter(|value| value.len() <= MAX_TEXT_BYTES);
        metadata.runtime_secs = runtime
            .and_then(|value| u64::try_from(value).ok())
            .filter(|value| *value > 0);
        metadata.genres = serde_json::from_str(&genres).unwrap_or_default();
    } else {
        metadata.title = item_title.map(str::to_owned);
    }

    let mut statement = tx.prepare(
        "SELECT substr(path, 1, 1025) FROM artwork WHERE item_id = ?1 \
         ORDER BY is_primary DESC, kind, path",
    )?;
    let rows = statement.query_map(params![item_id], |row| row.get::<_, String>(0))?;
    for row in rows {
        let path = row?;
        if path.len() <= MAX_PATH_BYTES
            && !metadata
                .artwork
                .iter()
                .any(|known| known == &PathBuf::from(&path))
        {
            metadata.artwork.push(PathBuf::from(path));
        }
    }
    drop(statement);

    let mut statement = tx.prepare(
        "SELECT substr(provider, 1, 33), substr(provider_id, 1, 65)
         FROM provider_ids WHERE item_id = ?1 ORDER BY provider, provider_id",
    )?;
    let rows = statement.query_map(params![item_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (provider, value) = row?;
        if provider.len() <= MAX_PROVIDER_BYTES && value.len() <= MAX_ID_BYTES {
            metadata.provider_ids.push((provider, value));
        }
    }
    Ok(metadata)
}

/// Schema v4 has no `items.revision`; hash the facts a merge observes so any
/// concurrent change invalidates the plan without waiting for a clock tick.
fn revision(state: &MergeItemState) -> u64 {
    let mut hasher = DefaultHasher::new();
    state.path.hash(&mut hasher);
    state.revision.hash(&mut hasher);
    state.hidden.hash(&mut hasher);
    let metadata = &state.metadata;
    (
        metadata.title.as_deref(),
        metadata.show_title.as_deref(),
        metadata.year,
        metadata.season,
        metadata.episode,
        metadata.plot.as_deref(),
        metadata.runtime_secs,
    )
        .hash(&mut hasher);
    metadata.genres.hash(&mut hasher);
    metadata.artwork.hash(&mut hasher);
    metadata.provider_ids.hash(&mut hasher);
    if let Some(matched) = &state.manual_match {
        (
            matched.kind.as_str(),
            matched.provider.as_str(),
            matched.provider_id.as_str(),
            matched.confidence,
            matched.revision,
        )
            .hash(&mut hasher);
    }
    if let Some(watch) = &state.watch {
        (
            watch.position_seconds.to_bits(),
            watch.duration_seconds.map(f64::to_bits),
            watch.playback_speed.to_bits(),
            watch.completed,
            watch.last_played_at,
        )
            .hash(&mut hasher);
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artwork_bridge::{role_from_name, ArtworkRole};
    use crate::library_db::{ItemInput, ManualMatch, SourceInput, WatchState};
    use crate::library_dedupe::MergedWatch;
    use crate::library_merge_executor::{MergeError, MergeExecutor, MergeItemRef};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDb {
        path: PathBuf,
        dir: PathBuf,
    }

    impl TempDb {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "nova-merge-adapter-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self {
                path: dir.join("library.sqlite3"),
                dir,
            }
        }

        fn db(&self) -> Arc<Mutex<LibraryDb>> {
            Arc::new(Mutex::new(LibraryDb::open(&self.path).unwrap()))
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn fixture(db: &LibraryDb, names: &[&str]) -> Vec<i64> {
        let source = db
            .upsert_source(SourceInput {
                path: "C:/lib".into(),
                name: None,
                enabled: true,
            })
            .unwrap()
            .id;
        names
            .iter()
            .map(|name| {
                db.upsert_item(ItemInput {
                    source_id: source,
                    path: format!("C:/lib/{name}"),
                    kind: "movie".into(),
                    title: Some(name.trim_end_matches(".mkv").into()),
                })
                .unwrap()
                .id
            })
            .collect()
    }

    fn refs(store: &MergeDbAdapter, ids: &[i64]) -> Vec<MergeItemRef> {
        ids.iter()
            .map(|id| {
                let state = store.snapshot(*id).unwrap().unwrap();
                MergeItemRef {
                    id: *id,
                    path: state.path,
                    revision: state.revision,
                }
            })
            .collect()
    }

    fn plan(
        refs: &[MergeItemRef],
        primary: usize,
        secondary: Vec<usize>,
    ) -> crate::library_dedupe::MergePlan {
        crate::library_dedupe::MergePlan {
            primary,
            hidden: secondary
                .iter()
                .map(|index| refs[*index].path.clone())
                .collect(),
            secondary,
            watch: MergedWatch {
                position_seconds: 0.0,
                duration_seconds: None,
                playback_speed: 1.0,
                completed: false,
                last_played_at: 0,
            },
            artwork: Vec::new(),
            nfo_source: None,
        }
    }

    fn watch(position: f64, duration: f64, speed: f64, completed: bool, last: i64) -> WatchState {
        WatchState {
            position_seconds: position,
            duration_seconds: Some(duration),
            playback_speed: speed,
            completed,
            last_played_at: last,
        }
    }

    fn manual(provider: &str, id: &str) -> ManualMatch {
        ManualMatch {
            kind: "movie".into(),
            provider: provider.into(),
            provider_id: id.into(),
            confidence: 100,
            revision: 1,
        }
    }

    #[test]
    fn happy_merge_persists_metadata_watch_artwork_and_hidden_secondaries() {
        let temp = TempDb::new("happy");
        let db = temp.db();
        let ids = {
            let db = db.lock().unwrap();
            fixture(&db, &["a.mkv", "b.mkv", "c.mkv"])
        };
        {
            let db = db.lock().unwrap();
            db.save_manual_match(ids[1], &manual("tmdb", "603"))
                .unwrap();
        }
        let store = MergeDbAdapter::new(db.clone());
        let refs = refs(&store, &ids);
        let mut plan = plan(&refs, 0, vec![1, 2]);
        plan.nfo_source = Some(1);
        plan.watch = MergedWatch {
            position_seconds: 3000.0,
            duration_seconds: Some(7000.0),
            playback_speed: 1.25,
            completed: true,
            last_played_at: 50,
        };
        plan.artwork = vec![
            PathBuf::from("C:/lib/poster.jpg"),
            PathBuf::from("C:/lib/fanart.jpg"),
        ];

        let report = MergeExecutor::new(&plan, &refs, &store).execute().unwrap();
        assert_eq!(report.primary_id, ids[0]);
        assert_eq!(report.hidden_ids, vec![ids[1], ids[2]]);
        assert_eq!(report.operations, 7);

        let primary = store.snapshot(ids[0]).unwrap().unwrap();
        assert_eq!(primary.metadata.title.as_deref(), Some("b"));
        assert_eq!(primary.watch, Some(plan.watch.to_db_state()));
        assert_eq!(primary.manual_match, Some(manual("tmdb", "603")));
        assert_eq!(primary.metadata.artwork.len(), 2);
        let db = db.lock().unwrap();
        assert_eq!(db.is_item_missing(ids[1]).unwrap(), Some(true));
        assert_eq!(db.is_item_missing(ids[2]).unwrap(), Some(true));
        assert!(db.item(ids[1]).unwrap().is_some());
    }

    #[test]
    fn hidden_secondary_keeps_its_row_and_manual_match() {
        let temp = TempDb::new("hidden");
        let db = temp.db();
        let ids = {
            let db = db.lock().unwrap();
            fixture(&db, &["primary.mkv", "secondary.mkv"])
        };
        {
            let db = db.lock().unwrap();
            db.save_manual_match(ids[1], &manual("tmdb", "42")).unwrap();
        }
        let store = MergeDbAdapter::new(db.clone());
        let refs = refs(&store, &ids);
        let plan = plan(&refs, 0, vec![1]);

        MergeExecutor::new(&plan, &refs, &store).execute().unwrap();

        assert_eq!(
            db.lock().unwrap().is_item_missing(ids[1]).unwrap(),
            Some(true)
        );
        assert_eq!(
            store.snapshot(ids[1]).unwrap().unwrap().manual_match,
            Some(manual("tmdb", "42"))
        );
    }

    #[test]
    fn watch_union_is_written_to_the_primary() {
        let temp = TempDb::new("watch");
        let db = temp.db();
        let ids = {
            let db = db.lock().unwrap();
            fixture(&db, &["a.mkv", "b.mkv"])
        };
        {
            let db = db.lock().unwrap();
            db.save_watch_state(ids[0], &watch(100.0, 6000.0, 1.0, false, 1))
                .unwrap();
            db.save_watch_state(ids[1], &watch(3000.0, 7000.0, 1.25, true, 50))
                .unwrap();
        }
        let store = MergeDbAdapter::new(db.clone());
        let refs = refs(&store, &ids);
        let mut plan = plan(&refs, 0, vec![1]);
        plan.watch = MergedWatch {
            position_seconds: 3000.0,
            duration_seconds: Some(7000.0),
            playback_speed: 1.25,
            completed: true,
            last_played_at: 50,
        };

        MergeExecutor::new(&plan, &refs, &store).execute().unwrap();

        assert_eq!(
            db.lock().unwrap().load_watch_state(ids[0]).unwrap(),
            Some(watch(3000.0, 7000.0, 1.25, true, 50))
        );
    }

    #[test]
    fn manual_match_transfers_but_an_existing_primary_match_is_kept() {
        let temp = TempDb::new("manual");
        let db = temp.db();
        let ids = {
            let db = db.lock().unwrap();
            fixture(&db, &["a.mkv", "b.mkv"])
        };
        {
            let db = db.lock().unwrap();
            db.save_manual_match(ids[1], &manual("tmdb", "603"))
                .unwrap();
        }
        let store = MergeDbAdapter::new(db.clone());
        let refs1 = refs(&store, &ids);
        let plan1 = plan(&refs1, 0, vec![1]);
        let report = MergeExecutor::new(&plan1, &refs1, &store)
            .execute()
            .unwrap();
        assert_eq!(
            report.manual_match,
            crate::library_merge_executor::ManualMatchOutcome::Transferred(ids[1])
        );
        assert_eq!(
            store.snapshot(ids[0]).unwrap().unwrap().manual_match,
            Some(manual("tmdb", "603"))
        );

        let temp2 = TempDb::new("manual-kept");
        let db2 = temp2.db();
        let ids2 = {
            let db2 = db2.lock().unwrap();
            fixture(&db2, &["a.mkv", "b.mkv"])
        };
        {
            let db2 = db2.lock().unwrap();
            db2.save_manual_match(ids2[0], &manual("tvdb", "7"))
                .unwrap();
            db2.save_manual_match(ids2[1], &manual("tmdb", "603"))
                .unwrap();
        }
        let store2 = MergeDbAdapter::new(db2.clone());
        let refs2 = refs(&store2, &ids2);
        let plan2 = plan(&refs2, 0, vec![1]);
        let report = MergeExecutor::new(&plan2, &refs2, &store2)
            .execute()
            .unwrap();
        assert_eq!(
            report.manual_match,
            crate::library_merge_executor::ManualMatchOutcome::Kept
        );
        assert_eq!(
            store2.snapshot(ids2[0]).unwrap().unwrap().manual_match,
            Some(manual("tvdb", "7"))
        );
        assert!(!db2
            .lock()
            .unwrap()
            .connection()
            .prepare("SELECT 1 FROM manual_matches WHERE item_id = ?1 AND provider = 'tmdb'")
            .unwrap()
            .exists(params![ids2[0]])
            .unwrap());
    }

    #[test]
    fn artwork_ops_bind_each_role_and_clear_it() {
        let temp = TempDb::new("artwork");
        let db = temp.db();
        let ids = {
            let db = db.lock().unwrap();
            fixture(&db, &["a.mkv", "b.mkv"])
        };
        let store = MergeDbAdapter::new(db.clone());
        let refs = refs(&store, &ids);
        let mut plan = plan(&refs, 0, vec![1]);
        plan.artwork = vec![
            PathBuf::from("C:/lib/poster.jpg"),
            PathBuf::from("C:/lib/fanart.jpg"),
            PathBuf::from("C:/lib/thumb.jpg"),
            PathBuf::from("C:/lib/readme.txt"),
        ];

        MergeExecutor::new(&plan, &refs, &store).execute().unwrap();

        let snapshot = store.snapshot(ids[0]).unwrap().unwrap();
        assert_eq!(snapshot.metadata.artwork.len(), 3);
        assert!(!snapshot
            .metadata
            .artwork
            .iter()
            .any(|path| path.extension().and_then(|value| value.to_str()) == Some("txt")));
        {
            let db = db.lock().unwrap();
            let rows = db
                .connection()
                .query_row(
                    "SELECT count(*) FROM artwork WHERE item_id = ?1 AND is_primary = 1",
                    params![ids[0]],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap();
            assert_eq!(rows, 3);
        }

        store
            .apply(&[MergeOp::ClearArtwork {
                item_id: ids[0],
                role: ArtworkRole::Poster,
            }])
            .unwrap();
        let snapshot = store.snapshot(ids[0]).unwrap().unwrap();
        assert!(!snapshot
            .metadata
            .artwork
            .iter()
            .any(|path| role_from_name(path) == ArtworkRole::Poster));
    }

    #[test]
    fn changed_state_makes_the_plan_stale_without_writes() {
        let temp = TempDb::new("stale");
        let db = temp.db();
        let ids = {
            let db = db.lock().unwrap();
            fixture(&db, &["a.mkv", "b.mkv"])
        };
        let store = MergeDbAdapter::new(db.clone());
        let refs = refs(&store, &ids);
        let plan = plan(&refs, 0, vec![1]);
        db.lock().unwrap().set_item_missing(ids[1], true).unwrap();

        let error = MergeExecutor::new(&plan, &refs, &store)
            .validate()
            .unwrap_err();
        assert_eq!(
            error,
            MergeError::Conflict {
                item_id: ids[1],
                expected_revision: refs[1].revision,
                actual_revision: store.snapshot(ids[1]).unwrap().unwrap().revision,
                path_changed: false,
            }
        );
        assert_eq!(db.lock().unwrap().load_watch_state(ids[0]).unwrap(), None);
    }

    #[test]
    fn a_failed_op_rolls_back_the_whole_batch() {
        let temp = TempDb::new("rollback");
        let db = temp.db();
        let ids = {
            let db = db.lock().unwrap();
            fixture(&db, &["a.mkv", "b.mkv"])
        };
        let store = MergeDbAdapter::new(db.clone());
        let bad_watch = watch(-1.0, 100.0, 1.0, false, 0);

        let error = store
            .apply(&[
                MergeOp::SetHidden {
                    item_id: ids[1],
                    hidden: true,
                },
                MergeOp::SetWatch {
                    item_id: ids[0],
                    state: bad_watch,
                },
            ])
            .unwrap_err();
        assert!(error.contains("non-negative"));
        let db = db.lock().unwrap();
        assert_eq!(db.is_item_missing(ids[1]).unwrap(), Some(false));
        assert_eq!(db.load_watch_state(ids[0]).unwrap(), None);
    }

    #[test]
    fn missing_items_fail_snapshots_writes_and_validation() {
        let temp = TempDb::new("missing");
        let db = temp.db();
        let ids = {
            let db = db.lock().unwrap();
            fixture(&db, &["a.mkv", "b.mkv"])
        };
        let store = MergeDbAdapter::new(db.clone());
        let refs = refs(&store, &ids);
        let plan = plan(&refs, 0, vec![1]);
        {
            let db = db.lock().unwrap();
            db.connection()
                .execute("DELETE FROM items WHERE id = ?1", params![ids[1]])
                .unwrap();
        }

        assert!(store.snapshot(ids[1]).unwrap().is_none());
        assert!(store
            .apply(&[MergeOp::SetHidden {
                item_id: ids[1],
                hidden: true,
            }])
            .is_err());
        assert_eq!(
            MergeExecutor::new(&plan, &refs, &store).validate(),
            Err(MergeError::MissingItem(ids[1]))
        );
    }
}
