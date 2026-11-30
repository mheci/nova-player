//! UI-free artwork resolution for library items.
//!
//! For one role (poster, fanart/backdrop, thumb) the resolver walks a fixed
//! precedence: explicit NFO/local paths, local sidecar discovery, a cached
//! provider thumbnail, a validated provider-relative URL, then a placeholder.
//! It never decodes images, performs HTTP, parses NFO or touches the database.
//! A `Url` result is a plan for the network/artwork layer, which fetches the
//! bytes and stores them under the returned key before resolving again.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::artwork::{ArtworkCache, ArtworkKey};
use crate::artwork_scan::{self, ArtworkKind, ArtworkScope};
use crate::library::{self, LibraryItem, MediaKind};
use crate::metadata::tmdb::ImageConfiguration;
use crate::metadata::{ExternalId, MediaKind as ProviderKind, ProviderId, ProviderMetadata};

const MAX_EXPLICIT_CANDIDATES: usize = 16;
const MAX_SIDECAR_CANDIDATES: usize = 8;
const MAX_PROVIDER_IDS: usize = 4;
const MAX_PROVIDER_PATH_LEN: usize = 512;
pub(crate) const ALLOWED_IMAGE_HOSTS: &[&str] = &["image.tmdb.org"];

/// `fanart` and TMDB `backdrop` are the same role; both accept either kind of
/// sidecar. TMDB has no separate thumb image, so thumbs use poster paths/sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArtworkRole {
    Poster,
    Fanart,
    Thumb,
}

impl ArtworkRole {
    pub const ALL: [Self; 3] = [Self::Poster, Self::Fanart, Self::Thumb];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Poster => "poster",
            Self::Fanart => "fanart",
            Self::Thumb => "thumb",
        }
    }

    pub fn matches_kind(self, kind: ArtworkKind) -> bool {
        match self {
            Self::Poster => kind == ArtworkKind::Poster,
            Self::Fanart => matches!(kind, ArtworkKind::Fanart | ArtworkKind::Backdrop),
            Self::Thumb => kind == ArtworkKind::Thumb,
        }
    }
}

impl fmt::Display for ArtworkRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkSource {
    Explicit,
    Sidecar,
    Cache,
    Provider,
    Placeholder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtworkResolution {
    File {
        role: ArtworkRole,
        source: ArtworkSource,
        path: PathBuf,
        key: ArtworkKey,
    },
    Url {
        role: ArtworkRole,
        url: String,
        key: ArtworkKey,
    },
    Placeholder {
        role: ArtworkRole,
    },
}

impl ArtworkResolution {
    pub fn role(&self) -> ArtworkRole {
        match self {
            Self::File { role, .. } | Self::Url { role, .. } | Self::Placeholder { role } => *role,
        }
    }

    pub fn source(&self) -> ArtworkSource {
        match self {
            Self::File { source, .. } => *source,
            Self::Url { .. } => ArtworkSource::Provider,
            Self::Placeholder { .. } => ArtworkSource::Placeholder,
        }
    }

    pub fn file(&self) -> Option<&Path> {
        match self {
            Self::File { path, .. } => Some(path),
            _ => None,
        }
    }

    pub fn url(&self) -> Option<&str> {
        match self {
            Self::Url { url, .. } => Some(url),
            _ => None,
        }
    }

    pub fn key(&self) -> Option<&ArtworkKey> {
        match self {
            Self::File { key, .. } | Self::Url { key, .. } => Some(key),
            Self::Placeholder { .. } => None,
        }
    }
}

pub struct ArtworkRequest<'a> {
    pub item: &'a LibraryItem,
    pub role: ArtworkRole,
    pub provider: Option<&'a ProviderMetadata>,
    pub policy: Option<&'a ImageUrlPolicy>,
    pub cache: &'a ArtworkCache,
}

/// Validated subset of TMDB image configuration: one HTTPS host and the size
/// allowlists for posters/backdrops. Construction rejects foreign bases early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageUrlPolicy {
    secure_base_url: String,
    poster_sizes: Vec<String>,
    backdrop_sizes: Vec<String>,
}

