//! UI-free artwork candidate selection and apply planning.
//!
//! For each role (poster, fanart, thumb) candidates are gathered from explicit
//! NFO paths, local sidecars, cached files and provider URLs, then deduplicated
//! and ordered by source priority. This module never fetches, decodes, writes
//! files or touches a database: applying a choice returns a plan for the
//! network/cache/storage layer to carry out. A manual choice is locked so
//! enrichment refreshes cannot replace it.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::artwork::{ArtworkCache, ArtworkKey};
use crate::artwork_bridge::{
    is_episode_sidecar, item_provider_key, local_cache_key, provider_relative_path, role_from_name,
    ArtworkRole, ImageUrlPolicy, ALLOWED_IMAGE_HOSTS,
};
use crate::artwork_scan;
use crate::library::LibraryItem;
use crate::metadata::ProviderMetadata;
use crate::player::path_key;

/// Cap on the visible candidates for one role after deduplication.
pub const MAX_CANDIDATES_PER_ROLE: usize = 24;
const MAX_SIDECARS: usize = 8;
const MAX_LABEL_CHARS: usize = 80;
const MAX_URL_LEN: usize = 1024;

/// Lower-priority sources are shown after higher ones; discovery order within
/// a source is preserved by the stable sort in [`ArtworkChooser::collect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CandidateSource {
    Explicit,
    Sidecar,
    Cache,
    Provider,
}

impl CandidateSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Sidecar => "sidecar",
            Self::Cache => "cache",
            Self::Provider => "provider",
        }
    }

    pub fn priority(self) -> u8 {
        match self {
            Self::Explicit => 0,
            Self::Sidecar => 1,
            Self::Cache => 2,
            Self::Provider => 3,
        }
    }
}

impl std::fmt::Display for CandidateSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateLocation {
    Local { path: PathBuf, key: ArtworkKey },
    Remote { url: String, key: ArtworkKey },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkCandidate {
    pub id: String,
    pub role: ArtworkRole,
    pub source: CandidateSource,
    pub location: CandidateLocation,
    /// Short, sanitized text safe to render in a chooser.
    pub label: String,
    /// Optional, caller-supplied preview path; not fetched or decoded here.
    pub thumbnail: Option<PathBuf>,
    /// Optional, caller-supplied source dimensions.
    pub dimensions: Option<(u32, u32)>,
}

impl ArtworkCandidate {
    pub fn path(&self) -> Option<&Path> {
        match &self.location {
            CandidateLocation::Local { path, .. } => Some(path),
            CandidateLocation::Remote { .. } => None,
        }
    }

    pub fn url(&self) -> Option<&str> {
        match &self.location {
            CandidateLocation::Remote { url, .. } => Some(url),
            CandidateLocation::Local { .. } => None,
        }
    }

    pub fn key(&self) -> &ArtworkKey {
        match &self.location {
            CandidateLocation::Local { key, .. } | CandidateLocation::Remote { key, .. } => key,
        }
    }
}

/// Hints attached after collection; labels are sanitized before storage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CandidateDisplay {
    pub label: Option<String>,
    pub thumbnail: Option<PathBuf>,
    pub dimensions: Option<(u32, u32)>,
}

pub struct ChooserInput<'a> {
    pub item: &'a LibraryItem,
    pub provider: Option<&'a ProviderMetadata>,
    pub policy: Option<&'a ImageUrlPolicy>,
    pub cache: &'a ArtworkCache,
    /// Local paths must resolve inside one of these roots. The item's folder
    /// and the cache root are always allowed in addition.
    pub roots: &'a [PathBuf],
}

/// Intent for the layer that owns I/O. No variant performs any work here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtworkPlan {
    /// Fetch `url` off-thread and store the bytes with `cache.store(&key, ..)`.
    Download {
        role: ArtworkRole,
        url: String,
        key: ArtworkKey,
    },
    /// Copy a local file into the artwork cache under `key`.
    CopyLocal {
        role: ArtworkRole,
        path: PathBuf,
        key: ArtworkKey,
    },
    /// Write an explicit/NFO path into the item's local artwork metadata.
    SetLocalArtwork { role: ArtworkRole, path: PathBuf },
    /// Remove the role's artwork selection.
    Clear { role: ArtworkRole },
}

