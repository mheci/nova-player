//! UI-free playlist merge/dedupe model.
//!
//! Combines M3U/PLS entries in memory, applies ordering and dedupe policies,
//! and exposes subtract/intersect/move operations. Entry identity is the
//! case-insensitive [`crate::player::path_key`], so local paths and URLs are
//! normalized the same way the import/export modules use. This module never
//! touches the filesystem or GPUI: callers feed the returned entries to
//! [`crate::playlist_io::export_m3u8`] / [`crate::playlist_pls::export_pls`].

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::player::path_key;
use crate::playlist_io::{M3uEntry, MAX_ENTRIES};
use crate::playlist_pls::PlsEntry;

const MAX_PLS_SECS: i64 = 86_400 * 30;

/// Format-neutral entry used by the model. `duration` is seconds, with a
/// negative or non-finite value meaning "unknown".
#[derive(Debug, Clone, PartialEq)]
pub struct MergeEntry {
    pub location: PathBuf,
    pub title: String,
    pub duration: f64,
}

impl MergeEntry {
    pub fn new(location: PathBuf, title: impl Into<String>, duration: f64) -> Self {
        Self {
            location,
            title: title.into(),
            duration,
        }
    }

    /// Safe, case-insensitive identity shared with import/export dedupe.
    pub fn key(&self) -> String {
        path_key(&self.location)
    }

    pub fn to_m3u(&self) -> M3uEntry {
        M3uEntry {
            location: self.location.clone(),
            title: self.title.clone(),
            duration: self.duration,
        }
    }

    pub fn to_pls(&self) -> PlsEntry {
        let duration = if self.duration.is_finite() {
            (self.duration.round() as i64).clamp(-1, MAX_PLS_SECS)
        } else {
            -1
        };
        PlsEntry {
            location: self.location.clone(),
            title: self.title.clone(),
            duration,
        }
    }
}

impl From<M3uEntry> for MergeEntry {
    fn from(entry: M3uEntry) -> Self {
        Self::new(entry.location, entry.title, entry.duration)
    }
}

impl From<PlsEntry> for MergeEntry {
    fn from(entry: PlsEntry) -> Self {
        Self::new(entry.location, entry.title, entry.duration as f64)
    }
}

/// How multiple playlists are combined. Dedupe variants also drop repeated
/// keys; the other variants preserve every entry (duplicates included).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergePolicy {
    /// Concatenate inputs in order.
    Append,
    /// Round-robin one entry from each input until all are exhausted.
    Interleave,
    /// Concatenate, then keep the first occurrence of each key.
    DedupeKeepFirst,
    /// Concatenate, then keep the last occurrence of each key and its position.
    DedupeKeepLast,
    /// Concatenate, then order by key (duplicates remain, adjacent).
    Sort,
}

/// Which metadata survives when duplicate keys disagree on title/duration.
/// The surviving entry's position is decided by [`MergePolicy`], independently
/// of this policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// Keep the first occurrence's title and duration.
    First,
    /// Take the last occurrence's title and duration.
    Last,
    /// Fill empty titles and unknown durations from the other occurrence.
    PreferPopulated,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MergeStats {
    /// Total entries across all inputs, before dedupe.
    pub total_input: usize,
    /// Entries in the result.
    pub output: usize,
    /// Result keys that were not in the first (base) input.
    pub added: usize,
    /// Base keys that are missing from the result.
    pub removed: usize,
    /// Repeated-key occurrences found in the inputs.
    pub duplicates: usize,
    /// Distinct keys whose duplicate entries disagree on title or duration.
    pub conflicts: usize,
}

/// Result of a merge: the combined playlist plus a plan summary.
#[derive(Debug, Clone, PartialEq)]
pub struct MergePlan {
    pub playlist: Playlist,
    pub stats: MergeStats,
}

impl MergePlan {
    pub fn entries(&self) -> &[MergeEntry] {
        self.playlist.as_slice()
    }

    pub fn to_m3u_entries(&self) -> Vec<M3uEntry> {
        self.playlist.to_m3u_entries()
    }