impl ImageUrlPolicy {
    pub fn new(
        secure_base_url: impl Into<String>,
        poster_sizes: Vec<String>,
        backdrop_sizes: Vec<String>,
    ) -> Result<Self, String> {
        Ok(Self {
            secure_base_url: validate_base_url(&secure_base_url.into())?,
            poster_sizes,
            backdrop_sizes,
        })
    }

    pub fn from_tmdb(config: &ImageConfiguration) -> Result<Self, String> {
        Self::new(
            &config.secure_base_url,
            config.poster_sizes.clone(),
            config.backdrop_sizes.clone(),
        )
    }

    /// Map a provider-relative path to a URL on the configured image host.
    pub fn map(&self, provider_path: &str, role: ArtworkRole) -> Result<String, String> {
        let path = validate_provider_path(provider_path)?;
        let size = self
            .select_size(role)
            .ok_or_else(|| format!("no allowed {role} size in provider image configuration"))?;
        Ok(format!("{}/{size}/{path}", self.secure_base_url))
    }

    fn select_size(&self, role: ArtworkRole) -> Option<&str> {
        let (allowed, preference): (&[String], &[&str]) = match role {
            ArtworkRole::Poster => (
                &self.poster_sizes,
                &["w500", "w342", "w185", "w92", "original"],
            ),
            ArtworkRole::Fanart => (&self.backdrop_sizes, &["w780", "w300", "original"]),
            ArtworkRole::Thumb => (
                &self.poster_sizes,
                &["w92", "w185", "w342", "w500", "original"],
            ),
        };
        preference
            .iter()
            .find(|size| allowed.iter().any(|candidate| candidate == **size))
            .copied()
            .or_else(|| allowed.first().map(String::as_str))
    }
}

fn validate_base_url(base: &str) -> Result<String, String> {
    let (scheme, rest) = base
        .split_once("://")
        .ok_or_else(|| format!("invalid provider image base URL: {base}"))?;
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(format!("provider image base URL must be HTTPS: {base}"));
    }
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains(['@', ':']) {
        return Err(format!("invalid provider image host: {base}"));
    }
    let Some(host) = ALLOWED_IMAGE_HOSTS
        .iter()
        .find(|allowed| authority.eq_ignore_ascii_case(allowed))
    else {
        return Err(format!("provider image host is not allowed: {authority}"));
    };
    if path.trim_end_matches('/') != "/t/p" {
        return Err(format!("unexpected provider image base path: {path}"));
    }
    Ok(format!("https://{host}/t/p"))
}

fn validate_provider_path(value: &str) -> Result<&str, String> {
    if value.is_empty() || value.len() > MAX_PROVIDER_PATH_LEN {
        return Err("provider artwork path has invalid length".into());
    }
    if !value.starts_with('/') || value.starts_with("//") {
        return Err(format!(
            "provider artwork path must be root-relative: {value}"
        ));
    }
    if value.chars().any(|ch| {
        ch.is_control() || ch.is_whitespace() || matches!(ch, '\\' | '?' | '#' | '%' | ':' | '@')
    }) {
        return Err(format!(
            "provider artwork path has unsafe characters: {value}"
        ));
    }
    let path = &value[1..];
    if path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(format!("provider artwork path is not normalized: {value}"));
    }
    if !artwork_scan::is_image(Path::new(value)) {
        return Err(format!("provider artwork path is not an image: {value}"));
    }
    Ok(path)
}

/// Provider cache keys use provider/kind-scoped-id/role; local keys use a
/// canonical path. TMDB movie and TV IDs can overlap, so kind is part of the id.
pub fn provider_cache_key(external_id: &ExternalId, role: ArtworkRole) -> ArtworkKey {
    let provider = match external_id.provider {
        ProviderId::Tmdb => "tmdb",
        ProviderId::Tvdb => "tvdb",
    };
    let kind = match external_id.kind {
        ProviderKind::Movie => "movie",
        ProviderKind::Tv => "tv",
    };
    ArtworkKey::provider(
        provider,
        format!("{kind}:{}", external_id.value),
        role.as_str(),
    )
}