#[derive(Debug, Clone, Default)]
pub struct ArtworkChooser {
    candidates: HashMap<ArtworkRole, Vec<ArtworkCandidate>>,
    selection: HashMap<ArtworkRole, ArtworkCandidate>,
    locked: HashSet<ArtworkRole>,
}

/// Accept only the three roles the chooser can plan for.
pub fn parse_role(value: &str) -> Result<ArtworkRole, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "poster" => Ok(ArtworkRole::Poster),
        "fanart" => Ok(ArtworkRole::Fanart),
        "thumb" => Ok(ArtworkRole::Thumb),
        other => Err(format!("unsupported artwork role: {other}")),
    }
}

/// Collapse control characters and whitespace, and bound length for display.
pub fn safe_label(value: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in value.chars() {
        if ch.is_control() {
            continue;
        }
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        if out.chars().count() >= MAX_LABEL_CHARS {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "Artwork".to_owned()
    } else {
        out
    }
}

/// Validate a full provider image URL against the HTTPS host and image-path
/// rules shared with `ImageUrlPolicy`.
pub fn validate_provider_url(url: &str) -> Result<(), String> {
    let invalid = || format!("invalid provider artwork URL: {url}");
    if url.is_empty()
        || url.len() > MAX_URL_LEN
        || url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(invalid());
    }
    let (scheme, rest) = url.split_once("://").ok_or_else(invalid)?;
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid());
    }
    let (authority, path) = rest.split_once('/').ok_or_else(invalid)?;
    if authority.is_empty()
        || authority.contains(['@', ':', '\\'])
        || !ALLOWED_IMAGE_HOSTS
            .iter()
            .any(|host| authority.eq_ignore_ascii_case(host))
    {
        return Err(invalid());
    }
    if path.is_empty()
        || path.contains(['?', '#', '%', '\\'])
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || path
            .chars()
            .any(|ch| !ch.is_ascii_alphanumeric() && !matches!(ch, '/' | '-' | '_' | '.'))
    {
        return Err(invalid());
    }
    if !artwork_scan::is_image(Path::new(path)) {
        return Err(invalid());
    }
    Ok(())
}

/// Validate a local artwork path: it must be an existing image inside an
/// allowed root. Returns the cache key derived from its canonical path.
pub fn validate_local_path(path: &Path, roots: &[PathBuf]) -> Result<ArtworkKey, String> {
    if !path.is_file() {
        return Err(format!("artwork path is not a file: {}", path.display()));
    }
    if !artwork_scan::is_image(path) {
        return Err(format!("artwork path is not an image: {}", path.display()));
    }
    if !contained(path, roots) {
        return Err(format!(
            "artwork path is outside allowed roots: {}",
            path.display()
        ));
    }
    Ok(local_cache_key(path))
}

fn contained(path: &Path, roots: &[PathBuf]) -> bool {
    let Ok(canonical) = fs::canonicalize(path) else {
        return false;
    };
    let canonical_key = path_key(&canonical);
    roots.iter().any(|root| {
        let root = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        let root_key = path_key(&root);
        canonical_key == root_key || canonical_key.starts_with(&format!("{root_key}\u{0}"))
    })
}

fn identity(location: &CandidateLocation) -> String {
    match location {
        CandidateLocation::Local { path, .. } => {
            let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            format!("local:{}", path_key(&canonical))
        }
        CandidateLocation::Remote { url, .. } => format!("remote:{url}"),
    }
}

fn make_candidate(
    role: ArtworkRole,
    source: CandidateSource,
    location: CandidateLocation,
) -> ArtworkCandidate {
    let seed = match &location {
        CandidateLocation::Local { path, .. } => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string()),
        CandidateLocation::Remote { url, .. } => url.rsplit('/').next().unwrap_or(url).to_owned(),
    };
    ArtworkCandidate {
        id: format!("{}:{}", source.as_str(), identity(&location)),
        role,
        source,
        location,
        label: safe_label(&seed),
        thumbnail: None,
        dimensions: None,
    }
}