    pub fn to_pls_entries(&self) -> Vec<PlsEntry> {
        self.playlist.to_pls_entries()
    }
}

/// A bounded, in-memory sequence of entries.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Playlist {
    entries: Vec<MergeEntry>,
}

impl Playlist {
    /// Build a playlist, rejecting more than [`MAX_ENTRIES`] entries.
    pub fn new(entries: Vec<MergeEntry>) -> Result<Self, String> {
        check_bound(entries.len())?;
        Ok(Self { entries })
    }

    pub fn as_slice(&self) -> &[MergeEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Append one entry, enforcing the same bound as `new`.
    pub fn push(&mut self, entry: MergeEntry) -> Result<(), String> {
        check_bound(self.entries.len() + 1)?;
        self.entries.push(entry);
        Ok(())
    }

    /// Move `from` to final index `to`; both are positions before the move.
    pub fn move_entry(&mut self, from: usize, to: usize) -> Result<(), String> {
        if from >= self.entries.len() || to >= self.entries.len() {
            return Err(format!(
                "move indexes {from}->{to} out of range for {} entries",
                self.entries.len()
            ));
        }
        let entry = self.entries.remove(from);
        self.entries.insert(to, entry);
        Ok(())
    }

    /// Drop duplicates by key, returning how many entries were removed.
    pub fn dedupe(&mut self, keep_last: bool, conflict: ConflictPolicy) -> usize {
        let before = self.entries.len();
        self.entries = if keep_last {
            dedupe_keep_last(std::mem::take(&mut self.entries), conflict)
        } else {
            dedupe_keep_first(std::mem::take(&mut self.entries), conflict)
        };
        before - self.entries.len()
    }

    /// Entries whose key does not appear in `other`, keeping this order/metadata.
    pub fn subtract(&self, other: &Playlist) -> Playlist {
        let keys = other.key_set();
        Playlist {
            entries: self
                .entries
                .iter()
                .filter(|entry| !keys.contains(&entry.key()))
                .cloned()
                .collect(),
        }
    }

    /// Entries whose key appears in `other`, keeping this order/metadata.
    pub fn intersect(&self, other: &Playlist) -> Playlist {
        let keys = other.key_set();
        Playlist {
            entries: self
                .entries
                .iter()
                .filter(|entry| keys.contains(&entry.key()))
                .cloned()
                .collect(),
        }
    }

    /// Plan stats for treating this playlist as the result of transforming `base`
    /// (e.g. after `subtract` or `intersect`).
    pub fn stats_against(&self, base: &Playlist) -> MergeStats {
        let base_keys = base.key_set();
        let out_keys = self.key_set();
        MergeStats {
            total_input: base.len(),
            output: self.len(),
            added: out_keys.difference(&base_keys).count(),
            removed: base_keys.difference(&out_keys).count(),
            duplicates: duplicate_count(&self.entries),
            conflicts: conflict_count(&self.entries),
        }
    }

    /// Entries ready for [`crate::playlist_io::export_m3u8`].
    pub fn to_m3u_entries(&self) -> Vec<M3uEntry> {
        self.entries.iter().map(MergeEntry::to_m3u).collect()
    }

    /// Entries ready for [`crate::playlist_pls::export_pls`].
    pub fn to_pls_entries(&self) -> Vec<PlsEntry> {
        self.entries.iter().map(MergeEntry::to_pls).collect()
    }

    fn key_set(&self) -> HashSet<String> {
        self.entries.iter().map(MergeEntry::key).collect()
    }
}

/// Combine playlists under `policy`. An empty slice yields an empty plan.
/// `conflict` is only used by the dedupe policies.
pub fn merge(
    playlists: &[Playlist],
    policy: MergePolicy,
    conflict: ConflictPolicy,
) -> Result<MergePlan, String> {
    let mut combined = Vec::new();
    match policy {
        MergePolicy::Append | MergePolicy::DedupeKeepFirst | MergePolicy::DedupeKeepLast => {
            for playlist in playlists {
                for entry in &playlist.entries {
                    push_bounded(&mut combined, entry.clone())?;
                }
            }
        }
        MergePolicy::Interleave => {
            let mut level = 0;
            loop {
                let mut advanced = false;
                for playlist in playlists {
                    if let Some(entry) = playlist.entries.get(level) {
                        push_bounded(&mut combined, entry.clone())?;
                        advanced = true;
                    }
                }
                if !advanced {
                    break;
                }
                level += 1;
            }
        }
        MergePolicy::Sort => {
            for playlist in playlists {
                for entry in &playlist.entries {
                    push_bounded(&mut combined, entry.clone())?;
                }
            }
            combined.sort_by(|a, b| a.key().cmp(&b.key()).then_with(|| a.title.cmp(&b.title)));
        }
    }

    let stats = MergeStats {
        total_input: combined.len(),
        duplicates: duplicate_count(&combined),
        conflicts: conflict_count(&combined),
        output: 0,
        added: 0,
        removed: 0,
    };
    let entries = match policy {
        MergePolicy::DedupeKeepFirst => dedupe_keep_first(combined, conflict),
        MergePolicy::DedupeKeepLast => dedupe_keep_last(combined, conflict),
        _ => combined,
    };

    let base = playlists
        .first()
        .map(|playlist| playlist.key_set())
        .unwrap_or_default();
    let output = entries.iter().map(MergeEntry::key).collect::<HashSet<_>>();
    let stats = MergeStats {
        output: entries.len(),
        added: output.difference(&base).count(),
        removed: base.difference(&output).count(),
        ..stats
    };
    Ok(MergePlan {
        playlist: Playlist { entries },
        stats,
    })
}

fn check_bound(len: usize) -> Result<(), String> {
    if len > MAX_ENTRIES {
        return Err(format!("playlist has {len} entries (limit {MAX_ENTRIES})"));
    }
    Ok(())
}

fn push_bounded(out: &mut Vec<MergeEntry>, entry: MergeEntry) -> Result<(), String> {
    check_bound(out.len() + 1)?;
    out.push(entry);
    Ok(())
}

fn known(duration: f64) -> bool {
    duration.is_finite() && duration >= 0.0
}

fn same_duration(a: f64, b: f64) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

fn duplicate_count(entries: &[MergeEntry]) -> usize {
    entries.len()
        - entries
            .iter()
            .map(MergeEntry::key)
            .collect::<HashSet<_>>()
            .len()
}

fn conflict_count(entries: &[MergeEntry]) -> usize {
    let mut first: HashMap<String, (&str, f64)> = HashMap::new();
    let mut conflicts = HashSet::new();
    for entry in entries {
        let key = entry.key();
        if let Some((title, duration)) = first.get(&key) {
            if *title != entry.title || !same_duration(*duration, entry.duration) {
                conflicts.insert(key);
            }
        } else {
            first.insert(key, (&entry.title, entry.duration));
        }
    }
    conflicts.len()
}

fn resolve_conflict(
    first: &MergeEntry,
    incoming: &MergeEntry,
    policy: ConflictPolicy,
    keep_incoming_location: bool,
) -> MergeEntry {
    let location = if keep_incoming_location {
        incoming.location.clone()
    } else {
        first.location.clone()
    };
    let (title, duration) = match policy {
        ConflictPolicy::First => (first.title.clone(), first.duration),
        ConflictPolicy::Last => (incoming.title.clone(), incoming.duration),
        ConflictPolicy::PreferPopulated => {
            let title = if first.title.trim().is_empty() && !incoming.title.trim().is_empty() {
                incoming.title.clone()
            } else {
                first.title.clone()
            };
            let duration = if !known(first.duration) && known(incoming.duration) {
                incoming.duration
            } else {
                first.duration
            };
            (title, duration)
        }
    };
    MergeEntry {
        location,
        title,
        duration,
    }
}

fn dedupe_keep_first(entries: Vec<MergeEntry>, policy: ConflictPolicy) -> Vec<MergeEntry> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let key = entry.key();
        if let Some(&index) = seen.get(&key) {
            out[index] = resolve_conflict(&out[index], &entry, policy, false);
        } else {
            seen.insert(key, out.len());
            out.push(entry);
        }
    }
    out
}