pub fn local_cache_key(path: &Path) -> ArtworkKey {
    ArtworkKey::local(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

pub(crate) fn item_provider_key(
    item: &LibraryItem,
    provider: Option<&ProviderMetadata>,
    role: ArtworkRole,
) -> Option<ArtworkKey> {
    if let Some(provider) = provider {
        return Some(provider_cache_key(&provider.external_id, role));
    }
    item.metadata
        .provider_ids
        .iter()
        .take(MAX_PROVIDER_IDS)
        .find(|(name, id)| !name.trim().is_empty() && !id.trim().is_empty())
        .map(|(name, id)| {
            let kind = if item.kind == MediaKind::Episode {
                "tv"
            } else {
                "movie"
            };
            ArtworkKey::provider(name.trim(), format!("{kind}:{}", id.trim()), role.as_str())
        })
}

pub(crate) fn provider_relative_path(
    provider: &ProviderMetadata,
    role: ArtworkRole,
) -> Option<&str> {
    let path = match role {
        ArtworkRole::Poster | ArtworkRole::Thumb => provider.poster_path.as_deref(),
        ArtworkRole::Fanart => provider.backdrop_path.as_deref(),
    };
    path.filter(|value| !value.trim().is_empty())
}

fn valid_image_file(path: &Path) -> bool {
    path.is_file() && artwork_scan::is_image(path)
}

pub(crate) fn role_from_name(path: &Path) -> ArtworkRole {
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    let tokens: Vec<&str> = stem
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    if tokens
        .iter()
        .any(|token| matches!(*token, "fanart" | "backdrop"))
    {
        ArtworkRole::Fanart
    } else if tokens.contains(&"thumb") {
        ArtworkRole::Thumb
    } else {
        ArtworkRole::Poster
    }
}

pub(crate) fn is_episode_sidecar(path: &Path) -> bool {
    // Artwork names fuse the episode marker to a role suffix (`S01E01-poster`),
    // which `parse_name` alone reads as a movie title; test each token instead.
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| {
            stem.split(|ch: char| !ch.is_alphanumeric())
                .any(|token| library::parse_name(token).kind == MediaKind::Episode)
        })
}

fn scope_allows(scope: ArtworkScope) -> bool {
    matches!(
        scope,
        ArtworkScope::Movie | ArtworkScope::Show | ArtworkScope::Ambiguous
    )
}

/// Choose the best available artwork for one role. Candidate lists are capped,
/// and sidecar candidates are filtered by show/movie scope so one episode's art
/// cannot be served for another item.
pub fn resolve(request: &ArtworkRequest<'_>) -> ArtworkResolution {
    let role = request.role;

    for path in request
        .item
        .metadata
        .artwork
        .iter()
        .take(MAX_EXPLICIT_CANDIDATES)
    {
        if role_from_name(path) == role && valid_image_file(path) {
            return ArtworkResolution::File {
                role,
                source: ArtworkSource::Explicit,
                path: path.clone(),
                key: local_cache_key(path),
            };
        }
    }

    if let Ok(scan) = artwork_scan::discover(&request.item.path) {
        // Show-scoped scans already expose only folder art for episodes.
        if scope_allows(scan.scope) {
            for art in scan.artwork.into_iter().take(MAX_SIDECAR_CANDIDATES) {
                if role.matches_kind(art.kind)
                    && !is_episode_sidecar(&art.path)
                    && valid_image_file(&art.path)
                {
                    return ArtworkResolution::File {
                        role,
                        source: ArtworkSource::Sidecar,
                        path: art.path.clone(),
                        key: local_cache_key(&art.path),
                    };
                }
            }
        }
    }

    if let Some(key) = item_provider_key(request.item, request.provider, role) {
        if let Ok(Some(path)) = request.cache.get(&key) {
            return ArtworkResolution::File {
                role,
                source: ArtworkSource::Cache,
                path,
                key,
            };
        }
        if let (Some(provider), Some(policy)) = (request.provider, request.policy) {
            if let Some(path) = provider_relative_path(provider, role) {
                if let Ok(url) = policy.map(path, role) {
                    return ArtworkResolution::Url { role, url, key };
                }
            }
        }
    }

    ArtworkResolution::Placeholder { role }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::LocalMetadata;
    use crate::metadata::MediaKind;
    use image::codecs::png::PngEncoder;
    use image::{ColorType, ImageEncoder, RgbaImage};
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
                "nova-artwork-bridge-{label}-{}-{id}-{nanos}",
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

    fn png() -> Vec<u8> {
        let image = RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
        let mut output = Vec::new();
        PngEncoder::new(&mut output)
            .write_image(image.as_raw(), 2, 2, ColorType::Rgba8.into())
            .unwrap();
        output
    }

    fn policy() -> ImageUrlPolicy {
        ImageUrlPolicy::from_tmdb(&ImageConfiguration {
            base_url: "http://image.tmdb.org/t/p/".into(),
            secure_base_url: "https://image.tmdb.org/t/p/".into(),
            poster_sizes: vec![
                "w92".into(),
                "w342".into(),
                "w500".into(),
                "original".into(),
            ],
            backdrop_sizes: vec!["w300".into(), "w780".into(), "original".into()],
        })
        .unwrap()
    }

    fn provider(kind: MediaKind) -> ProviderMetadata {
        ProviderMetadata {
            external_id: ExternalId::new(ProviderId::Tmdb, kind, "603"),
            title: None,
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            poster_path: Some("/matrix.jpg".into()),
            backdrop_path: Some("/matrix-backdrop.jpg".into()),
        }
    }

    fn item(path: &Path, artwork: Vec<PathBuf>) -> LibraryItem {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        LibraryItem {
            path: path.to_path_buf(),
            kind: library::parse_name(&stem).kind,
            metadata: LocalMetadata {
                artwork,
                ..Default::default()
            },
            metadata_issue: None,
            sidecars: Default::default(),
        }
    }

    fn request<'a>(
        item: &'a LibraryItem,
        role: ArtworkRole,
        provider: Option<&'a ProviderMetadata>,
        policy: Option<&'a ImageUrlPolicy>,
        cache: &'a ArtworkCache,
    ) -> ArtworkRequest<'a> {
        ArtworkRequest {
            item,
            role,
            provider,
            policy,
            cache,
        }
    }

    #[test]
    fn explicit_beats_sidecar_beats_cache_beats_url_then_placeholder() {
        let temp = TempDir::new("precedence");
        let media = temp.write("Movie.mkv");
        let explicit = temp.write("Movie-poster.jpg");
        let sidecar = temp.write("poster.jpg");
        let item = item(&media, vec![explicit.clone()]);
        let provider = provider(MediaKind::Movie);
        let policy = policy();
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let key = provider_cache_key(&provider.external_id, ArtworkRole::Poster);

        let resolved = resolve(&request(
            &item,
            ArtworkRole::Poster,
            Some(&provider),
            Some(&policy),
            &cache,
        ));
        assert_eq!(
            resolved,
            ArtworkResolution::File {
                role: ArtworkRole::Poster,
                source: ArtworkSource::Explicit,
                path: explicit.clone(),
                key: local_cache_key(&explicit),
            }
        );

        fs::remove_file(&explicit).unwrap();
        let resolved = resolve(&request(
            &item,
            ArtworkRole::Poster,
            Some(&provider),
            Some(&policy),
            &cache,
        ));
        assert_eq!(resolved.source(), ArtworkSource::Sidecar);
        assert_eq!(resolved.file(), Some(sidecar.as_path()));

        fs::remove_file(&sidecar).unwrap();
        let cached = cache.store(&key, &png()).unwrap();
        let resolved = resolve(&request(
            &item,
            ArtworkRole::Poster,
            Some(&provider),
            Some(&policy),
            &cache,
        ));
        assert_eq!(
            resolved,
            ArtworkResolution::File {
                role: ArtworkRole::Poster,
                source: ArtworkSource::Cache,
                path: cached,
                key: key.clone(),
            }
        );

        let empty_cache = ArtworkCache::new(temp.0.join("empty"));
        let resolved = resolve(&request(
            &item,
            ArtworkRole::Poster,
            Some(&provider),
            Some(&policy),
            &empty_cache,
        ));
        assert_eq!(
            resolved,
            ArtworkResolution::Url {
                role: ArtworkRole::Poster,
                url: "https://image.tmdb.org/t/p/w500/matrix.jpg".into(),
                key,
            }
        );

        let resolved = resolve(&request(
            &item,
            ArtworkRole::Poster,
            None,
            None,
            &empty_cache,
        ));
        assert_eq!(
            resolved,
            ArtworkResolution::Placeholder {
                role: ArtworkRole::Poster
            }
        );
    }

    #[test]
    fn fanart_accepts_backdrop_sidecars_and_maps_backdrop_paths() {
        let temp = TempDir::new("fanart");
        let media = temp.write("Movie.mkv");
        let backdrop = temp.write("Movie-backdrop.jpg");
        let item = item(&media, vec![]);
        let provider = provider(MediaKind::Movie);
        let policy = policy();
        let cache = ArtworkCache::new(temp.0.join("cache"));

        let resolved = resolve(&request(
            &item,
            ArtworkRole::Fanart,
            Some(&provider),
            Some(&policy),
            &cache,
        ));
        assert_eq!(resolved.file(), Some(backdrop.as_path()));
        assert_eq!(resolved.source(), ArtworkSource::Sidecar);

        fs::remove_file(&backdrop).unwrap();
        let resolved = resolve(&request(
            &item,
            ArtworkRole::Fanart,
            Some(&provider),
            Some(&policy),
            &cache,
        ));
        assert_eq!(
            resolved.url(),
            Some("https://image.tmdb.org/t/p/w780/matrix-backdrop.jpg")
        );
        assert_eq!(resolved.role(), ArtworkRole::Fanart);
    }

    #[test]
    fn episodes_use_show_art_and_never_other_episodes_art() {
        let temp = TempDir::new("episodes");
        let show = temp.0.join("Show");
        fs::create_dir(&show).unwrap();
        let first = show.join("Show.S01E01.mkv");
        let second = show.join("Show.S01E02.mkv");
        fs::write(&first, b"media").unwrap();
        fs::write(&second, b"media").unwrap();
        let show_art = show.join("Show-poster.jpg");
        let first_art = show.join("Show.S01E01-poster.jpg");
        let second_art = show.join("Show.S01E02-poster.jpg");
        for path in [&show_art, &first_art, &second_art] {
            fs::write(path, b"image").unwrap();
        }

        let item = item(&first, vec![]);
        let provider = provider(MediaKind::Tv);
        let policy = policy();
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let scan = artwork_scan::discover(&first).unwrap();
        assert_eq!(scan.scope, ArtworkScope::Show);
        assert!(is_episode_sidecar(&first_art));
        assert!(!is_episode_sidecar(&show_art));

        let resolved = resolve(&request(
            &item,
            ArtworkRole::Poster,
            Some(&provider),
            Some(&policy),
            &cache,
        ));
        assert_eq!(resolved.source(), ArtworkSource::Sidecar);
        assert_eq!(resolved.file(), Some(show_art.as_path()));
        assert_ne!(resolved.file(), Some(first_art.as_path()));
        assert_ne!(resolved.file(), Some(second_art.as_path()));
    }

    #[test]
    fn foreign_urls_and_hosts_are_rejected() {
        let policy = policy();
        for path in [
            "https://evil.example/matrix.jpg",
            "http://image.tmdb.org/matrix.jpg",
            "//evil.example/matrix.jpg",
            "\\\\evil\\matrix.jpg",
            "image.tmdb.org/matrix.jpg",
        ] {
            assert!(policy.map(path, ArtworkRole::Poster).is_err(), "{path}");
        }
        for base in [
            "https://evil.example/t/p/",
            "http://image.tmdb.org/t/p/",
            "https://image.tmdb.org/evil/",
            "https://user@image.tmdb.org/t/p/",
            "https://image.tmdb.org:443/t/p/",
            "image.tmdb.org/t/p/",
        ] {
            assert!(ImageUrlPolicy::new(base, vec![], vec![]).is_err(), "{base}");
        }
    }

    #[test]
    fn traversal_and_non_image_provider_paths_are_rejected() {
        let policy = policy();
        for path in [
            "/../poster.jpg",
            "/a/../../poster.jpg",
            "/./poster.jpg",
            "/%2e%2e/poster.jpg",
            "/a\\..\\poster.jpg",
            "/a//poster.jpg",
            "/poster.jpg?size=1",
            "/poster.jpg#fragment",
            "/poster.txt",
            "",
        ] {
            assert!(policy.map(path, ArtworkRole::Poster).is_err(), "{path}");
        }
        assert!(policy.map("/matrix.jpg", ArtworkRole::Poster).is_ok());
    }

    #[test]
    fn cache_keys_are_stable_and_scoped() {
        let temp = TempDir::new("keys");
        let poster = temp.write("poster.jpg");
        fs::create_dir(temp.0.join("sub")).unwrap();
        let alias = temp.0.join("sub").join("..").join("poster.jpg");
        assert_eq!(local_cache_key(&poster), local_cache_key(&alias));

        let movie = ExternalId::new(ProviderId::Tmdb, MediaKind::Movie, "603");
        let show = ExternalId::new(ProviderId::Tmdb, MediaKind::Tv, "603");
        let other = ExternalId::new(ProviderId::Tmdb, MediaKind::Movie, "604");
        assert_eq!(
            provider_cache_key(&movie, ArtworkRole::Poster),
            provider_cache_key(
                &ExternalId::new(ProviderId::Tmdb, MediaKind::Movie, "603"),
                ArtworkRole::Poster
            )
        );
        assert_ne!(
            provider_cache_key(&movie, ArtworkRole::Poster),
            provider_cache_key(&movie, ArtworkRole::Fanart)
        );
        assert_ne!(
            provider_cache_key(&movie, ArtworkRole::Poster),
            provider_cache_key(&other, ArtworkRole::Poster)
        );
        assert_ne!(
            provider_cache_key(&movie, ArtworkRole::Poster),
            provider_cache_key(&show, ArtworkRole::Poster)
        );
        assert_ne!(
            provider_cache_key(&movie, ArtworkRole::Poster),
            local_cache_key(&poster)
        );
    }

    #[test]
    fn missing_non_image_and_beyond_cap_candidates_are_skipped() {
        let temp = TempDir::new("missing");
        let media = temp.write("Movie.mkv");
        let text = temp.write("notes.txt");
        let missing = temp.0.join("missing-poster.jpg");
        let cache = ArtworkCache::new(temp.0.join("cache"));
        assert!(!valid_image_file(&missing));
        assert!(!valid_image_file(&text));

        let skipped_item = item(&media, vec![missing, text]);
        assert_eq!(
            resolve(&request(
                &skipped_item,
                ArtworkRole::Poster,
                None,
                None,
                &cache
            )),
            ArtworkResolution::Placeholder {
                role: ArtworkRole::Poster
            }
        );

        let beyond_cap = temp.write("capped-poster.jpg");
        let mut artwork = vec![temp.0.join("absent.jpg"); MAX_EXPLICIT_CANDIDATES];
        artwork.push(beyond_cap);
        let capped_item = item(&media, artwork);
        assert_eq!(
            resolve(&request(
                &capped_item,
                ArtworkRole::Poster,
                None,
                None,
                &cache
            )),
            ArtworkResolution::Placeholder {
                role: ArtworkRole::Poster
            }
        );
    }

    #[test]
    fn every_role_has_a_placeholder() {
        let temp = TempDir::new("placeholder");
        let media = temp.write("Movie.mkv");
        let item = item(&media, vec![]);
        let cache = ArtworkCache::new(temp.0.join("cache"));
        for role in ArtworkRole::ALL {
            assert_eq!(
                resolve(&request(&item, role, None, None, &cache)),
                ArtworkResolution::Placeholder { role }
            );
        }
    }
}
