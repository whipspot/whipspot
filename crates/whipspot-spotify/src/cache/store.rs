//! The cache files (D8 of liked-cache): one JSON file per list in the cache folder, format
//! version 1. A file is read back as untrusted input: anything that is not exactly what this
//! module writes (another version, another kind or id than its name says, a row the Web API
//! parser would refuse) is deleted and reads as "no entry". Only names this module makes are
//! ever deleted; nothing here deletes recursively or through a link. Every call does blocking
//! I/O: run it on `spawn_blocking`. Errors are never shown: it is a cache.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use whipspot_core::text::display_text;

use crate::uri::{album_uri_id, artist_uri_id, is_spotify_id, parse_track_uri};
use crate::webapi::model::{
    Album, AlbumKind, EntityRef, ImageRef, LIBRARY_MAX_ROWS, MAX_ARTISTS, MAX_IMAGE_SIDE,
    MAX_IMAGE_URL_BYTES, MAX_IMAGES, MAX_STAMP_CHARS, MAX_TEXT_CHARS, Playlist, Readable, Track,
};

/// The only format version read or written.
pub(crate) const FORMAT_VERSION: u32 = 1;
/// A larger file is deleted unread (by its metadata).
pub(crate) const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Most playlist track files kept; the oldest go first.
pub(crate) const MAX_PLAYLIST_FILES: usize = 100;
/// Most album track files kept; the oldest go first.
pub(crate) const MAX_ALBUM_FILES: usize = 300;
/// Most bytes the playlist and album track files take together.
pub(crate) const MAX_TRACK_FILES_BYTES: u64 = 64 * 1024 * 1024;
/// A temp file older than this is stale (another process's younger one is left alone).
const STALE_TEMP: Duration = Duration::from_secs(3600);
/// Longest account id kept (a Spotify user id is far shorter).
const MAX_ACCOUNT_CHARS: usize = 256;

/// Distinguishes the temp files of one process (the pid separates processes).
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Which list a file holds. A playlist or album id is 22 base62 characters
/// ([`is_spotify_id`]); a key with any other id has no file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    Liked,
    Playlists,
    Albums,
    Playlist(String),
    Album(String),
}

impl Key {
    /// The kind written into the file and used in logs (never the id).
    fn kind(&self) -> &'static str {
        match self {
            Key::Liked => "liked",
            Key::Playlists => "playlists",
            Key::Albums => "albums",
            Key::Playlist(_) => "playlist",
            Key::Album(_) => "album",
        }
    }

    fn id(&self) -> Option<&str> {
        match self {
            Key::Playlist(id) | Key::Album(id) => Some(id),
            _ => None,
        }
    }

    /// `liked.json`, `playlists.json`, `albums.json`, `playlist-<hex>.json` or
    /// `album-<hex>.json`, where `<hex>` is the 44 lowercase hex digits of the id's bytes (Spotify
    /// ids are case-sensitive; the Mac and Windows file systems are not). `None` for an id that
    /// is not a Spotify id.
    fn file_name(&self) -> Option<String> {
        match self {
            Key::Liked | Key::Playlists | Key::Albums => Some(format!("{}.json", self.kind())),
            Key::Playlist(id) | Key::Album(id) => {
                is_spotify_id(id).then(|| format!("{}-{}.json", self.kind(), hex(id)))
            }
        }
    }
}

fn hex(id: &str) -> String {
    let mut s = String::with_capacity(id.len() * 2);
    for b in id.bytes() {
        s.push(char::from_digit(u32::from(b >> 4), 16).unwrap_or('0'));
        s.push(char::from_digit(u32::from(b & 15), 16).unwrap_or('0'));
    }
    s
}

/// One liked song, or one track of a playlist or an album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrackRow {
    pub track: Track,
    /// When it was liked or added (an opaque stamp, compared only).
    pub added_at: Option<String>,
}

/// One playlist of the user's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlaylistRow {
    pub playlist: Playlist,
    /// Its `snapshot_id` (opaque, compared only).
    pub snapshot: Option<String>,
}

/// One saved album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AlbumRow {
    pub album: Album,
    /// When it was saved (opaque, compared only).
    pub added_at: Option<String>,
}

/// The rows of a list; the variant follows the key ([`Key::Playlists`] holds playlists,
/// [`Key::Albums`] albums, every other key tracks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Rows {
    Tracks(Vec<TrackRow>),
    Playlists(Vec<PlaylistRow>),
    Albums(Vec<AlbumRow>),
}

impl Rows {
    fn len(&self) -> usize {
        match self {
            Rows::Tracks(r) => r.len(),
            Rows::Playlists(r) => r.len(),
            Rows::Albums(r) => r.len(),
        }
    }

    fn fits(&self, key: &Key) -> bool {
        matches!(
            (key, self),
            (Key::Playlists, Rows::Playlists(_))
                | (Key::Albums, Rows::Albums(_))
                | (
                    Key::Liked | Key::Playlist(_) | Key::Album(_),
                    Rows::Tracks(_)
                )
        )
    }
}

/// A complete list as stored. Only complete lists are written, so a file's `complete` is always
/// true.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The Spotify user id the list belongs to. Not a secret, but never logged.
    pub account: String,
    /// The list's version stamp (newest `added_at`, a `snapshot_id`); opaque.
    pub stamp: Option<String>,
    /// The `total` the Web API reported for the list.
    pub total: u32,
    /// When the list was fetched, in seconds since the Unix epoch.
    pub fetched_at: u64,
    pub rows: Rows,
}

impl std::fmt::Debug for Entry {
    // The account is left out so a stray `{:?}` never logs it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entry")
            .field("stamp", &self.stamp)
            .field("total", &self.total)
            .field("fetched_at", &self.fetched_at)
            .field("rows", &self.rows.len())
            .finish_non_exhaustive()
    }
}

// The on-disk mirror, version 1. Local to the adapter: core types never derive `Deserialize`.

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileV1<R> {
    version: u32,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    account: String,
    #[serde(default)]
    stamp: Option<String>,
    total: u32,
    complete: bool,
    fetched_at: u64,
    rows: Vec<R>,
}