fn push_candidate(
    list: &mut Vec<ArtworkCandidate>,
    seen: &mut HashSet<String>,
    candidate: ArtworkCandidate,
) {
    if seen.insert(identity(&candidate.location)) {
        list.push(candidate);
    }
}

impl ArtworkChooser {
    /// Replace the candidate lists while keeping selections and locks. Invalid
    /// paths, hosts and extensions are skipped rather than aborting discovery.
    pub fn collect(&mut self, input: &ChooserInput<'_>) {
        let mut roots = input.roots.to_vec();
        if let Some(parent) = input
            .item
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            roots.push(parent.to_path_buf());
        }
        roots.push(input.cache.root().to_path_buf());

        for role in ArtworkRole::ALL {
            let mut list = Vec::new();
            let mut seen = HashSet::new();

            for path in input
                .item
                .metadata
                .artwork
                .iter()
                .take(MAX_CANDIDATES_PER_ROLE)
            {
                if role_from_name(path) != role {
                    continue;
                }
                let Ok(key) = validate_local_path(path, &roots) else {
                    continue;
                };
                push_candidate(
                    &mut list,
                    &mut seen,
                    make_candidate(
                        role,
                        CandidateSource::Explicit,
                        CandidateLocation::Local {
                            path: path.clone(),
                            key,
                        },
                    ),
                );
            }

            if let Ok(scan) = artwork_scan::discover(&input.item.path) {
                for art in scan.artwork.into_iter().take(MAX_SIDECARS) {
                    if !role.matches_kind(art.kind) || is_episode_sidecar(&art.path) {
                        continue;
                    }
                    let Ok(key) = validate_local_path(&art.path, &roots) else {
                        continue;
                    };
                    push_candidate(
                        &mut list,
                        &mut seen,
                        make_candidate(
                            role,
                            CandidateSource::Sidecar,
                            CandidateLocation::Local {
                                path: art.path,
                                key,
                            },
                        ),
                    );
                }
            }

            if let Some(key) = item_provider_key(input.item, input.provider, role) {
                if let Ok(Some(path)) = input.cache.get(&key) {
                    if validate_local_path(&path, &roots).is_ok() {
                        push_candidate(
                            &mut list,
                            &mut seen,
                            make_candidate(
                                role,
                                CandidateSource::Cache,
                                CandidateLocation::Local {
                                    path,
                                    key: key.clone(),
                                },
                            ),
                        );
                    }
                }
                if let (Some(provider), Some(policy)) = (input.provider, input.policy) {
                    if let Some(relative) = provider_relative_path(provider, role) {
                        if let Ok(url) = policy.map(relative, role) {
                            if validate_provider_url(&url).is_ok() {
                                push_candidate(
                                    &mut list,
                                    &mut seen,
                                    make_candidate(
                                        role,
                                        CandidateSource::Provider,
                                        CandidateLocation::Remote { url, key },
                                    ),
                                );
                            }
                        }
                    }
                }
            }

            list.sort_by_key(|candidate| candidate.source.priority());
            list.truncate(MAX_CANDIDATES_PER_ROLE);
            self.candidates.insert(role, list);
        }
    }

    pub fn candidates(&self, role: ArtworkRole) -> &[ArtworkCandidate] {
        self.candidates
            .get(&role)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Attach optional display hints to a collected candidate.
    pub fn set_display(
        &mut self,
        role: ArtworkRole,
        id: &str,
        display: CandidateDisplay,
    ) -> Result<(), String> {
        if let Some(thumbnail) = &display.thumbnail {
            if !artwork_scan::is_image(thumbnail) {
                return Err(format!(
                    "thumbnail is not an image: {}",
                    thumbnail.display()
                ));
            }
        }
        let candidate = self
            .candidates
            .get_mut(&role)
            .and_then(|list| list.iter_mut().find(|candidate| candidate.id == id))
            .ok_or_else(|| format!("unknown {role} candidate: {id}"))?;
        if let Some(label) = display.label {
            candidate.label = safe_label(&label);
        }
        candidate.thumbnail = display.thumbnail;
        candidate.dimensions = display.dimensions;
        Ok(())
    }

    /// Select a candidate. A manual choice is locked immediately so an
    /// enrichment refresh cannot replace it.
    pub fn choose(&mut self, role: ArtworkRole, id: &str) -> Result<(), String> {
        let chosen = self
            .candidates
            .get(&role)
            .and_then(|list| list.iter().find(|candidate| candidate.id == id))
            .cloned()
            .ok_or_else(|| format!("unknown {role} candidate: {id}"))?;
        self.selection.insert(role, chosen);
        self.locked.insert(role);
        Ok(())
    }

    pub fn lock(&mut self, role: ArtworkRole) {
        self.locked.insert(role);
    }

    pub fn unlock(&mut self, role: ArtworkRole) {
        self.locked.remove(&role);
    }

    pub fn is_locked(&self, role: ArtworkRole) -> bool {
        self.locked.contains(&role)
    }

    /// Drop the selection and its lock for one role; candidates remain.
    pub fn clear(&mut self, role: ArtworkRole) {
        self.selection.remove(&role);
        self.locked.remove(&role);
    }

    /// Drop every selection, lock and candidate.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn selection(&self, role: ArtworkRole) -> Option<&ArtworkCandidate> {
        self.selection.get(&role)
    }

    /// The explicitly chosen candidate, or the highest-priority candidate.
    pub fn effective(&self, role: ArtworkRole) -> Option<&ArtworkCandidate> {
        self.selection
            .get(&role)
            .or_else(|| self.candidates.get(&role).and_then(|list| list.first()))
    }

    /// Enrichment entry point: pick the best candidate unless a manual choice
    /// is locked. Returns false when there is nothing to apply.
    pub fn auto_select(&mut self, role: ArtworkRole) -> bool {
        if self.locked.contains(&role) {
            return false;
        }
        let Some(best) = self
            .candidates
            .get(&role)
            .and_then(|list| list.first())
            .cloned()
        else {
            return false;
        };
        self.selection.insert(role, best);
        true
    }

    /// Plan the I/O needed by the effective candidate.
    pub fn plan(&self, role: ArtworkRole) -> Option<ArtworkPlan> {
        let chosen = self.effective(role)?;
        match &chosen.location {
            CandidateLocation::Remote { url, key } => Some(ArtworkPlan::Download {
                role,
                url: url.clone(),
                key: key.clone(),
            }),
            CandidateLocation::Local { path, key } => Some(match chosen.source {
                CandidateSource::Explicit => ArtworkPlan::SetLocalArtwork {
                    role,
                    path: path.clone(),
                },
                _ => ArtworkPlan::CopyLocal {
                    role,
                    path: path.clone(),
                    key: key.clone(),
                },
            }),
        }
    }

    pub fn clear_plan(role: ArtworkRole) -> ArtworkPlan {
        ArtworkPlan::Clear { role }
    }

    /// Validate an explicit/NFO artwork path, make it the locked choice, and
    /// return the plan for writing it to local metadata.
    pub fn set_local_artwork(
        &mut self,
        role: ArtworkRole,
        path: &Path,
        roots: &[PathBuf],
    ) -> Result<ArtworkPlan, String> {
        let key = validate_local_path(path, roots)?;
        let candidate = make_candidate(
            role,
            CandidateSource::Explicit,
            CandidateLocation::Local {
                path: path.to_path_buf(),
                key,
            },
        );
        let list = self.candidates.entry(role).or_default();
        list.retain(|existing| identity(&existing.location) != identity(&candidate.location));
        list.insert(0, candidate.clone());
        list.truncate(MAX_CANDIDATES_PER_ROLE);
        self.selection.insert(role, candidate);
        self.locked.insert(role);
        Ok(ArtworkPlan::SetLocalArtwork {
            role,
            path: path.to_path_buf(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artwork_bridge::provider_cache_key;
    use crate::library::{LocalMetadata, MediaKind, SidecarContext};
    use crate::metadata::tmdb::ImageConfiguration;
    use crate::metadata::{ExternalId, MediaKind as ProviderKind, ProviderId};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "nova-chooser-{label}-{}-{id}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, b"image").unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn item(path: &Path, artwork: Vec<PathBuf>, ids: Vec<(String, String)>) -> LibraryItem {
        LibraryItem {
            path: path.to_path_buf(),
            kind: MediaKind::Movie,
            metadata: LocalMetadata {
                artwork,
                provider_ids: ids,
                ..Default::default()
            },
            metadata_issue: None,
            sidecars: SidecarContext::default(),
        }
    }

    fn provider() -> ProviderMetadata {
        ProviderMetadata {
            external_id: ExternalId::new(ProviderId::Tmdb, ProviderKind::Movie, "603"),
            title: None,
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            poster_path: Some("/matrix.jpg".into()),
            backdrop_path: Some("/matrix-backdrop.jpg".into()),
        }
    }

    fn policy() -> ImageUrlPolicy {
        ImageUrlPolicy::from_tmdb(&ImageConfiguration {
            base_url: "http://image.tmdb.org/t/p/".into(),
            secure_base_url: "https://image.tmdb.org/t/p/".into(),
            poster_sizes: vec!["w92".into(), "w342".into(), "w500".into()],
            backdrop_sizes: vec!["w300".into(), "w780".into()],
        })
        .unwrap()
    }

    fn input<'a>(
        item: &'a LibraryItem,
        provider: Option<&'a ProviderMetadata>,
        policy: Option<&'a ImageUrlPolicy>,
        cache: &'a ArtworkCache,
        roots: &'a [PathBuf],
    ) -> ChooserInput<'a> {
        ChooserInput {
            item,
            provider,
            policy,
            cache,
            roots,
        }
    }

    fn sources(chooser: &ArtworkChooser, role: ArtworkRole) -> Vec<CandidateSource> {
        chooser.candidates(role).iter().map(|c| c.source).collect()
    }

    #[test]
    fn candidates_are_priority_sorted_and_deduplicated() {
        let temp = TempDir::new("order");
        let media = temp.write("Movie.mkv");
        let explicit = temp.write("Movie-poster.jpg");
        let generic = temp.write("poster.jpg");
        temp.write("fanart.jpg");
        let provider = provider();
        let policy = policy();
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let key = provider_cache_key(&provider.external_id, ArtworkRole::Poster);
        fs::create_dir_all(cache.root()).unwrap();
        fs::write(
            cache.root().join(format!("{}.png", key.file_stem())),
            b"png",
        )
        .unwrap();

        // The generic path appears in both NFO metadata and sidecar discovery.
        let item = item(
            &media,
            vec![explicit.clone(), generic.clone(), generic.clone()],
            vec![("tmdb".into(), "603".into())],
        );
        let mut chooser = ArtworkChooser::default();
        chooser.collect(&input(
            &item,
            Some(&provider),
            Some(&policy),
            &cache,
            std::slice::from_ref(&temp.0),
        ));

        assert_eq!(
            sources(&chooser, ArtworkRole::Poster),
            vec![
                CandidateSource::Explicit,
                CandidateSource::Explicit,
                CandidateSource::Cache,
                CandidateSource::Provider,
            ]
        );
        assert_eq!(
            chooser.candidates(ArtworkRole::Poster)[0].path(),
            Some(explicit.as_path())
        );
        assert_eq!(
            chooser.candidates(ArtworkRole::Poster)[1].path(),
            Some(generic.as_path())
        );
        assert_eq!(
            sources(&chooser, ArtworkRole::Fanart),
            vec![CandidateSource::Sidecar, CandidateSource::Provider]
        );
        // TMDB has no dedicated thumb image, so provider posters fill that role.
        assert_eq!(
            sources(&chooser, ArtworkRole::Thumb),
            vec![CandidateSource::Provider]
        );
    }

    #[test]
    fn choose_lock_and_reset() {
        let temp = TempDir::new("choose");
        let media = temp.write("Movie.mkv");
        temp.write("Movie-poster.jpg");
        temp.write("poster.jpg");
        let item = item(&media, vec![], vec![]);
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let mut chooser = ArtworkChooser::default();
        chooser.collect(&input(
            &item,
            None,
            None,
            &cache,
            std::slice::from_ref(&temp.0),
        ));

        let ids: Vec<String> = chooser
            .candidates(ArtworkRole::Poster)
            .iter()
            .map(|candidate| candidate.id.clone())
            .collect();
        chooser.choose(ArtworkRole::Poster, &ids[1]).unwrap();
        assert_eq!(chooser.selection(ArtworkRole::Poster).unwrap().id, ids[1]);
        assert!(chooser.is_locked(ArtworkRole::Poster));
        assert!(!chooser.auto_select(ArtworkRole::Poster));
        assert_eq!(chooser.selection(ArtworkRole::Poster).unwrap().id, ids[1]);

        chooser.unlock(ArtworkRole::Poster);
        assert!(chooser.auto_select(ArtworkRole::Poster));
        assert_eq!(chooser.selection(ArtworkRole::Poster).unwrap().id, ids[0]);

        chooser.clear(ArtworkRole::Poster);
        assert!(chooser.selection(ArtworkRole::Poster).is_none());
        assert!(!chooser.is_locked(ArtworkRole::Poster));
        assert!(!chooser.candidates(ArtworkRole::Poster).is_empty());
        assert_eq!(
            ArtworkChooser::clear_plan(ArtworkRole::Poster),
            ArtworkPlan::Clear {
                role: ArtworkRole::Poster
            }
        );

        chooser.reset();
        assert!(chooser.candidates(ArtworkRole::Poster).is_empty());
        assert!(chooser.effective(ArtworkRole::Poster).is_none());
        assert!(chooser.plan(ArtworkRole::Poster).is_none());
        assert_eq!(parse_role("fanart"), Ok(ArtworkRole::Fanart));
        assert!(parse_role("backdrop").is_err());
        assert!(chooser.choose(ArtworkRole::Poster, &ids[0]).is_err());
    }

    #[test]
    fn provider_url_candidate_plans_a_download_with_key() {
        let temp = TempDir::new("download");
        let media = temp.write("Movie.mkv");
        let item = item(&media, vec![], vec![("tmdb".into(), "603".into())]);
        let provider = provider();
        let policy = policy();
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let mut chooser = ArtworkChooser::default();
        chooser.collect(&input(
            &item,
            Some(&provider),
            Some(&policy),
            &cache,
            std::slice::from_ref(&temp.0),
        ));

        let candidate = chooser
            .candidates(ArtworkRole::Poster)
            .iter()
            .find(|candidate| candidate.source == CandidateSource::Provider)
            .unwrap()
            .clone();
        chooser.choose(ArtworkRole::Poster, &candidate.id).unwrap();
        assert_eq!(
            chooser.plan(ArtworkRole::Poster),
            Some(ArtworkPlan::Download {
                role: ArtworkRole::Poster,
                url: "https://image.tmdb.org/t/p/w500/matrix.jpg".into(),
                key: provider_cache_key(&provider.external_id, ArtworkRole::Poster),
            })
        );
    }

    #[test]
    fn local_paths_plan_a_copy_or_an_explicit_set() {
        let temp = TempDir::new("local");
        let media = temp.write("Movie.mkv");
        let sidecar = temp.write("poster.jpg");
        let explicit = temp.write("chosen-poster.jpg");
        let item = item(&media, vec![], vec![]);
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let mut chooser = ArtworkChooser::default();
        chooser.collect(&input(
            &item,
            None,
            None,
            &cache,
            std::slice::from_ref(&temp.0),
        ));
        let sidecar_id = chooser.candidates(ArtworkRole::Poster)[0].id.clone();
        chooser.choose(ArtworkRole::Poster, &sidecar_id).unwrap();
        assert_eq!(
            chooser.plan(ArtworkRole::Poster),
            Some(ArtworkPlan::CopyLocal {
                role: ArtworkRole::Poster,
                path: sidecar.clone(),
                key: local_cache_key(&sidecar),
            })
        );

        assert_eq!(
            chooser
                .set_local_artwork(
                    ArtworkRole::Poster,
                    &explicit,
                    std::slice::from_ref(&temp.0)
                )
                .unwrap(),
            ArtworkPlan::SetLocalArtwork {
                role: ArtworkRole::Poster,
                path: explicit.clone(),
            }
        );
        assert!(chooser.is_locked(ArtworkRole::Poster));
        assert_eq!(
            chooser.plan(ArtworkRole::Poster),
            Some(ArtworkPlan::SetLocalArtwork {
                role: ArtworkRole::Poster,
                path: explicit,
            })
        );
    }

    #[test]
    fn invalid_hosts_and_extensions_are_rejected() {
        let valid = "https://image.tmdb.org/t/p/w500/poster.jpg";
        assert!(validate_provider_url(valid).is_ok());
        for url in [
            "http://image.tmdb.org/t/p/w500/poster.jpg",
            "https://evil.example/poster.jpg",
            "https://user@image.tmdb.org/poster.jpg",
            "https://image.tmdb.org:443/poster.jpg",
            "https://image.tmdb.org/t/p/../poster.jpg",
            "https://image.tmdb.org/t/p/poster.jpg?size=1",
            "https://image.tmdb.org/t/p/poster.txt",
            "image.tmdb.org/t/p/poster.jpg",
        ] {
            assert!(validate_provider_url(url).is_err(), "{url}");
        }
        assert!(ImageUrlPolicy::new("https://evil.example/t/p/", vec![], vec![]).is_err());

        let temp = TempDir::new("invalid");
        let media = temp.write("Movie.mkv");
        let bad_policy = ImageUrlPolicy::new(
            "https://image.tmdb.org/t/p",
            vec!["w500".into()],
            vec!["w780".into()],
        )
        .unwrap();
        // The policy rejects a provider path that is not root-relative.
        let mut wrong_path = provider();
        wrong_path.poster_path = Some("https://evil.example/poster.jpg".into());
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let item = item(&media, vec![], vec![]);
        let mut chooser = ArtworkChooser::default();
        chooser.collect(&input(
            &item,
            Some(&wrong_path),
            Some(&bad_policy),
            &cache,
            std::slice::from_ref(&temp.0),
        ));
        assert!(!chooser
            .candidates(ArtworkRole::Poster)
            .iter()
            .any(|candidate| candidate.source == CandidateSource::Provider));
        let not_image = temp.write("poster.txt");
        assert!(validate_local_path(&not_image, std::slice::from_ref(&temp.0)).is_err());
        assert!(chooser
            .set_local_artwork(
                ArtworkRole::Poster,
                &not_image,
                std::slice::from_ref(&temp.0)
            )
            .is_err());
    }

    #[test]
    fn local_paths_must_be_contained_in_an_allowed_root() {
        let temp = TempDir::new("containment");
        let library = temp.0.join("library");
        let outside = temp.0.join("outside");
        fs::create_dir_all(&library).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let media = library.join("Movie.mkv");
        fs::write(&media, b"media").unwrap();
        let inside = library.join("Movie-poster.jpg");
        fs::write(&inside, b"image").unwrap();
        let escaped = outside.join("poster.jpg");
        fs::write(&escaped, b"image").unwrap();

        assert!(validate_local_path(&inside, std::slice::from_ref(&library)).is_ok());
        assert!(validate_local_path(&escaped, std::slice::from_ref(&library)).is_err());
        let alias = library.join("sub").join("..").join("Movie-poster.jpg");
        fs::create_dir(library.join("sub")).unwrap();
        assert!(validate_local_path(&alias, std::slice::from_ref(&library)).is_ok());

        let item = item(&media, vec![escaped.clone()], vec![]);
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let mut chooser = ArtworkChooser::default();
        chooser.collect(&input(
            &item,
            None,
            None,
            &cache,
            std::slice::from_ref(&library),
        ));
        assert!(!chooser
            .candidates(ArtworkRole::Poster)
            .iter()
            .any(|candidate| candidate.path() == Some(escaped.as_path())));
    }

    #[test]
    fn locked_manual_choice_survives_enrichment_refresh() {
        let temp = TempDir::new("lock");
        let media = temp.write("Movie.mkv");
        temp.write("poster.jpg");
        let mut item = item(&media, vec![], vec![]);
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let mut chooser = ArtworkChooser::default();
        chooser.collect(&input(
            &item,
            None,
            None,
            &cache,
            std::slice::from_ref(&temp.0),
        ));
        assert!(chooser.auto_select(ArtworkRole::Poster));
        let sidecar_id = chooser.candidates(ArtworkRole::Poster)[0].id.clone();
        chooser.choose(ArtworkRole::Poster, &sidecar_id).unwrap();

        let explicit = temp.write("Movie-poster.jpg");
        item.metadata.artwork = vec![explicit.clone()];
        chooser.collect(&input(
            &item,
            None,
            None,
            &cache,
            std::slice::from_ref(&temp.0),
        ));
        assert_eq!(
            sources(&chooser, ArtworkRole::Poster),
            vec![CandidateSource::Explicit, CandidateSource::Sidecar]
        );
        assert!(!chooser.auto_select(ArtworkRole::Poster));
        assert_eq!(
            chooser.selection(ArtworkRole::Poster).unwrap().id,
            sidecar_id
        );

        chooser.unlock(ArtworkRole::Poster);
        assert!(chooser.auto_select(ArtworkRole::Poster));
        assert_eq!(
            chooser.plan(ArtworkRole::Poster),
            Some(ArtworkPlan::SetLocalArtwork {
                role: ArtworkRole::Poster,
                path: explicit,
            })
        );
    }

    #[test]
    fn display_hints_are_sanitized_and_capped() {
        let temp = TempDir::new("display");
        let media = temp.write("Movie.mkv");
        temp.write("poster.jpg");
        let thumbnail = temp.write("thumb.jpg");
        let item = item(&media, vec![], vec![]);
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let mut chooser = ArtworkChooser::default();
        chooser.collect(&input(
            &item,
            None,
            None,
            &cache,
            std::slice::from_ref(&temp.0),
        ));
        let id = chooser.candidates(ArtworkRole::Poster)[0].id.clone();
        let messy = format!("Bad\r\nName\u{0007}{}", "x".repeat(120));
        chooser
            .set_display(
                ArtworkRole::Poster,
                &id,
                CandidateDisplay {
                    label: Some(messy),
                    thumbnail: Some(thumbnail.clone()),
                    dimensions: Some((300, 450)),
                },
            )
            .unwrap();
        let candidate = chooser.candidates(ArtworkRole::Poster)[0].clone();
        assert_eq!(candidate.label, format!("BadName{}", "x".repeat(73)));
        assert_eq!(candidate.thumbnail, Some(thumbnail));
        assert_eq!(candidate.dimensions, Some((300, 450)));
        assert_eq!(safe_label("\n\t"), "Artwork");
        let bad = temp.write("thumb.txt");
        assert!(chooser
            .set_display(
                ArtworkRole::Poster,
                &id,
                CandidateDisplay {
                    thumbnail: Some(bad),
                    ..Default::default()
                },
            )
            .is_err());
        assert!(chooser
            .set_display(ArtworkRole::Poster, "missing", CandidateDisplay::default(),)
            .is_err());
    }

    #[test]
    fn candidates_are_bounded_per_role() {
        let temp = TempDir::new("bounded");
        let media = temp.write("Movie.mkv");
        let mut artwork = Vec::new();
        for index in 0..MAX_CANDIDATES_PER_ROLE * 2 {
            artwork.push(temp.write(&format!("art{index}-poster.jpg")));
        }
        let item = item(&media, artwork, vec![]);
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let mut chooser = ArtworkChooser::default();
        chooser.collect(&input(
            &item,
            None,
            None,
            &cache,
            std::slice::from_ref(&temp.0),
        ));
        assert_eq!(
            chooser.candidates(ArtworkRole::Poster).len(),
            MAX_CANDIDATES_PER_ROLE
        );
    }
}