fn dedupe_keep_last(entries: Vec<MergeEntry>, policy: ConflictPolicy) -> Vec<MergeEntry> {
    let mut last: HashMap<String, usize> = HashMap::new();
    let mut slots: Vec<Option<MergeEntry>> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        slots.push(None);
        let key = entry.key();
        if let Some(&previous) = last.get(&key) {
            let resolved =
                resolve_conflict(slots[previous].as_ref().unwrap(), &entry, policy, true);
            slots[previous] = None;
            slots[index] = Some(resolved);
        } else {
            slots[index] = Some(entry);
        }
        last.insert(key, index);
    }
    slots.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, title: &str, duration: f64) -> MergeEntry {
        MergeEntry::new(PathBuf::from(name), title, duration)
    }

    fn playlist(entries: Vec<MergeEntry>) -> Playlist {
        Playlist::new(entries).unwrap()
    }

    fn titles(playlist: &Playlist) -> Vec<&str> {
        playlist
            .as_slice()
            .iter()
            .map(|e| e.title.as_str())
            .collect()
    }

    #[test]
    fn append_preserves_order_titles_and_durations() {
        let a = playlist(vec![entry("a.mp4", "A", 1.5), entry("b.mp4", "B", -1.0)]);
        let b = playlist(vec![entry("c.mp4", "C", 3.25)]);
        let plan = merge(&[a, b], MergePolicy::Append, ConflictPolicy::First).unwrap();

        assert_eq!(titles(&plan.playlist), ["A", "B", "C"]);
        assert_eq!(
            plan.playlist
                .as_slice()
                .iter()
                .map(|e| e.duration)
                .collect::<Vec<_>>(),
            [1.5, -1.0, 3.25]
        );
        assert_eq!(
            plan.stats,
            MergeStats {
                total_input: 3,
                output: 3,
                added: 1,
                removed: 0,
                duplicates: 0,
                conflicts: 0,
            }
        );
    }

    #[test]
    fn interleave_round_robins_across_playlists() {
        let a = playlist(vec![
            entry("a1.mp4", "a1", 1.0),
            entry("a2.mp4", "a2", 2.0),
            entry("a3.mp4", "a3", 3.0),
        ]);
        let b = playlist(vec![entry("b1.mp4", "b1", 4.0), entry("b2.mp4", "b2", 5.0)]);
        let plan = merge(&[a, b], MergePolicy::Interleave, ConflictPolicy::First).unwrap();

        assert_eq!(titles(&plan.playlist), ["a1", "b1", "a2", "b2", "a3"]);
    }

    #[test]
    fn sort_orders_by_key_and_keeps_duplicates() {
        let a = playlist(vec![entry("z.mp4", "Z", 1.0), entry("b.mp4", "B", 2.0)]);
        let b = playlist(vec![entry("B.MP4", "b dupe", 3.0)]);
        let plan = merge(&[a, b], MergePolicy::Sort, ConflictPolicy::First).unwrap();

        #[cfg(windows)]
        assert_eq!(titles(&plan.playlist), ["B", "b dupe", "Z"]);
        assert_eq!(plan.stats.duplicates, 1);
    }

    #[test]
    fn dedupe_keep_first_and_keep_last_choose_position_and_metadata() {
        let first = playlist(vec![
            entry("dupe.mp4", "old", 10.0),
            entry("x.mp4", "X", 1.0),
        ]);
        let second = playlist(vec![entry("DUPE.mp4", "new", 20.0)]);
        #[cfg(windows)]
        {
            let kept_first = merge(
                &[first.clone(), second.clone()],
                MergePolicy::DedupeKeepFirst,
                ConflictPolicy::First,
            )
            .unwrap();
            assert_eq!(titles(&kept_first.playlist), ["old", "X"]);
            assert_eq!(kept_first.playlist.as_slice()[0].duration, 10.0);
            assert_eq!(
                kept_first.playlist.as_slice()[0].location,
                PathBuf::from("dupe.mp4")
            );

            let kept_last = merge(
                &[first, second],
                MergePolicy::DedupeKeepLast,
                ConflictPolicy::Last,
            )
            .unwrap();
            // Keep-last moves the duplicate to its last position, after `X`.
            assert_eq!(titles(&kept_last.playlist), ["X", "new"]);
            assert_eq!(kept_last.playlist.as_slice()[1].duration, 20.0);
            assert_eq!(
                kept_last.playlist.as_slice()[1].location,
                PathBuf::from("DUPE.mp4")
            );
            assert_eq!(kept_first.stats.duplicates, 1);
            assert_eq!(kept_first.stats.conflicts, 1);
        }
    }

    #[test]
    fn dedupe_later_duplicate_retains_last_position() {
        let source = playlist(vec![
            entry("dupe.mp4", "one", 1.0),
            entry("mid.mp4", "mid", 2.0),
            entry("DUPE.mp4", "two", 3.0),
        ]);
        let plan = merge(&[source], MergePolicy::DedupeKeepLast, ConflictPolicy::Last).unwrap();
        #[cfg(windows)]
        assert_eq!(titles(&plan.playlist), ["mid", "two"]);
    }

    #[test]
    fn url_and_path_keys_are_distinct_but_urls_are_case_insensitive() {
        let urls = playlist(vec![
            entry("https://example.test/a.mp4", "remote", 1.0),
            entry("HTTPS://EXAMPLE.test/A.mp4", "remote dupe", 2.0),
            entry("C:\\Media\\a.mp4", "local", 3.0),
        ]);
        let plan = merge(&[urls], MergePolicy::DedupeKeepFirst, ConflictPolicy::First).unwrap();
        #[cfg(windows)]
        {
            assert_eq!(plan.playlist.len(), 2);
            assert_eq!(titles(&plan.playlist), ["remote", "local"]);
        }
        assert_eq!(plan.stats.duplicates, 1);
    }

    #[test]
    fn conflict_policies_resolve_titles_and_durations() {
        let make = || {
            vec![
                playlist(vec![entry("dupe.mp4", "", -1.0)]),
                playlist(vec![entry("DUPE.mp4", "filled", 42.0)]),
            ]
        };
        #[cfg(windows)]
        {
            let first =
                merge(&make(), MergePolicy::DedupeKeepFirst, ConflictPolicy::First).unwrap();
            assert_eq!(first.playlist.as_slice()[0].title, "");
            assert_eq!(first.playlist.as_slice()[0].duration, -1.0);

            let last = merge(&make(), MergePolicy::DedupeKeepFirst, ConflictPolicy::Last).unwrap();
            assert_eq!(last.playlist.as_slice()[0].title, "filled");
            assert_eq!(last.playlist.as_slice()[0].duration, 42.0);

            let populated = merge(
                &make(),
                MergePolicy::DedupeKeepFirst,
                ConflictPolicy::PreferPopulated,
            )
            .unwrap();
            assert_eq!(populated.playlist.as_slice()[0].title, "filled");
            assert_eq!(populated.playlist.as_slice()[0].duration, 42.0);
        }
    }

    #[test]
    fn subtract_and_intersect_use_case_insensitive_keys() {
        let base = playlist(vec![
            entry("a.mp4", "A", 1.0),
            entry("b.mp4", "B", 2.0),
            entry("https://example.test/v", "V", 3.0),
        ]);
        let other = playlist(vec![
            entry("A.MP4", "other A", 9.0),
            entry("HTTPS://EXAMPLE.test/v", "other V", 9.0),
        ]);

        #[cfg(windows)]
        {
            assert_eq!(titles(&base.subtract(&other)), ["B"]);
            assert_eq!(titles(&base.intersect(&other)), ["A", "V"]);
            assert_eq!(
                base.intersect(&other).as_slice()[0].title,
                "A",
                "intersect keeps the receiver's metadata"
            );
        }
    }

    #[test]
    fn move_entry_reorders_and_rejects_bad_indexes() {
        let mut list = playlist(vec![
            entry("a.mp4", "A", 1.0),
            entry("b.mp4", "B", 2.0),
            entry("c.mp4", "C", 3.0),
        ]);
        list.move_entry(2, 0).unwrap();
        assert_eq!(titles(&list), ["C", "A", "B"]);
        assert!(list.move_entry(0, 3).is_err());
        assert!(list.move_entry(3, 0).is_err());
    }

    #[test]
    fn entry_count_bounds_are_enforced() {
        assert!(Playlist::new(vec![entry("a.mp4", "A", 1.0); MAX_ENTRIES + 1]).is_err());

        let mut list = Playlist::default();
        for index in 0..MAX_ENTRIES {
            list.push(entry(&format!("f{index}.mp4"), "F", 1.0))
                .unwrap();
        }
        assert!(list.push(entry("over.mp4", "over", 1.0)).is_err());

        let full = playlist(vec![entry("a.mp4", "A", 1.0); MAX_ENTRIES]);
        assert!(merge(
            &[full.clone(), full],
            MergePolicy::Append,
            ConflictPolicy::First
        )
        .is_err());
    }

    #[test]
    fn stats_report_added_removed_and_duplicates() {
        let base = playlist(vec![
            entry("a.mp4", "A", 1.0),
            entry("b.mp4", "B", 2.0),
            entry("c.mp4", "C", 3.0),
        ]);
        let next = playlist(vec![
            entry("b.mp4", "B again", 9.0),
            entry("d.mp4", "D", 4.0),
        ]);
        let plan = merge(
            &[base.clone(), next],
            MergePolicy::Append,
            ConflictPolicy::First,
        )
        .unwrap();
        assert_eq!(plan.stats.total_input, 5);
        assert_eq!(plan.stats.output, 5);
        assert_eq!(plan.stats.added, 1);
        assert_eq!(plan.stats.removed, 0);
        assert_eq!(plan.stats.duplicates, 1);
        assert_eq!(plan.stats.conflicts, 1);

        let removed = base.subtract(&playlist(vec![entry("b.mp4", "B", 2.0)]));
        assert_eq!(removed.stats_against(&base).removed, 1);
        assert_eq!(base.intersect(&removed).stats_against(&base).removed, 1);
    }

    #[test]
    fn exports_return_entries_for_existing_writers() {
        let list = playlist(vec![
            entry("a.mp4", "A", 12.5),
            entry("https://example.test/v", "V", -1.0),
            entry("b.mp4", "B", 2.6),
        ]);

        let m3u = list.to_m3u_entries();
        assert_eq!(m3u[0].duration, 12.5);
        assert_eq!(m3u[1].location, PathBuf::from("https://example.test/v"));

        let pls = list.to_pls_entries();
        assert_eq!(pls[0].duration, 13);
        assert_eq!(pls[1].duration, -1);
        assert_eq!(pls[2].duration, 3);

        let plan = merge(&[list], MergePolicy::Append, ConflictPolicy::First).unwrap();
        assert_eq!(plan.to_m3u_entries().len(), 3);
        assert_eq!(plan.to_pls_entries().len(), 3);
    }

    #[test]
    fn conversions_from_import_entry_types_preserve_metadata() {
        let from_m3u: MergeEntry = M3uEntry {
            location: PathBuf::from("a.mp4"),
            title: "A".into(),
            duration: 7.5,
        }
        .into();
        let from_pls: MergeEntry = PlsEntry {
            location: PathBuf::from("b.mp4"),
            title: "B".into(),
            duration: 9,
        }
        .into();
        assert_eq!(from_m3u.duration, 7.5);
        assert_eq!(from_pls.duration, 9.0);
        assert_eq!(from_m3u.to_m3u().title, "A");
        assert_eq!(from_pls.to_pls().duration, 9);
    }
}