/// Just enough of a file to check its version before its rows are parsed.
#[derive(Deserialize)]
struct VersionV1 {
    version: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImageV1 {
    url: String,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinkV1 {
    uri: String,
    name: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrackV1 {
    uri: String,
    name: String,
    artist: String,
    album: String,
    duration_ms: u64,
    images: Vec<ImageV1>,
    #[serde(default)]
    year: Option<u16>,
    #[serde(default)]
    artists: Vec<LinkV1>,
    #[serde(default)]
    album_ref: Option<LinkV1>,
    #[serde(default)]
    added_at: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum ReadableV1 {
    Readable,
    Unreadable,
    Unknown,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistV1 {
    id: String,
    name: String,
    readable: ReadableV1,
    #[serde(default)]
    track_count: Option<u32>,
    images: Vec<ImageV1>,
    #[serde(default)]
    snapshot: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum AlbumKindV1 {
    Album,
    Single,
    Compilation,
    AppearsOn,
    Unknown,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlbumV1 {
    id: String,
    uri: String,
    name: String,
    artist: String,
    #[serde(default)]
    track_count: Option<u32>,
    images: Vec<ImageV1>,
    #[serde(default)]
    year: Option<u16>,
    #[serde(default)]
    artists: Vec<LinkV1>,
    kind: AlbumKindV1,
    #[serde(default)]
    added_at: Option<String>,
}

// Writing: core rows to the mirror.

fn image_v1(i: &ImageRef) -> ImageV1 {
    ImageV1 {
        url: i.url.clone(),
        width: i.width,
        height: i.height,
    }
}

fn link_v1(l: &EntityRef) -> LinkV1 {
    LinkV1 {
        uri: l.uri.clone(),
        name: l.name.clone(),
    }
}

fn track_v1(r: &TrackRow) -> TrackV1 {
    let t = &r.track;
    TrackV1 {
        uri: t.uri.clone(),
        name: t.name.clone(),
        artist: t.artist.clone(),
        album: t.album.clone(),
        duration_ms: t.duration_ms,
        images: t.images.iter().map(image_v1).collect(),
        year: t.year,
        artists: t.artists.iter().map(link_v1).collect(),
        album_ref: t.album_ref.as_ref().map(link_v1),
        added_at: r.added_at.clone(),
    }
}

fn playlist_v1(r: &PlaylistRow) -> PlaylistV1 {
    let p = &r.playlist;
    PlaylistV1 {
        id: p.id.clone(),
        name: p.name.clone(),
        readable: match p.readable {
            Readable::Readable => ReadableV1::Readable,
            Readable::Unreadable => ReadableV1::Unreadable,
            Readable::Unknown => ReadableV1::Unknown,
        },
        track_count: p.track_count,
        images: p.images.iter().map(image_v1).collect(),
        snapshot: r.snapshot.clone(),
    }
}

fn album_v1(r: &AlbumRow) -> AlbumV1 {
    let a = &r.album;
    AlbumV1 {
        id: a.id.clone(),
        uri: a.uri.clone(),
        name: a.name.clone(),
        artist: a.artist.clone(),
        track_count: a.track_count,
        images: a.images.iter().map(image_v1).collect(),
        year: a.year,
        artists: a.artists.iter().map(link_v1).collect(),
        kind: match a.kind {
            AlbumKind::Album => AlbumKindV1::Album,
            AlbumKind::Single => AlbumKindV1::Single,
            AlbumKind::Compilation => AlbumKindV1::Compilation,
            AlbumKind::AppearsOn => AlbumKindV1::AppearsOn,
            AlbumKind::Unknown => AlbumKindV1::Unknown,
        },
        added_at: r.added_at.clone(),
    }
}

// Reading: the mirror back to core rows, each value checked by the Web API parser's own rules
// (`webapi/model.rs`). One value that fails rejects the whole file.

/// What the parser's `text()` gives: display-clean, trimmed, at most [`MAX_TEXT_CHARS`] chars.
fn clean_text(s: &str) -> bool {
    display_text(s, MAX_TEXT_CHARS) == s
}

/// An artist string: display-clean names joined with ", " and then cut to [`MAX_TEXT_CHARS`]
/// chars, so it may end in the joiner's space. No control, bidi or zero-width character.
fn clean_joined(s: &str) -> bool {
    s.chars().count() <= MAX_TEXT_CHARS
        && !s.chars().any(char::is_control)
        && display_text(s, usize::MAX) == s.trim()
}

/// An opaque stamp as the parser keeps it: at most [`MAX_STAMP_CHARS`] chars.
fn stamp_ok(s: Option<&str>) -> bool {
    s.is_none_or(|s| s.chars().count() <= MAX_STAMP_CHARS)
}

fn side_ok(v: Option<u32>) -> bool {
    v.is_none_or(|n| (1..=MAX_IMAGE_SIDE).contains(&u64::from(n)))
}

/// `parse_images`' rules: at most [`MAX_IMAGES`], each url `https://`, 1..=2,048 bytes.
fn images(v: Vec<ImageV1>) -> Option<Vec<ImageRef>> {
    if v.len() > MAX_IMAGES {
        return None;
    }
    v.into_iter()
        .map(|i| {
            let ok = !i.url.is_empty()
                && i.url.len() <= MAX_IMAGE_URL_BYTES
                && i.url.starts_with("https://")
                && side_ok(i.width)
                && side_ok(i.height);
            ok.then_some(ImageRef {
                url: i.url,
                width: i.width,
                height: i.height,
            })
        })
        .collect()
}

/// A link: an exact uri that `valid` accepts and a non-empty, display-clean name.
fn link(l: LinkV1, valid: fn(&str) -> bool) -> Option<EntityRef> {
    (valid(&l.uri) && !l.name.is_empty() && clean_text(&l.name)).then_some(EntityRef {
        uri: l.uri,
        name: l.name,
    })
}

fn is_artist_uri(s: &str) -> bool {
    artist_uri_id(s).is_some()
}

fn is_album_uri(s: &str) -> bool {
    album_uri_id(s).is_some()
}

fn artists(v: Vec<LinkV1>) -> Option<Vec<EntityRef>> {
    if v.len() > MAX_ARTISTS {
        return None;
    }
    v.into_iter().map(|l| link(l, is_artist_uri)).collect()
}

fn year_ok(y: Option<u16>) -> bool {
    y.is_none_or(|y| (1..=9999).contains(&y))
}

fn track_row(t: TrackV1) -> Option<TrackRow> {
    // Exactly `spotify:track:<22 base62>`: an episode, a local file or a bare id is refused.
    if parse_track_uri(&t.uri).as_deref() != Some(t.uri.as_str()) {
        return None;
    }
    let ok = clean_text(&t.name)
        && clean_joined(&t.artist)
        && clean_text(&t.album)
        && t.duration_ms <= u64::from(u32::MAX)
        && year_ok(t.year)
        && stamp_ok(t.added_at.as_deref());
    if !ok {
        return None;
    }
    let album_ref = match t.album_ref {
        Some(l) => Some(link(l, is_album_uri)?),
        None => None,
    };
    Some(TrackRow {
        track: Track {
            uri: t.uri,
            name: t.name,
            artist: t.artist,
            album: t.album,
            duration_ms: t.duration_ms,
            images: images(t.images)?,
            year: t.year,
            artists: artists(t.artists)?,
            album_ref,
        },
        added_at: t.added_at,
    })
}

fn playlist_row(p: PlaylistV1) -> Option<PlaylistRow> {
    if !is_spotify_id(&p.id) || !clean_text(&p.name) || !stamp_ok(p.snapshot.as_deref()) {
        return None;
    }
    Some(PlaylistRow {
        playlist: Playlist {
            id: p.id,
            name: p.name,
            readable: match p.readable {
                ReadableV1::Readable => Readable::Readable,
                ReadableV1::Unreadable => Readable::Unreadable,
                ReadableV1::Unknown => Readable::Unknown,
            },
            track_count: p.track_count,
            images: images(p.images)?,
        },
        snapshot: p.snapshot,
    })
}

fn album_row(a: AlbumV1) -> Option<AlbumRow> {
    let ok = is_spotify_id(&a.id)
        && a.uri == format!("spotify:album:{}", a.id)
        && clean_text(&a.name)
        && clean_joined(&a.artist)
        && year_ok(a.year)
        && stamp_ok(a.added_at.as_deref());
    if !ok {
        return None;
    }
    Some(AlbumRow {
        album: Album {
            id: a.id,
            uri: a.uri,
            name: a.name,
            artist: a.artist,
            track_count: a.track_count,
            images: images(a.images)?,
            year: a.year,
            artists: artists(a.artists)?,
            kind: match a.kind {
                AlbumKindV1::Album => AlbumKind::Album,
                AlbumKindV1::Single => AlbumKind::Single,
                AlbumKindV1::Compilation => AlbumKind::Compilation,
                AlbumKindV1::AppearsOn => AlbumKind::AppearsOn,
                AlbumKindV1::Unknown => AlbumKind::Unknown,
            },
        },
        added_at: a.added_at,
    })
}

fn account_ok(s: &str) -> bool {
    !s.is_empty() && s.chars().count() <= MAX_ACCOUNT_CHARS && !s.chars().any(char::is_control)
}

/// The file's header checks, then every row through `row`; `None` on the first failure.
fn decode<R: DeserializeOwned, T>(
    bytes: &[u8],
    key: &Key,
    row: fn(R) -> Option<T>,
) -> Option<(FileV1<()>, Vec<T>)> {
    let version: VersionV1 = serde_json::from_slice(bytes).ok()?;
    if version.version != FORMAT_VERSION {
        return None;
    }
    let file: FileV1<R> = serde_json::from_slice(bytes).ok()?;
    let header_ok = file.kind == key.kind()
        && file.id.as_deref() == key.id()
        && file.complete
        && account_ok(&file.account)
        && stamp_ok(file.stamp.as_deref())
        && file.rows.len() <= LIBRARY_MAX_ROWS as usize;
    if !header_ok {
        return None;
    }
    let rows = file.rows.into_iter().map(row).collect::<Option<Vec<T>>>()?;
    let header = FileV1 {
        version: file.version,
        kind: file.kind,
        id: file.id,
        account: file.account,
        stamp: file.stamp,
        total: file.total,
        complete: file.complete,
        fetched_at: file.fetched_at,
        rows: vec![],
    };
    Some((header, rows))
}

fn decode_entry(bytes: &[u8], key: &Key) -> Option<Entry> {
    let (header, rows) = match key {
        Key::Playlists => {
            let (h, r) = decode(bytes, key, playlist_row)?;
            (h, Rows::Playlists(r))
        }
        Key::Albums => {
            let (h, r) = decode(bytes, key, album_row)?;
            (h, Rows::Albums(r))
        }
        Key::Liked | Key::Playlist(_) | Key::Album(_) => {
            let (h, r) = decode(bytes, key, track_row)?;
            (h, Rows::Tracks(r))
        }
    };
    Some(Entry {
        account: header.account,
        stamp: header.stamp,
        total: header.total,
        fetched_at: header.fetched_at,
        rows,
    })
}

fn encode_entry(key: &Key, entry: &Entry) -> Option<Vec<u8>> {
    fn file<R: Serialize>(key: &Key, e: &Entry, rows: Vec<R>) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(&FileV1 {
            version: FORMAT_VERSION,
            kind: key.kind().to_owned(),
            id: key.id().map(str::to_owned),
            account: e.account.clone(),
            stamp: e.stamp.clone(),
            total: e.total,
            complete: true,
            fetched_at: e.fetched_at,
            rows,
        })
    }
    let bytes = match &entry.rows {
        Rows::Tracks(r) => file(key, entry, r.iter().map(track_v1).collect()),
        Rows::Playlists(r) => file(key, entry, r.iter().map(playlist_v1).collect()),
        Rows::Albums(r) => file(key, entry, r.iter().map(album_v1).collect()),
    };
    bytes.ok()
}

// Names this module makes, and nothing else, may be deleted.

fn is_hex44(s: &str) -> bool {
    s.len() == 44 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// What a file name is, if this module could have made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NameKind {
    /// `liked.json`, `playlists.json` or `albums.json`.
    Fixed,
    /// `playlist-<44 hex>.json`.
    PlaylistTracks,
    /// `album-<44 hex>.json`.
    AlbumTracks,
}

fn name_kind(name: &str) -> Option<NameKind> {
    if matches!(name, "liked.json" | "playlists.json" | "albums.json") {
        return Some(NameKind::Fixed);
    }
    let stem = name.strip_suffix(".json")?;
    if stem.strip_prefix("playlist-").is_some_and(is_hex44) {
        Some(NameKind::PlaylistTracks)
    } else if stem.strip_prefix("album-").is_some_and(is_hex44) {
        Some(NameKind::AlbumTracks)
    } else {
        None
    }
}

/// `<one of our names>.tmp-<digits>-<digits>`.
fn is_temp_name(name: &str) -> bool {
    let Some((head, tail)) = name.split_once(".tmp-") else {
        return false;
    };
    let Some((pid, n)) = tail.split_once('-') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name_kind(head).is_some() && digits(pid) && digits(n)
}

/// The cache folder (`<cache_dir>/spotify-library`).
pub(crate) struct Store {
    dir: PathBuf,
}

impl Store {
    pub(crate) fn new(dir: PathBuf) -> Store {
        Store { dir }
    }

    /// True when the folder exists as a real directory (not a link to one).
    fn dir_ok(&self) -> bool {
        fs::symlink_metadata(&self.dir).is_ok_and(|m| m.is_dir())
    }

    /// The stored list for `key`: `None` when there is none, and also when the file is not
    /// what [`Store::save`] writes (then the file is deleted). Never panics, never errors.
    pub(crate) fn load(&self, key: &Key) -> Option<Entry> {
        let name = key.file_name()?;
        if !self.dir_ok() {
            return None;
        }
        let path = self.dir.join(&name);
        let meta = fs::symlink_metadata(&path).ok()?;
        if meta.is_dir() {
            // Not ours to delete.
            return None;
        }
        let entry = if meta.is_file() && meta.len() <= MAX_FILE_BYTES {
            read_capped(&path).and_then(|bytes| decode_entry(&bytes, key))
        } else {
            None
        };
        match entry {
            Some(e) => {
                log::debug!(
                    "spotify cache: loaded {} ({} rows)",
                    key.kind(),
                    e.rows.len()
                );
                Some(e)
            }
            None => {
                log::info!("spotify cache: discarded a {} file", key.kind());
                remove_name(&self.dir, &name);
                None
            }
        }
    }

    /// Writes `entry` as the complete list for `key`: a temp file, flushed and synced, then
    /// renamed over the old file, so a crash leaves the old file or none. False (and nothing
    /// written) when the key has no file name, the rows do not fit the key, there are more than
    /// [`LIBRARY_MAX_ROWS`] rows, the file would be over [`MAX_FILE_BYTES`], or any I/O fails.
    pub(crate) fn save(&self, key: &Key, entry: &Entry) -> bool {
        let Some(name) = key.file_name() else {
            return false;
        };
        if !entry.rows.fits(key) || entry.rows.len() > LIBRARY_MAX_ROWS as usize {
            return false;
        }
        let Some(bytes) = encode_entry(key, entry) else {
            return false;
        };
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return false;
        }
        if fs::create_dir_all(&self.dir).is_err() || !self.dir_ok() {
            return false;
        }
        let ok = write_atomic(&self.dir, &name, &bytes).is_ok();
        if ok {
            log::debug!(
                "spotify cache: saved {} ({} rows)",
                key.kind(),
                entry.rows.len()
            );
        }
        ok
    }

    /// Deletes the file of `key`, if there is one.
    pub(crate) fn remove(&self, key: &Key) {
        if let Some(name) = key.file_name() {
            if self.dir_ok() {
                remove_name(&self.dir, &name);
            }
        }
    }

    /// Deletes every file this module names (and their temp files), then the folder if it is
    /// empty. A foreign file or a subdirectory survives; nothing is deleted through a link.
    pub(crate) fn clear(&self) {
        if !self.dir_ok() {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name_kind(&name).is_some() || is_temp_name(&name) {
                remove_name(&self.dir, &name);
            }
        }
        // Fails, as it should, when anything else is left in it.
        let _ = fs::remove_dir(&self.dir);
        log::debug!("spotify cache: cleared");
    }

    /// Keeps the playlist and album track files within their budget ([`MAX_PLAYLIST_FILES`],
    /// [`MAX_ALBUM_FILES`], [`MAX_TRACK_FILES_BYTES`] together), the oldest by modification
    /// time first, and deletes temp files older than an hour. `liked.json`, `playlists.json`
    /// and `albums.json` are never evicted.
    pub(crate) fn evict(&self) {
        if self.dir_ok() {
            evict_dir(&self.dir, SystemTime::now());
        }
    }
}

/// The bytes of a regular file, at most [`MAX_FILE_BYTES`] of them; `None` when it is longer.
fn read_capped(path: &Path) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut body)
        .ok()?;
    (body.len() as u64 <= MAX_FILE_BYTES).then_some(body)
}

/// Deletes `dir/name` when it is a file or a link (the link itself, never its target); a
/// directory is left alone. Errors are ignored.
fn remove_name(dir: &Path, name: &str) {
    let path = dir.join(name);
    if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_dir()) {
        let _ = fs::remove_file(path);
    }
}

fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{name}.tmp-{}-{n}", std::process::id()));
    let result = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, dir.join(name))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Looks only at regular files directly in `dir` (never descends, never follows a link) and
/// deletes only track-file names and stale temp names.
fn evict_dir(dir: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, String, u64, NameKind)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_file() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(meta) = entry.metadata() else { continue };
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if is_temp_name(&name) {
            if now.duration_since(modified).unwrap_or_default() > STALE_TEMP {
                let _ = fs::remove_file(entry.path());
            }
            continue;
        }
        if let Some(k @ (NameKind::PlaylistTracks | NameKind::AlbumTracks)) = name_kind(&name) {
            files.push((modified, name, meta.len(), k));
        }
    }
    files.sort();
    let count = |k: NameKind| files.iter().filter(|f| f.3 == k).count();
    let mut playlists = count(NameKind::PlaylistTracks);
    let mut albums = count(NameKind::AlbumTracks);
    let mut bytes: u64 = files.iter().map(|f| f.2).sum();
    for (_, name, len, kind) in &files {
        let over_kind = match kind {
            NameKind::PlaylistTracks => playlists > MAX_PLAYLIST_FILES,
            _ => albums > MAX_ALBUM_FILES,
        };
        if !over_kind && bytes <= MAX_TRACK_FILES_BYTES {
            continue;
        }
        if fs::remove_file(dir.join(name)).is_ok() {
            bytes = bytes.saturating_sub(*len);
            match kind {
                NameKind::PlaylistTracks => playlists -= 1,
                _ => albums -= 1,
            }
        }
    }
    let removed =
        count(NameKind::PlaylistTracks) - playlists + count(NameKind::AlbumTracks) - albums;
    if removed > 0 {
        log::debug!("spotify cache: evicted {removed} track files");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const ID_A: &str = "4uLU6hMCjMI75M1A2tKUQC";
    const ID_B: &str = "1A2B3C4D5E6F7G8H9I0JkL";

    fn img(url: &str) -> ImageRef {
        ImageRef {
            url: url.to_owned(),
            width: Some(640),
            height: None,
        }
    }

    fn track(n: u32) -> TrackRow {
        TrackRow {
            track: Track {
                uri: format!("spotify:track:{ID_A}"),
                name: format!("Song {n}"),
                artist: "Oruna Vell, Kai".to_owned(),
                album: "Glass".to_owned(),
                duration_ms: 201_000,
                images: vec![img("https://i.example/a.jpg")],
                year: Some(2019),
                artists: vec![EntityRef {
                    uri: format!("spotify:artist:{ID_B}"),
                    name: "Oruna Vell".to_owned(),
                }],
                album_ref: Some(EntityRef {
                    uri: format!("spotify:album:{ID_B}"),
                    name: "Glass".to_owned(),
                }),
            },
            added_at: Some("2026-11-30T10:00:00Z".to_owned()),
        }
    }

    fn tracks_entry(n: u32) -> Entry {
        Entry {
            account: "user-1".to_owned(),
            stamp: Some("2026-11-30T10:00:00Z".to_owned()),
            total: n,
            fetched_at: 1_764_000_000,
            rows: Rows::Tracks((0..n).map(track).collect()),
        }
    }

    fn playlists_entry() -> Entry {
        Entry {
            account: "user-1".to_owned(),
            stamp: None,
            total: 2,
            fetched_at: 5,
            rows: Rows::Playlists(vec![
                PlaylistRow {
                    playlist: Playlist {
                        id: ID_A.to_owned(),
                        name: "Mine".to_owned(),
                        readable: Readable::Readable,
                        track_count: Some(12),
                        images: vec![img("https://i.example/p.jpg")],
                    },
                    snapshot: Some("MTIzLGFiYw==".to_owned()),
                },
                PlaylistRow {
                    playlist: Playlist {
                        id: ID_B.to_owned(),
                        name: String::new(),
                        readable: Readable::Unknown,
                        track_count: None,
                        images: vec![],
                    },
                    snapshot: None,
                },
            ]),
        }
    }

    fn albums_entry() -> Entry {
        Entry {
            account: "user-1".to_owned(),
            stamp: Some("2026-01-01T00:00:00Z".to_owned()),
            total: 1,
            fetched_at: 7,
            rows: Rows::Albums(vec![AlbumRow {
                album: Album {
                    id: ID_B.to_owned(),
                    uri: format!("spotify:album:{ID_B}"),
                    name: "Glass".to_owned(),
                    artist: "Oruna Vell".to_owned(),
                    track_count: Some(9),
                    images: vec![img("https://i.example/g.jpg")],
                    year: Some(2019),
                    artists: vec![EntityRef {
                        uri: format!("spotify:artist:{ID_A}"),
                        name: "Oruna Vell".to_owned(),
                    }],
                    kind: AlbumKind::Single,
                },
                added_at: None,
            }]),
        }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let tmp = tempfile::tempdir().unwrap();
        let s = Store::new(tmp.path().join("spotify-library"));
        (tmp, s)
    }

    fn path(s: &Store, key: &Key) -> PathBuf {
        s.dir.join(key.file_name().unwrap())
    }

    /// Saves a valid liked list, lets `edit` change its JSON, writes it back.
    fn saved_then(s: &Store, key: &Key, entry: &Entry, edit: impl FnOnce(&mut Value)) {
        assert!(s.save(key, entry));
        let p = path(s, key);
        let mut v: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        edit(&mut v);
        fs::write(&p, serde_json::to_vec(&v).unwrap()).unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    fn set_age(path: &Path, age: Duration) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - age).unwrap();
    }

    #[test]
    fn file_names_are_fixed_or_hex_of_a_valid_id() {
        assert_eq!(Key::Liked.file_name().unwrap(), "liked.json");
        assert_eq!(Key::Playlists.file_name().unwrap(), "playlists.json");
        assert_eq!(Key::Albums.file_name().unwrap(), "albums.json");
        let p = Key::Playlist(ID_A.to_owned()).file_name().unwrap();
        assert_eq!(p, format!("playlist-{}.json", hex(ID_A)));
        assert_eq!(name_kind(&p), Some(NameKind::PlaylistTracks));
        let a = Key::Album(ID_A.to_owned()).file_name().unwrap();
        assert_eq!(name_kind(&a), Some(NameKind::AlbumTracks));
        for bad in [
            "../../etc",
            "",
            "4uLU6hMCjMI75M1A2tKUQ",
            "4uLU6hMCjMI75M1A2tKU/C",
        ] {
            assert_eq!(Key::Playlist(bad.to_owned()).file_name(), None, "{bad:?}");
            assert_eq!(Key::Album(bad.to_owned()).file_name(), None, "{bad:?}");
        }
        assert!(!store().1.save(&Key::Playlist("x".into()), &tracks_entry(1)));
    }

    #[test]
    fn each_kind_round_trips_equal() {
        let (_t, s) = store();
        let cases = [
            (Key::Liked, tracks_entry(3)),
            (Key::Playlists, playlists_entry()),
            (Key::Albums, albums_entry()),
            (Key::Playlist(ID_A.to_owned()), tracks_entry(2)),
            (Key::Album(ID_B.to_owned()), tracks_entry(1)),
        ];
        for (key, entry) in &cases {
            assert!(s.save(key, entry), "{key:?}");
        }
        for (key, entry) in &cases {
            assert_eq!(s.load(key).as_ref(), Some(entry), "{key:?}");
        }
        // No temp file is left behind.
        assert!(names(&s.dir).iter().all(|n| !n.contains(".tmp-")));
        // Rows that do not fit the key are refused.
        assert!(!s.save(&Key::Liked, &albums_entry()));
        assert!(!s.save(&Key::Playlists, &tracks_entry(1)));
    }

    #[test]
    fn a_save_replaces_the_old_file() {
        let (_t, s) = store();
        assert!(s.save(&Key::Liked, &tracks_entry(3)));
        assert!(s.save(&Key::Liked, &tracks_entry(1)));
        assert_eq!(s.load(&Key::Liked), Some(tracks_entry(1)));
    }

    #[test]
    fn another_version_is_discarded_and_deleted() {
        let (_t, s) = store();
        saved_then(&s, &Key::Liked, &tracks_entry(2), |v| {
            v["version"] = 2.into()
        });
        assert_eq!(s.load(&Key::Liked), None);
        assert!(!path(&s, &Key::Liked).exists());
    }

    #[test]
    fn broken_or_random_bytes_are_discarded() {
        let (_t, s) = store();
        assert!(s.save(&Key::Liked, &tracks_entry(2)));
        let p = path(&s, &Key::Liked);
        let full = fs::read(&p).unwrap();
        fs::write(&p, &full[..full.len() / 2]).unwrap();
        assert_eq!(s.load(&Key::Liked), None);
        assert!(!p.exists());

        let mut x: u32 = 0x1234_5678;
        let noise: Vec<u8> = (0..1024)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect();
        fs::create_dir_all(&s.dir).unwrap();
        fs::write(&p, noise).unwrap();
        assert_eq!(s.load(&Key::Liked), None);
        assert!(!p.exists());
        // Missing: None, nothing else happens.
        assert_eq!(s.load(&Key::Liked), None);
    }

    #[test]
    fn an_oversize_file_is_discarded_unread() {
        let (_t, s) = store();
        fs::create_dir_all(&s.dir).unwrap();
        let p = path(&s, &Key::Liked);
        fs::File::create(&p)
            .unwrap()
            .set_len(33 * 1024 * 1024)
            .unwrap();
        assert_eq!(s.load(&Key::Liked), None);
        assert!(!p.exists());

        // A valid file padded with JSON whitespace past the cap would parse if it were read.
        assert!(s.save(&Key::Liked, &tracks_entry(1)));
        let mut bytes = fs::read(&p).unwrap();
        bytes.resize(MAX_FILE_BYTES as usize + 1, b' ');
        fs::write(&p, &bytes).unwrap();
        assert!(serde_json::from_slice::<Value>(&bytes).is_ok());
        assert_eq!(s.load(&Key::Liked), None);
        assert!(!p.exists());
    }

    #[test]
    fn one_bad_row_discards_the_file() {
        type Edit = fn(&mut Value);
        let track_edits: [(&str, Edit); 9] = [
            ("http image", |v| {
                v["rows"][1]["images"][0]["url"] = "http://i.example/a.jpg".into()
            }),
            ("control char in a name", |v| {
                v["rows"][1]["name"] = "a\u{7}b".into()
            }),
            ("bidi control in an album", |v| {
                v["rows"][0]["album"] = "a\u{202E}b".into()
            }),
            ("episode uri", |v| {
                v["rows"][0]["uri"] = format!("spotify:episode:{ID_A}").into()
            }),
            ("bare id", |v| v["rows"][0]["uri"] = ID_A.into()),
            ("too long name", |v| {
                v["rows"][0]["name"] = "x".repeat(MAX_TEXT_CHARS + 1).into()
            }),
            ("too many artists", |v| {
                let a = v["rows"][0]["artists"][0].clone();
                v["rows"][0]["artists"] = Value::Array(vec![a; MAX_ARTISTS + 1]);
            }),
            ("too many images", |v| {
                let i = v["rows"][0]["images"][0].clone();
                v["rows"][0]["images"] = Value::Array(vec![i; MAX_IMAGES + 1]);
            }),
            ("album link to an artist", |v| {
                v["rows"][0]["albumRef"]["uri"] = format!("spotify:artist:{ID_A}").into()
            }),
        ];
        for (what, edit) in track_edits {
            let (_t, s) = store();
            saved_then(&s, &Key::Liked, &tracks_entry(2), edit);
            assert_eq!(s.load(&Key::Liked), None, "{what}");
            assert!(!path(&s, &Key::Liked).exists(), "{what}");
        }

        let (_t, s) = store();
        saved_then(&s, &Key::Playlists, &playlists_entry(), |v| {
            v["rows"][0]["id"] = "../../x".into()
        });
        assert_eq!(s.load(&Key::Playlists), None);
        saved_then(&s, &Key::Albums, &albums_entry(), |v| {
            v["rows"][0]["uri"] = format!("spotify:album:{ID_A}").into()
        });
        assert_eq!(s.load(&Key::Albums), None);
        saved_then(&s, &Key::Albums, &albums_entry(), |v| {
            v["rows"][0]["images"][0]["url"] = "file:///etc/passwd".into()
        });
        assert_eq!(s.load(&Key::Albums), None);
    }

    #[test]
    fn a_wrong_header_discards_the_file() {
        type Edit = fn(&mut Value);
        let edits: [(&str, Edit); 6] = [
            ("incomplete", |v| v["complete"] = false.into()),
            ("other kind", |v| v["kind"] = "albums".into()),
            ("empty account", |v| v["account"] = "".into()),
            ("long stamp", |v| {
                v["stamp"] = "s".repeat(MAX_STAMP_CHARS + 1).into()
            }),
            ("too many rows", |v| {
                let r = v["rows"][0].clone();
                v["rows"] = Value::Array(vec![r; LIBRARY_MAX_ROWS as usize + 1]);
            }),
            ("rows not a list", |v| v["rows"] = 3.into()),
        ];
        for (what, edit) in edits {
            let (_t, s) = store();
            saved_then(&s, &Key::Liked, &tracks_entry(1), edit);
            assert_eq!(s.load(&Key::Liked), None, "{what}");
            assert!(!path(&s, &Key::Liked).exists(), "{what}");
        }
    }

    #[test]
    fn a_file_under_another_id_or_kind_is_discarded() {
        let (_t, s) = store();
        let a = Key::Playlist(ID_A.to_owned());
        let b = Key::Playlist(ID_B.to_owned());
        assert!(s.save(&a, &tracks_entry(1)));
        fs::copy(path(&s, &a), path(&s, &b)).unwrap();
        assert_eq!(s.load(&b), None);
        assert!(!path(&s, &b).exists());
        // The same id under the album name is another kind.
        let album = Key::Album(ID_A.to_owned());
        fs::copy(path(&s, &a), path(&s, &album)).unwrap();
        assert_eq!(s.load(&album), None);
        assert_eq!(s.load(&a), Some(tracks_entry(1)));
    }

    #[test]
    fn ids_differing_only_in_case_are_two_files() {
        let (_t, s) = store();
        let lower = Key::Playlist(ID_A.to_ascii_lowercase());
        let upper = Key::Playlist(ID_A.to_ascii_uppercase());
        assert_ne!(lower.file_name(), upper.file_name());
        assert!(s.save(&lower, &tracks_entry(1)));
        assert!(s.save(&upper, &tracks_entry(2)));
        assert_eq!(s.load(&lower), Some(tracks_entry(1)));
        assert_eq!(s.load(&upper), Some(tracks_entry(2)));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_file_is_unlinked_never_followed() {
        let (t, s) = store();
        fs::create_dir_all(&s.dir).unwrap();
        let target = t.path().join("target.json");
        fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, path(&s, &Key::Liked)).unwrap();
        assert_eq!(s.load(&Key::Liked), None);
        assert!(fs::symlink_metadata(path(&s, &Key::Liked)).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_folder_is_not_used() {
        let (t, s) = store();
        let real = t.path().join("real");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &s.dir).unwrap();
        assert!(!s.save(&Key::Liked, &tracks_entry(1)));
        fs::write(real.join("liked.json"), b"x").unwrap();
        assert_eq!(s.load(&Key::Liked), None);
        s.clear();
        assert!(real.join("liked.json").exists());
    }

    #[test]
    fn clear_deletes_only_our_names() {
        let (_t, s) = store();
        assert!(s.save(&Key::Liked, &tracks_entry(1)));
        assert!(s.save(&Key::Playlists, &playlists_entry()));
        assert!(s.save(&Key::Albums, &albums_entry()));
        assert!(s.save(&Key::Playlist(ID_A.into()), &tracks_entry(1)));
        assert!(s.save(&Key::Album(ID_B.into()), &tracks_entry(1)));
        fs::write(s.dir.join("liked.json.tmp-1-2"), b"x").unwrap();
        fs::write(s.dir.join("notes.txt"), b"mine").unwrap();
        fs::write(s.dir.join("liked.json.bak"), b"mine").unwrap();
        fs::create_dir(s.dir.join("sub")).unwrap();
        fs::write(s.dir.join("sub").join("liked.json"), b"mine").unwrap();
        s.clear();
        assert_eq!(names(&s.dir), ["liked.json.bak", "notes.txt", "sub"]);
        assert!(s.dir.join("sub").join("liked.json").exists());

        // With nothing foreign left the folder goes too.
        let (_t, s) = store();
        assert!(s.save(&Key::Liked, &tracks_entry(1)));
        s.clear();
        assert!(!s.dir.exists());
        // Clearing a missing folder is fine.
        s.clear();
    }

    #[test]
    fn remove_deletes_one_file() {
        let (_t, s) = store();
        let key = Key::Playlist(ID_A.to_owned());
        assert!(s.save(&key, &tracks_entry(1)));
        assert!(s.save(&Key::Liked, &tracks_entry(1)));
        s.remove(&key);
        assert_eq!(s.load(&key), None);
        assert!(s.load(&Key::Liked).is_some());
    }

    /// A 22-character id for `i` (`a` padded with the number's digits).
    fn id(i: usize) -> String {
        format!("{i:0>22}")
    }

    #[test]
    fn eviction_drops_the_oldest_of_101_playlist_files() {
        let (_t, s) = store();
        fs::create_dir_all(&s.dir).unwrap();
        for i in 0..=MAX_PLAYLIST_FILES {
            let p = path(&s, &Key::Playlist(id(i)));
            fs::write(&p, b"{}").unwrap();
            // File 0 is the oldest.
            set_age(&p, Duration::from_secs(10_000 - i as u64 * 10));
        }
        fs::write(path(&s, &Key::Liked), b"{}").unwrap();
        set_age(&path(&s, &Key::Liked), Duration::from_secs(1_000_000));
        s.evict();
        assert!(!path(&s, &Key::Playlist(id(0))).exists());
        for i in 1..=MAX_PLAYLIST_FILES {
            assert!(path(&s, &Key::Playlist(id(i))).exists(), "{i}");
        }
        assert!(path(&s, &Key::Liked).exists());
    }

    #[test]
    fn album_files_have_their_own_count() {
        let (_t, s) = store();
        fs::create_dir_all(&s.dir).unwrap();
        for i in 0..=MAX_ALBUM_FILES {
            let p = path(&s, &Key::Album(id(i)));
            fs::write(&p, b"{}").unwrap();
            set_age(&p, Duration::from_secs(100_000 - i as u64 * 10));
        }
        // An older playlist file is under its own limit and stays.
        let pl = path(&s, &Key::Playlist(id(0)));
        fs::write(&pl, b"{}").unwrap();
        set_age(&pl, Duration::from_secs(1_000_000));
        s.evict();
        assert!(!path(&s, &Key::Album(id(0))).exists());
        assert!(path(&s, &Key::Album(id(1))).exists());
        assert!(pl.exists());
    }

    #[test]
    fn the_byte_budget_evicts_track_files_only() {
        let (_t, s) = store();
        fs::create_dir_all(&s.dir).unwrap();
        let liked = path(&s, &Key::Liked);
        fs::File::create(&liked)
            .unwrap()
            .set_len(20 * 1024 * 1024)
            .unwrap();
        set_age(&liked, Duration::from_secs(1_000_000));
        for i in 0..7 {
            let p = path(&s, &Key::Playlist(id(i)));
            fs::File::create(&p)
                .unwrap()
                .set_len(10 * 1024 * 1024)
                .unwrap();
            set_age(&p, Duration::from_secs(10_000 - i as u64 * 10));
        }
        s.evict();
        assert!(liked.exists());
        assert!(!path(&s, &Key::Playlist(id(0))).exists());
        for i in 1..7 {
            assert!(path(&s, &Key::Playlist(id(i))).exists(), "{i}");
        }
    }

    #[test]
    fn eviction_drops_only_stale_temp_files() {
        let (_t, s) = store();
        fs::create_dir_all(&s.dir).unwrap();
        let young = s.dir.join("liked.json.tmp-99999-1");
        let old = s.dir.join(format!(
            "{}.tmp-99999-2",
            Key::Playlist(ID_A.into()).file_name().unwrap()
        ));
        let foreign = s.dir.join("notes.tmp-1-2");
        for p in [&young, &old, &foreign] {
            fs::write(p, b"x").unwrap();
        }
        set_age(&young, Duration::from_secs(60));
        set_age(&old, Duration::from_secs(7200));
        set_age(&foreign, Duration::from_secs(7200));
        s.evict();
        assert!(young.exists());
        assert!(!old.exists());
        assert!(foreign.exists());
    }

    #[test]
    fn the_account_is_not_in_debug_output() {
        let text = format!("{:?}", tracks_entry(1));
        assert!(!text.contains("user-1"), "{text}");
    }
}

#[cfg(test)]
mod parser_agreement {
    use super::*;
    use crate::webapi::model::{parse_album_page, parse_playlist_page, parse_track_page};
    use serde_json::json;

    const ID: &str = "4uLU6hMCjMI75M1A2tKUQC";

    /// Whatever the Web API parser accepts, the loader accepts too: a row the parser kept is never
    /// a reason to discard the file (that would refetch it on every start).
    #[test]
    fn rows_the_parser_kept_load_back() {
        let (long, tab) = ("x".repeat(198), "  Tab\there \u{200B} ");
        let page = json!({ "items": [{ "added_at": "2026-11-30T10:00:00Z", "track": {
            "uri": format!("spotify:track:{ID}"), "name": tab, "duration_ms": 1000,
            "artists": [{ "name": long, "uri": format!("spotify:artist:{ID}") }, { "name": "y" }],
            "album": { "name": "\u{202E}Alb", "uri": format!("spotify:album:{ID}"),
                "release_date": "1999-01", "images": [{ "url": "https://i.example/x", "width": 64 }] }
        }}], "total": 1 });
        let tracks = parse_track_page(&page, 0).unwrap().items;
        assert_eq!(tracks.len(), 1);
        assert!(tracks[0].artist.ends_with(", "), "{:?}", tracks[0].artist);
        let playlists = parse_playlist_page(
            &json!({ "items": [{ "id": ID, "name": " \u{7}P ", "owner": { "id": "me" } }] }),
            0,
            "me",
        )
        .unwrap()
        .items;
        let albums = parse_album_page(
            &json!({ "items": [{ "album": { "id": ID, "name": "A", "album_type": "compilation",
                "artists": [{ "name": "B\u{2066}", "uri": format!("spotify:artist:{ID}") }] } }] }),
            0,
        )
        .unwrap()
        .items;

        let tmp = tempfile::tempdir().unwrap();
        let s = Store::new(tmp.path().join("spotify-library"));
        let entry = |rows| Entry {
            account: "me".into(),
            stamp: None,
            total: 1,
            fetched_at: 0,
            rows,
        };
        let cases = [
            (
                Key::Liked,
                entry(Rows::Tracks(
                    tracks
                        .into_iter()
                        .map(|track| TrackRow {
                            track,
                            added_at: None,
                        })
                        .collect(),
                )),
            ),
            (
                Key::Playlists,
                entry(Rows::Playlists(
                    playlists
                        .into_iter()
                        .map(|playlist| PlaylistRow {
                            playlist,
                            snapshot: None,
                        })
                        .collect(),
                )),
            ),
            (
                Key::Albums,
                entry(Rows::Albums(
                    albums
                        .into_iter()
                        .map(|album| AlbumRow {
                            album,
                            added_at: None,
                        })
                        .collect(),
                )),
            ),
        ];
        for (key, e) in &cases {
            assert!(s.save(key, e));
            assert_eq!(s.load(key).as_ref(), Some(e), "{key:?}");
        }
    }
}
