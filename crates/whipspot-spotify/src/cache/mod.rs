//! The Spotify library cache (D1, D3, D8 and D11 of liked-cache): the user's library lists kept
//! in memory and, once complete, on disk under `<cache_dir>/spotify-library/`, per account, so a
//! start shows them without a request. Deleting the folder is always safe.
//!
//! Rules every list follows:
//! * Nothing is served from memory or disk while no Web login is stored
//!   ([`WebTokens::login_stored`]); the call goes to the Web API as before.
//! * A generation, bumped by [`LibraryCache::clear`] (every Web login and logout, and any
//!   `WebNotLoggedIn`), guards every install and every file write: a walk or a write that began
//!   before a clear discards its result.
//! * Only complete lists go to disk; the files are written in the background, the current entry
//!   at write time, under a lock that [`LibraryCache::clear`] also takes.
//! * The account: the first serve from disk in a generation starts one `me()` check, and every
//!   walk asks `me()` before it installs; a different account clears everything and sends one
//!   `LibraryChanged`. A failed `me()` keeps serving.
//! * No std lock is held across an `.await`.
//! * Search answers (10 minutes) and artist, release and explored-album answers (1 hour) are kept
//!   in memory only, at most 64 of each, never on disk, emptied by the same clear; an error is
//!   never kept and nothing about a query is logged.
//!
//! Logs name the list's kind and counts only, never an id, a name or the account.

pub(crate) mod liked;
pub(crate) mod store;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use whipspot_core::events::UiEvent;
use whipspot_core::provider::{AlbumDetail, ArtistPage, ReleaseGroup};

use crate::auth_manager::WebTokens;
use crate::provider::ID;
use crate::uri::{album_uri_id, is_spotify_id};
use crate::webapi::model::{StampedAlbumPage, StampedPlaylistPage};
use crate::webapi::{
    AlbumPage, Error, Fingerprint, LIBRARY_MAX_ROWS, PlaylistPage, TrackPage, WebApi,
};
use store::{AlbumRow, Entry, Key, PlaylistRow, Rows, Store, TrackRow};

/// Rows a page served from the cache carries (the UI appends any page size).
pub(crate) const CACHED_PAGE: usize = 500;

/// How long an album's tracks are served from the cache (D3 of liked-cache): an album's track
/// list almost never changes, and nothing tells the cache when it does.
const ALBUM_TTL_SECS: u64 = 30 * 24 * 60 * 60;

/// How long a search answer is kept in memory (D3 of liked-cache).
const SEARCH_TTL_SECS: u64 = 10 * 60;

/// How long an artist page, an artist's releases or an explored album is kept in memory.
const EXPLORE_TTL_SECS: u64 = 60 * 60;

/// Answers each short-lived memory map keeps (search; explore).
const MEMO_MAX: usize = 64;

/// Seconds since the Unix epoch; injected so a test can move time.
type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub(crate) struct LibraryCache {
    store: Arc<Store>,
    api: Arc<WebApi>,
    tokens: WebTokens,
    events: broadcast::Sender<UiEvent>,
    /// Bumped by [`LibraryCache::clear`], always under `state`'s lock.
    generation: AtomicU64,
    state: Mutex<State>,
    /// Serialises file writes with the clear (held only inside blocking code).
    disk: Arc<Mutex<()>>,
    /// One disk load at a time.
    load_lock: tokio::sync::Mutex<()>,
    /// One account check at a time, so two checks never both ask for the user.
    account_lock: tokio::sync::Mutex<()>,
    /// One walk or sync of Liked at a time (serving never takes it).
    liked_sync: tokio::sync::Mutex<()>,
    /// One network fetch of the Liked prefix's next page at a time, so the background fill and
    /// the UI's paging never fetch the same page twice.
    prefix_fetch: tokio::sync::Mutex<()>,
    /// Background tasks, kept so tests can wait for them.
    tasks: Mutex<Vec<JoinHandle<()>>>,
    clock: Mutex<Clock>,
}

/// What an answer kept for a while is asked by (search: the exact query text, kept in memory
/// only; explore: a URI, its release group and offset).
#[derive(Clone, PartialEq, Eq, Hash)]
enum MemoKey {
    Songs(String, u32),
    Albums(String, u32),
    Playlists(String, u32),
    Artist(String),
    Album(String),
    Releases(String, ReleaseGroup, u32),
}

/// A kept answer.
#[derive(Clone)]
enum MemoVal {
    Tracks(TrackPage),
    Albums(AlbumPage),
    Playlists(PlaylistPage),
    Artist(ArtistPage),
    Album(AlbumDetail),
}

/// A bounded map of answers with an expiry on the injected clock; the oldest answer leaves when
/// it is full. Never persisted.
#[derive(Default)]
struct Memo {
    map: HashMap<MemoKey, (u64, MemoVal)>,
    /// Keys, oldest first.
    order: VecDeque<MemoKey>,
}

impl Memo {
    /// The answer for `key` while it is younger than `ttl` (seconds), else `None` (an expired
    /// one is dropped).
    fn get(&mut self, key: &MemoKey, now: u64, ttl: u64) -> Option<MemoVal> {
        let (at, v) = self.map.get(key)?;
        if now < at.saturating_add(ttl) {
            return Some(v.clone());
        }
        self.remove(key);
        None
    }

    fn remove(&mut self, key: &MemoKey) {
        if self.map.remove(key).is_some() {
            self.order.retain(|k| k != key);
        }
    }

    fn put(&mut self, key: MemoKey, now: u64, v: MemoVal) {
        self.remove(&key);
        while self.order.len() >= MEMO_MAX {
            match self.order.pop_front() {
                Some(old) => {
                    self.map.remove(&old);
                }
                None => break,
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, (now, v));
    }
}

/// Everything a clear resets.
#[derive(Default)]
struct State {
    /// A stored Web login was seen in this generation.
    login_ok: bool,
    /// The account check of a served disk entry was started in this generation.
    verify_started: bool,
    liked: liked::LikedState,
    playlists: ListState,
    albums: ListState,
    /// By playlist id, at most [`store::MAX_PLAYLIST_FILES`].
    playlist_tracks: HashMap<String, ListState>,
    /// By album id, at most [`store::MAX_ALBUM_FILES`].
    album_tracks: HashMap<String, ListState>,
    /// Search answers (memory only, never written to disk).
    search: Memo,
    /// Artist, release and explored-album answers (memory only).
    explore: Memo,
}

impl State {
    /// The state of every list but Liked (which has its own), created when a track list is first
    /// seen; `None` for Liked.
    fn list_mut(&mut self, key: &Key) -> Option<&mut ListState> {
        fn slot<'a>(
            m: &'a mut HashMap<String, ListState>,
            id: &str,
            cap: usize,
        ) -> &'a mut ListState {
            if !m.contains_key(id) && m.len() >= cap {
                // Memory stays bounded: another list is forgotten (it loads again when asked).
                if let Some(k) = m.keys().next().cloned() {
                    m.remove(&k);
                }
            }
            m.entry(id.to_owned()).or_default()
        }
        match key {
            Key::Liked => None,
            Key::Playlists => Some(&mut self.playlists),
            Key::Albums => Some(&mut self.albums),
            Key::Playlist(id) => Some(slot(
                &mut self.playlist_tracks,
                id,
                store::MAX_PLAYLIST_FILES,
            )),
            Key::Album(id) => Some(slot(&mut self.album_tracks, id, store::MAX_ALBUM_FILES)),
        }
    }

    fn list(&self, key: &Key) -> Option<&ListState> {
        match key {
            Key::Liked => None,
            Key::Playlists => Some(&self.playlists),
            Key::Albums => Some(&self.albums),
            Key::Playlist(id) => self.playlist_tracks.get(id),
            Key::Album(id) => self.album_tracks.get(id),
        }
    }

    fn lists(&self) -> impl Iterator<Item = &ListState> {
        [&self.playlists, &self.albums]
            .into_iter()
            .chain(self.playlist_tracks.values())
            .chain(self.album_tracks.values())
    }

    /// Some entry in memory came from disk and no walk has replaced it.
    fn any_from_disk(&self) -> bool {
        self.liked.from_disk || self.lists().any(|l| l.from_disk)
    }

    /// Some entry in memory belongs to an account other than `id`.
    fn any_account_differs(&self, id: &str) -> bool {
        self.liked.entry.as_ref().is_some_and(|e| e.account != id)
            || self
                .lists()
                .any(|l| l.entry.as_ref().is_some_and(|e| e.account != id))
    }
}

/// One list that is not Liked: its complete entry, or the pages fetched so far.
#[derive(Default)]
struct ListState {
    /// The disk was looked at in this generation.
    loaded: bool,
    entry: Option<Arc<Entry>>,
    /// `entry` came from disk and no walk has replaced it yet.
    from_disk: bool,
    /// Network pages from offset 0 on, contiguous (memory only).
    prefix: Vec<(u32, Page)>,
    /// The offset the prefix continues at.
    prefix_next: u32,
    /// The prefix reached the end of the list.
    prefix_done: bool,
    /// Bumped whenever the prefix is dropped, so a page fetched for the old one is not added.
    prefix_epoch: u64,
    /// The snapshot a playlist's prefix was fetched under.
    prefix_stamp: Option<String>,
}

impl ListState {
    fn clear_prefix(&mut self) {
        self.prefix.clear();
        self.prefix_next = 0;
        self.prefix_done = false;
        self.prefix_stamp = None;
    }

    fn reset_prefix(&mut self) {
        self.clear_prefix();
        self.prefix_epoch += 1;
    }
}

/// A page of any list but Liked, as fetched or served.
#[derive(Clone)]
struct Page {
    rows: Rows,
    skipped: u32,
    next_offset: Option<u32>,
    total: Option<u32>,
    truncated: bool,
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn rows_len(r: &Rows) -> usize {
    match r {
        Rows::Tracks(r) => r.len(),
        Rows::Playlists(r) => r.len(),
        Rows::Albums(r) => r.len(),
    }
}

fn rows_slice(r: &Rows, a: usize, b: usize) -> Rows {
    match r {
        Rows::Tracks(r) => Rows::Tracks(r[a..b].to_vec()),
        Rows::Playlists(r) => Rows::Playlists(r[a..b].to_vec()),
        Rows::Albums(r) => Rows::Albums(r[a..b].to_vec()),
    }
}

fn rows_extend(r: &mut Rows, other: &Rows) {
    match (r, other) {
        (Rows::Tracks(a), Rows::Tracks(b)) => a.extend_from_slice(b),
        (Rows::Playlists(a), Rows::Playlists(b)) => a.extend_from_slice(b),
        (Rows::Albums(a), Rows::Albums(b)) => a.extend_from_slice(b),
        _ => {}
    }
}

impl Page {
    fn from_tracks(p: TrackPage) -> Page {
        Page {
            rows: Rows::Tracks(
                p.items
                    .into_iter()
                    .map(|track| TrackRow {
                        track,
                        added_at: None,
                    })
                    .collect(),
            ),
            skipped: p.skipped,
            next_offset: p.next_offset,
            total: p.total,
            truncated: p.truncated,
        }
    }

    fn from_playlists(p: StampedPlaylistPage) -> Page {
        Page {
            rows: Rows::Playlists(
                p.items
                    .into_iter()
                    .map(|(playlist, snapshot)| PlaylistRow { playlist, snapshot })
                    .collect(),
            ),
            skipped: p.skipped,
            next_offset: p.next_offset,
            total: p.total,
            truncated: false,
        }
    }

    fn from_albums(p: StampedAlbumPage) -> Page {
        Page {
            rows: Rows::Albums(
                p.items
                    .into_iter()
                    .map(|(album, added_at)| AlbumRow { album, added_at })
                    .collect(),
            ),
            skipped: p.skipped,
            next_offset: p.next_offset,
            total: p.total,
            truncated: false,
        }
    }

    fn into_tracks(self) -> TrackPage {
        let items = match self.rows {
            Rows::Tracks(r) => r.into_iter().map(|r| r.track).collect(),
            _ => Vec::new(),
        };
        TrackPage {
            items,
            skipped: self.skipped,
            next_offset: self.next_offset,
            total: self.total,
            truncated: self.truncated,
        }
    }

    fn into_playlists(self) -> PlaylistPage {
        let items = match self.rows {
            Rows::Playlists(r) => r.into_iter().map(|r| r.playlist).collect(),
            _ => Vec::new(),
        };
        PlaylistPage {
            items,
            skipped: self.skipped,
            next_offset: self.next_offset,
            total: self.total,
        }
    }

    fn into_albums(self) -> AlbumPage {
        let items = match self.rows {
            Rows::Albums(r) => r.into_iter().map(|r| r.album).collect(),
            _ => Vec::new(),
        };
        AlbumPage {
            items,
            skipped: self.skipped,
            next_offset: self.next_offset,
            total: self.total,
        }
    }
}

/// Rows `offset..offset + CACHED_PAGE` of a complete list.
fn serve(e: &Entry, offset: u32) -> Page {
    let len = rows_len(&e.rows);
    let start = usize::try_from(offset).unwrap_or(usize::MAX).min(len);
    let end = start.saturating_add(CACHED_PAGE).min(len);
    let next_offset = (end < len).then(|| count(end));
    Page {
        rows: rows_slice(&e.rows, start, end),
        skipped: 0,
        next_offset,
        total: Some(count(len)),
        // The cap stopped the walk (the API's total is past it).
        truncated: next_offset.is_none() && e.total > LIBRARY_MAX_ROWS,
    }
}

/// The complete entry a finished prefix makes.
fn entry_from_prefix(key: &Key, ls: &ListState, account: String, now: u64) -> Entry {
    let mut rows = match key {
        Key::Playlists => Rows::Playlists(Vec::new()),
        Key::Albums => Rows::Albums(Vec::new()),
        _ => Rows::Tracks(Vec::new()),
    };
    let mut skipped = 0u32;
    for (_, p) in &ls.prefix {
        rows_extend(&mut rows, &p.rows);
        skipped = skipped.saturating_add(p.skipped);
    }
    let total = ls
        .prefix
        .last()
        .and_then(|(_, p)| p.total)
        .unwrap_or(count(rows_len(&rows)).saturating_add(skipped));
    let stamp = match (&rows, key) {
        (_, Key::Playlist(_)) => ls.prefix_stamp.clone(),
        (Rows::Albums(r), Key::Albums) => r.first().and_then(|r| r.added_at.clone()),
        _ => None,
    };
    Entry {
        account,
        stamp,
        total,
        fetched_at: now,
        rows,
    }
}

/// What makes a list's entry valid right now: `None` when the list may not be cached at all (a
/// playlist that is not in the user's complete playlists entry, or has no snapshot), else
/// `Some(stamp)` with the stamp an entry must carry (`Some` for a playlist's tracks: its
/// `snapshot_id`; `None` for every other list).
fn current_stamp(st: &State, key: &Key) -> Option<Option<String>> {
    match key {
        Key::Liked | Key::Playlists | Key::Albums | Key::Album(_) => Some(None),
        Key::Playlist(id) => match st.playlists.entry.as_deref().map(|e| &e.rows) {
            Some(Rows::Playlists(rows)) => rows
                .iter()
                .find(|r| r.playlist.id == *id)
                .and_then(|r| r.snapshot.clone())
                .map(Some),
            _ => None,
        },
    }
}

/// What [`LibraryCache::plan`] decided for one page request.
enum Plan {
    /// From the complete entry or the prefix.
    Serve(Page),
    /// From the network, and the page continues the prefix.
    Next(Mark),
    /// From the network, kept nowhere.
    Plain,
}

/// What a fetch for the prefix starts under.
struct Mark {
    generation: u64,
    epoch: u64,
    stamp: Option<String>,
}

impl LibraryCache {
    /// The cache over the folder `dir` (`<cache_dir>/spotify-library`). Touches nothing yet.
    pub(crate) fn new(
        dir: PathBuf,
        api: Arc<WebApi>,
        tokens: WebTokens,
        events: broadcast::Sender<UiEvent>,
    ) -> Arc<LibraryCache> {
        Arc::new(LibraryCache {
            store: Arc::new(Store::new(dir)),
            api,
            tokens,
            events,
            generation: AtomicU64::new(0),
            state: Mutex::new(State::default()),
            disk: Arc::new(Mutex::new(())),
            load_lock: tokio::sync::Mutex::new(()),
            account_lock: tokio::sync::Mutex::new(()),
            liked_sync: tokio::sync::Mutex::new(()),
            prefix_fetch: tokio::sync::Mutex::new(()),
            tasks: Mutex::new(Vec::new()),
            clock: Mutex::new(Arc::new(now_secs)),
        })
    }

    fn now(&self) -> u64 {
        let c = self.clock.lock().unwrap_or_else(|e| e.into_inner()).clone();
        c()
    }

    /// Replaces the clock (tests move time with it).
    /// Which map an answer lives in, and for how long.
    fn memo_of<'a>(st: &'a mut State, key: &MemoKey) -> (&'a mut Memo, u64) {
        match key {
            MemoKey::Songs(..) | MemoKey::Albums(..) | MemoKey::Playlists(..) => {
                (&mut st.search, SEARCH_TTL_SECS)
            }
            _ => (&mut st.explore, EXPLORE_TTL_SECS),
        }
    }

    /// The kept answer for `key`, or what `fetch` brings, kept for the next ask. An error is
    /// never kept, and nothing is kept (or served) while no Web login is stored or when a clear
    /// came while the fetch ran. Nothing here is logged: a query is the user's own text.
    async fn memoized<F>(&self, key: MemoKey, fetch: F) -> Result<MemoVal, Error>
    where
        F: Future<Output = Result<MemoVal, Error>>,
    {
        if !self.login_ok().await {
            return fetch.await;
        }
        let now = self.now();
        let g0 = {
            let mut st = self.lock();
            let (m, ttl) = Self::memo_of(&mut st, &key);
            if let Some(v) = m.get(&key, now, ttl) {
                return Ok(v);
            }
            self.generation()
        };
        let v = fetch.await?;
        let mut st = self.lock();
        if self.generation() == g0 {
            let now = self.now();
            Self::memo_of(&mut st, &key).0.put(key, now, v.clone());
        }
        Ok(v)
    }

    /// One page of track search results, kept for 10 minutes.
    pub(crate) async fn search_tracks(&self, query: &str, offset: u32) -> Result<TrackPage, Error> {
        let api = self.api.clone();
        let q = query.to_owned();
        let v = self
            .memoized(MemoKey::Songs(q.clone(), offset), async move {
                api.search_tracks(&q, offset).await.map(MemoVal::Tracks)
            })
            .await?;
        match v {
            MemoVal::Tracks(p) => Ok(p),
            _ => Err(Error::UnexpectedShape),
        }
    }

    /// One page of album search results, kept for 10 minutes.
    pub(crate) async fn search_albums(&self, query: &str, offset: u32) -> Result<AlbumPage, Error> {
        let api = self.api.clone();
        let q = query.to_owned();
        let v = self
            .memoized(MemoKey::Albums(q.clone(), offset), async move {
                api.search_albums(&q, offset).await.map(MemoVal::Albums)
            })
            .await?;
        match v {
            MemoVal::Albums(p) => Ok(p),
            _ => Err(Error::UnexpectedShape),
        }
    }

    /// One page of playlist search results, kept for 10 minutes.
    pub(crate) async fn search_playlists(
        &self,
        query: &str,
        offset: u32,
    ) -> Result<PlaylistPage, Error> {
        let api = self.api.clone();
        let q = query.to_owned();
        let v = self
            .memoized(MemoKey::Playlists(q.clone(), offset), async move {
                api.search_playlists(&q, offset)
                    .await
                    .map(MemoVal::Playlists)
            })
            .await?;
        match v {
            MemoVal::Playlists(p) => Ok(p),
            _ => Err(Error::UnexpectedShape),
        }
    }

    /// An artist page, kept for an hour.
    pub(crate) async fn artist_page(&self, uri: &str) -> Result<ArtistPage, Error> {
        let api = self.api.clone();
        let u = uri.to_owned();
        let v = self
            .memoized(MemoKey::Artist(u.clone()), async move {
                api.artist_page(&u).await.map(MemoVal::Artist)
            })
            .await?;
        match v {
            MemoVal::Artist(p) => Ok(p),
            _ => Err(Error::UnexpectedShape),
        }
    }

    /// An explored album (its header and tracks), kept for an hour.
    pub(crate) async fn album(&self, uri: &str) -> Result<AlbumDetail, Error> {
        let api = self.api.clone();
        let u = uri.to_owned();
        let v = self
            .memoized(MemoKey::Album(u.clone()), async move {
                api.album(&u).await.map(MemoVal::Album)
            })
            .await?;
        match v {
            MemoVal::Album(p) => Ok(p),
            _ => Err(Error::UnexpectedShape),
        }
    }

    /// One page of an artist's releases, kept for an hour.
    pub(crate) async fn artist_releases(
        &self,
        uri: &str,
        group: ReleaseGroup,
        offset: u32,
    ) -> Result<AlbumPage, Error> {
        let api = self.api.clone();
        let u = uri.to_owned();
        let v = self
            .memoized(MemoKey::Releases(u.clone(), group, offset), async move {
                api.artist_releases(&u, group, offset)
                    .await
                    .map(MemoVal::Albums)
            })
            .await?;
        match v {
            MemoVal::Albums(p) => Ok(p),
            _ => Err(Error::UnexpectedShape),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_clock(&self, c: Clock) {
        *self.clock.lock().unwrap_or_else(|e| e.into_inner()) = c;
    }

    /// The current generation (a watch check reads it before its fingerprint).
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the cache may serve: a Web login is stored. Asked of the store once per
    /// generation (a clear, which every login change causes, asks again).
    pub(crate) async fn login_ok(&self) -> bool {
        let g0 = {
            let st = self.lock();
            if st.login_ok {
                return true;
            }
            self.generation()
        };
        let tokens = self.tokens.clone();
        let stored = tokio::task::spawn_blocking(move || tokens.login_stored())
            .await
            .unwrap_or(false);
        if stored {
            let mut st = self.lock();
            if self.generation() == g0 {
                st.login_ok = true;
            }
        }
        stored
    }

    /// Forget every list, in memory and on disk (the Web login changed or ended, or the account
    /// differs). Anything begun before it discards its result.
    pub(crate) async fn clear(&self) {
        // Exclusive with a disk load across the bump and the deletion: a load either ends
        // before (and is reset here) or reads the folder after it is empty.
        let _l = self.load_lock.lock().await;
        {
            let mut st = self.lock();
            self.generation.fetch_add(1, Ordering::SeqCst);
            *st = State::default();
        }
        let (store, disk) = (self.store.clone(), self.disk.clone());
        // The files go under the disk lock, so a write that was waiting sees the new generation.
        let _ = tokio::task::spawn_blocking(move || {
            let _d = disk.lock().unwrap_or_else(|e| e.into_inner());
            store.clear();
        })
        .await;
        log::info!("spotify cache: cleared");
    }

    /// `WebNotLoggedIn` from any Web API call means the stored login is gone: clear.
    pub(crate) async fn on_error(&self, e: &Error) {
        if *e == Error::WebNotLoggedIn {
            self.clear().await;
        }
    }

    /// One `LibraryChanged` for this provider (no receivers is fine).
    fn changed(&self) {
        log::info!("spotify cache: a list changed, lists reload");
        let _ = self.events.send(UiEvent::LibraryChanged {
            provider: ID.to_owned(),
        });
    }

    fn spawn<F>(self: &Arc<Self>, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let h = tokio::spawn(fut);
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.retain(|t| !t.is_finished());
        tasks.push(h);
    }

    /// Writes the current Liked entry in the background, unless a clear came first.
    fn persist_liked(self: &Arc<Self>, g0: u64) {
        let this = self.clone();
        let h = tokio::task::spawn_blocking(move || {
            let _d = this.disk.lock().unwrap_or_else(|e| e.into_inner());
            let entry = {
                let st = this.lock();
                if this.generation() != g0 {
                    return;
                }
                st.liked.entry.clone()
            };
            if let Some(e) = entry {
                this.store.save(&Key::Liked, &e);
            }
        });
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.retain(|t| !t.is_finished());
        tasks.push(h);
    }

    /// The first serve from disk in a generation starts one account check.
    fn verify_once(self: &Arc<Self>) {
        let g0 = {
            let mut st = self.lock();
            if st.verify_started || !st.any_from_disk() {
                return;
            }
            st.verify_started = true;
            self.generation()
        };
        let this = self.clone();
        self.spawn(async move {
            this.account_check(g0).await;
        });
    }

    /// `me()`, compared with the account of every entry: `Some(id)` when it matches (or there is
    /// nothing to compare), `None` when it failed or differed (then everything was cleared and
    /// one `LibraryChanged` sent).
    async fn account_check(&self, g0: u64) -> Option<String> {
        let (id, cleared) = self.account_match(g0).await;
        if cleared {
            self.changed();
        }
        id
    }

    /// [`LibraryCache::account_check`] without the event: the flag says everything was cleared
    /// because the lists belong to another account.
    async fn account_match(&self, g0: u64) -> (Option<String>, bool) {
        let _one = self.account_lock.lock().await;
        match self.api.me().await {
            Ok(id) => {
                let differs = {
                    let st = self.lock();
                    self.generation() == g0 && st.any_account_differs(&id)
                };
                if differs {
                    log::warn!("spotify cache: the lists belong to another account, cleared");
                    self.clear().await;
                    return (None, true);
                }
                (Some(id), false)
            }
            Err(e) => {
                self.on_error(&e).await;
                (None, false)
            }
        }
    }

    // The other lists (step 3b of liked-cache): the playlists list, saved albums, a playlist's
    // tracks and an album's tracks. They follow Liked's serving rules: a complete entry serves
    // pages of 500 rows with no request; without one, the pages fetched from offset 0 on are
    // kept (the prefix, memory only) and served again; the entry is built and written only once
    // the prefix reaches the end of the list. There is no background fill: the UI's own paging
    // (or a typed filter's) completes a list.

    /// One page of the user's playlists.
    pub(crate) async fn playlists(self: &Arc<Self>, offset: u32) -> Result<PlaylistPage, Error> {
        Ok(self
            .list_page(Key::Playlists, offset)
            .await?
            .into_playlists())
    }

    /// One page of the user's saved albums.
    pub(crate) async fn saved_albums(self: &Arc<Self>, offset: u32) -> Result<AlbumPage, Error> {
        Ok(self.list_page(Key::Albums, offset).await?.into_albums())
    }

    /// One page of a playlist's tracks.
    pub(crate) async fn playlist_items(
        self: &Arc<Self>,
        id: &str,
        offset: u32,
    ) -> Result<TrackPage, Error> {
        Ok(self
            .list_page(Key::Playlist(id.to_owned()), offset)
            .await?
            .into_tracks())
    }

    /// One page of an album's tracks.
    pub(crate) async fn album_tracks(
        self: &Arc<Self>,
        id: &str,
        offset: u32,
    ) -> Result<TrackPage, Error> {
        Ok(self
            .list_page(Key::Album(id.to_owned()), offset)
            .await?
            .into_tracks())
    }

    /// One page from the network; a `WebNotLoggedIn` clears the cache.
    async fn fetch_page(&self, key: &Key, offset: u32) -> Result<Page, Error> {
        let r = match key {
            Key::Playlists => self
                .api
                .playlists_stamped(offset)
                .await
                .map(Page::from_playlists),
            Key::Albums => self
                .api
                .saved_albums_stamped(offset)
                .await
                .map(Page::from_albums),
            Key::Playlist(id) => self
                .api
                .playlist_items(id, offset)
                .await
                .map(Page::from_tracks),
            Key::Album(id) => self
                .api
                .album_tracks(id, offset)
                .await
                .map(Page::from_tracks),
            Key::Liked => self.api.liked_tracks(offset).await.map(Page::from_tracks),
        };
        if let Err(e) = &r {
            self.on_error(e).await;
        }
        r
    }

    async fn list_page(self: &Arc<Self>, key: Key, offset: u32) -> Result<Page, Error> {
        // The Web API's own argument checks, first, as there.
        if let Key::Playlist(id) | Key::Album(id) = &key
            && !is_spotify_id(id)
        {
            return Err(Error::InvalidId);
        }
        if offset >= LIBRARY_MAX_ROWS {
            return Err(Error::InvalidOffset);
        }
        if !self.login_ok().await {
            return self.fetch_page(&key, offset).await;
        }
        if matches!(key, Key::Playlist(_)) {
            // A playlist's tracks are valid by its snapshot in the playlists entry.
            self.load_list(&Key::Playlists).await;
        }
        self.load_list(&key).await;
        let (plan, remove_file) = self.plan(&key, offset);
        if remove_file {
            self.remove_file(&key).await;
        }
        match plan {
            Plan::Serve(page) => {
                log::debug!(
                    "spotify cache: a page from cache ({} rows)",
                    rows_len(&page.rows)
                );
                self.verify_once();
                // A finished prefix whose account check failed is installed on a later look.
                self.try_complete(&key).await;
                Ok(page)
            }
            Plan::Next(mark) => {
                let page = self.fetch_page(&key, offset).await?;
                self.append(&key, &mark, offset, &page);
                self.try_complete(&key).await;
                Ok(page)
            }
            Plan::Plain => self.fetch_page(&key, offset).await,
        }
    }

    /// Looks at the file of `key` once per generation.
    async fn load_list(&self, key: &Key) {
        let loaded_already = |c: &Self| c.lock().list(key).is_some_and(|l| l.loaded);
        if loaded_already(self) {
            return;
        }
        let _l = self.load_lock.lock().await;
        if loaded_already(self) {
            return;
        }
        let g0 = self.generation();
        let (store, k) = (self.store.clone(), key.clone());
        let loaded = tokio::task::spawn_blocking(move || store.load(&k))
            .await
            .ok()
            .flatten();
        let mut st = self.lock();
        if self.generation() != g0 {
            return;
        }
        let Some(ls) = st.list_mut(key) else {
            return;
        };
        if ls.loaded {
            return;
        }
        ls.loaded = true;
        let Some(e) = loaded else {
            return;
        };
        if ls.entry.is_none() {
            log::info!(
                "spotify cache: a list loaded from disk ({} rows)",
                rows_len(&e.rows)
            );
            ls.entry = Some(Arc::new(e));
            ls.from_disk = true;
            // This entry's account is not checked yet.
            st.verify_started = false;
        }
    }

    /// Decides one page request (see [`Plan`]), dropping an entry that is no longer valid; the
    /// flag says its file should go too.
    fn plan(&self, key: &Key, offset: u32) -> (Plan, bool) {
        let now = self.now();
        let mut st = self.lock();
        let generation = self.generation();
        let cur = current_stamp(&st, key);
        let Some(ls) = st.list_mut(key) else {
            return (Plan::Plain, false);
        };
        let Some(cur) = cur else {
            // Not a list the cache may keep (a playlist that is not the user's).
            let had = ls.entry.take().is_some();
            ls.from_disk = false;
            ls.reset_prefix();
            return (Plan::Plain, had);
        };
        let mut remove = false;
        if let Some(e) = &ls.entry {
            let stale = match key {
                Key::Playlist(_) => e.stamp != cur,
                Key::Album(_) => now.saturating_sub(e.fetched_at) > ALBUM_TTL_SECS,
                _ => false,
            };
            if stale {
                log::info!("spotify cache: a list went stale, dropped");
                ls.entry = None;
                ls.from_disk = false;
                ls.reset_prefix();
                remove = true;
            }
        }
        if let Some(e) = &ls.entry {
            return (Plan::Serve(serve(e, offset)), false);
        }
        if !ls.prefix.is_empty() && ls.prefix_stamp != cur {
            ls.reset_prefix();
        }
        if let Some((_, p)) = ls.prefix.iter().find(|(o, _)| *o == offset) {
            return (Plan::Serve(p.clone()), remove);
        }
        if !ls.prefix_done && ls.prefix_next == offset {
            let mark = Mark {
                generation,
                epoch: ls.prefix_epoch,
                stamp: cur,
            };
            return (Plan::Next(mark), remove);
        }
        (Plan::Plain, remove)
    }

    /// Adds `page` to the prefix when it continues it, in the generation, epoch and snapshot it
    /// was fetched in.
    fn append(&self, key: &Key, mark: &Mark, offset: u32, page: &Page) {
        let mut st = self.lock();
        if self.generation() != mark.generation
            || current_stamp(&st, key) != Some(mark.stamp.clone())
        {
            return;
        }
        let Some(ls) = st.list_mut(key) else {
            return;
        };
        if ls.prefix_epoch != mark.epoch
            || ls.entry.is_some()
            || ls.prefix_done
            || ls.prefix_next != offset
        {
            return;
        }
        if ls.prefix.is_empty() {
            ls.prefix_stamp = mark.stamp.clone();
        } else if ls.prefix_stamp != mark.stamp {
            return;
        }
        match page.next_offset {
            Some(n) if n > offset => ls.prefix_next = n,
            _ => ls.prefix_done = true,
        }
        ls.prefix.push((offset, page.clone()));
    }

    /// Turns a prefix that reached the end into the complete entry and writes it, unless a clear,
    /// a drop or a snapshot change came first, or the account check fails (then a later look
    /// tries again).
    async fn try_complete(self: &Arc<Self>, key: &Key) {
        let (g0, epoch) = {
            let st = self.lock();
            let Some(ls) = st.list(key) else {
                return;
            };
            if ls.entry.is_some() || !ls.prefix_done {
                return;
            }
            (self.generation(), ls.prefix_epoch)
        };
        let Some(account) = self.account_check(g0).await else {
            return;
        };
        let now = self.now();
        {
            let mut st = self.lock();
            if self.generation() != g0 {
                return;
            }
            let cur = current_stamp(&st, key);
            let Some(ls) = st.list_mut(key) else {
                return;
            };
            if ls.entry.is_some()
                || !ls.prefix_done
                || ls.prefix_epoch != epoch
                || cur != Some(ls.prefix_stamp.clone())
            {
                return;
            }
            let entry = entry_from_prefix(key, ls, account, now);
            log::info!(
                "spotify cache: a list filled from network ({} rows)",
                rows_len(&entry.rows)
            );
            ls.entry = Some(Arc::new(entry));
            ls.from_disk = false;
            ls.clear_prefix();
        }
        self.persist(key.clone(), g0);
    }

    /// The complete entry of `key`, if any.
    fn complete_list(&self, key: &Key) -> Option<Arc<Entry>> {
        self.lock().list(key).and_then(|l| l.entry.clone())
    }

    /// Writes the current entry of `key` in the background, unless a clear came first or (for a
    /// playlist's tracks) its snapshot moved on.
    fn persist(self: &Arc<Self>, key: Key, g0: u64) {
        let this = self.clone();
        let h = tokio::task::spawn_blocking(move || {
            let _d = this.disk.lock().unwrap_or_else(|e| e.into_inner());
            let entry = {
                let st = this.lock();
                if this.generation() != g0 {
                    return;
                }
                let valid = match (&key, current_stamp(&st, &key)) {
                    (_, None) => false,
                    (Key::Playlist(_), Some(cur)) => st
                        .list(&key)
                        .and_then(|l| l.entry.as_ref())
                        .is_some_and(|e| e.stamp == cur),
                    _ => true,
                };
                if !valid {
                    return;
                }
                st.list(&key).and_then(|l| l.entry.clone())
            };
            if let Some(e) = entry
                && this.store.save(&key, &e)
                && matches!(key, Key::Playlist(_) | Key::Album(_))
            {
                this.store.evict();
            }
        });
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.retain(|t| !t.is_finished());
        tasks.push(h);
    }

    /// Deletes the file of `key` (under the disk lock, so a write in flight is ordered with it).
    async fn remove_file(&self, key: &Key) {
        let (store, disk, k) = (self.store.clone(), self.disk.clone(), key.clone());
        let _ = tokio::task::spawn_blocking(move || {
            let _d = disk.lock().unwrap_or_else(|e| e.into_inner());
            store.remove(&k);
        })
        .await;
    }

    /// After a successful `set_liked`: an album forgets the saved-albums entry (it reloads, paced,
    /// on the next serve), a track follows Liked's rules.
    pub(crate) async fn after_set_saved(self: &Arc<Self>, uri: &str, liked: bool) {
        if album_uri_id(uri).is_none() {
            self.after_set_liked(uri, liked).await;
            return;
        }
        if !self.login_ok().await {
            return;
        }
        // A write may be the first library call of a session: the entry to drop is on disk.
        self.load_list(&Key::Albums).await;
        {
            let mut st = self.lock();
            let ls = &mut st.albums;
            ls.entry = None;
            ls.from_disk = false;
            // A page of the old list still in flight is not added.
            ls.reset_prefix();
        }
        self.remove_file(&Key::Albums).await;
    }

    // The watch's reconcile (step 4 of liked-cache): each check's fingerprint is compared with
    // the lists in the cache, list by list, before the watch decides whether to send its one
    // `LibraryChanged`. Every part is on its own: one that fails keeps its entry, and the next
    // check, comparing again, retries it.

    /// Brings the cache in line with `fp`, read in generation `g0`; a clear since then makes it do
    /// nothing. Sends no `LibraryChanged` for what it changes before it returns (a full reload it
    /// starts in the background sends its own when it installs). True when a list changed now.
    pub(crate) async fn reconcile(self: &Arc<Self>, g0: u64, fp: &Fingerprint) -> bool {
        if self.generation() != g0 || !self.login_ok().await {
            return false;
        }
        // `me()` is the fingerprint's own, cached: no request.
        let (account, cleared) = self.account_match(g0).await;
        if cleared {
            // Another account's lists were wiped: the UI reloads them.
            return true;
        }
        let Some(account) = account else {
            return false;
        };
        let mut changed = self.reconcile_playlists(g0, fp, &account).await;
        changed |= self
            .reconcile_liked(g0, (fp.liked_total, fp.liked_newest.clone()), true)
            .await;
        changed |= self.reconcile_albums(g0, fp, &account).await;
        changed && self.generation() == g0
    }

    /// The playlists entry against the fingerprint's rows (no request): replaced when a row
    /// differs (a complete fingerprint), dropped when the rows it has differ from the entry's
    /// first ones (a fingerprint stopped by its page bound). A playlist whose snapshot changed or
    /// that left the list loses its tracks entry, in memory and on disk.
    async fn reconcile_playlists(
        self: &Arc<Self>,
        g0: u64,
        fp: &Fingerprint,
        account: &str,
    ) -> bool {
        self.load_list(&Key::Playlists).await;
        let fresh: Vec<PlaylistRow> = fp
            .playlist_rows
            .iter()
            .map(|(playlist, snapshot)| PlaylistRow {
                playlist: playlist.clone(),
                snapshot: snapshot.clone(),
            })
            .collect();
        let now = self.now();
        let (replaced, dropped, stale) = {
            let mut st = self.lock();
            if self.generation() != g0 {
                return false;
            }
            let old: Option<Vec<PlaylistRow>> = match st.playlists.entry.as_deref().map(|e| &e.rows)
            {
                Some(Rows::Playlists(r)) => Some(r.clone()),
                _ => None,
            };
            let same = match &old {
                Some(o) if fp.playlists_complete => *o == fresh,
                Some(o) => o.len() >= fresh.len() && o[..fresh.len()] == fresh[..],
                // Nothing to compare: a complete fingerprint makes the entry, free.
                None => !fp.playlists_complete,
            };
            if same {
                return false;
            }
            let ls = &mut st.playlists;
            let dropped = !fp.playlists_complete;
            ls.entry = (!dropped).then(|| {
                Arc::new(Entry {
                    account: account.to_owned(),
                    stamp: None,
                    total: fp.playlists_total,
                    fetched_at: now,
                    rows: Rows::Playlists(fresh),
                })
            });
            ls.from_disk = false;
            ls.loaded = true;
            ls.reset_prefix();
            // Every playlist whose tracks entry is no longer valid: in the old entry or in memory,
            // with a snapshot other than the new entry's (none when it is gone or was dropped).
            let mut stale: Vec<String> = old
                .iter()
                .flatten()
                .map(|r| r.playlist.id.clone())
                .chain(st.playlist_tracks.keys().cloned())
                .collect();
            stale.sort();
            stale.dedup();
            stale.retain(|id| {
                let cur = current_stamp(&st, &Key::Playlist(id.clone())).flatten();
                let had = old
                    .iter()
                    .flatten()
                    .find(|r| r.playlist.id == *id)
                    .and_then(|r| r.snapshot.clone());
                let mem = st
                    .playlist_tracks
                    .get(id)
                    .and_then(|l| l.entry.as_ref())
                    .map(|e| e.stamp.clone());
                cur.is_none() || cur != had || mem.is_some_and(|m| m != cur)
            });
            for id in &stale {
                if let Some(l) = st.playlist_tracks.get_mut(id) {
                    l.entry = None;
                    l.from_disk = false;
                    l.reset_prefix();
                }
            }
            (old.is_some(), dropped, stale)
        };
        log::info!(
            "spotify cache: playlists list {} from the library check ({} track lists dropped)",
            if dropped { "dropped" } else { "replaced" },
            stale.len()
        );
        let (store, disk) = (self.store.clone(), self.disk.clone());
        let _ = tokio::task::spawn_blocking(move || {
            let _d = disk.lock().unwrap_or_else(|e| e.into_inner());
            if dropped {
                store.remove(&Key::Playlists);
            }
            for id in stale {
                store.remove(&Key::Playlist(id));
            }
        })
        .await;
        if !dropped {
            self.persist(Key::Playlists, g0);
        }
        replaced
    }

    /// Saved albums against the fingerprint's stamp: when a complete entry's (total, newest
    /// `added_at`) differs, the whole list is walked again, paced, and replaces it. A failed walk
    /// keeps the old entry; an in-app save or removal during the walk (which drops the entry)
    /// discards it. True when the rows changed.
    async fn reconcile_albums(self: &Arc<Self>, g0: u64, fp: &Fingerprint, account: &str) -> bool {
        self.load_list(&Key::Albums).await;
        let (epoch, old_rows) = {
            let st = self.lock();
            if self.generation() != g0 {
                return false;
            }
            let Some(e) = &st.albums.entry else {
                // No complete list: the UI's paging fills it.
                return false;
            };
            if e.total == fp.albums_total && e.stamp == fp.albums_newest {
                return false;
            }
            (st.albums.prefix_epoch, e.rows.clone())
        };
        let mut walk = ListState::default();
        let mut offset = 0;
        loop {
            if offset > 0 {
                self.api.bulk_pause().await;
            }
            if self.generation() != g0 {
                return false;
            }
            let page = match self.fetch_page(&Key::Albums, offset).await {
                Ok(p) => p,
                Err(e) => {
                    log::info!("spotify cache: saved albums reload stopped ({})", e.kind());
                    return false;
                }
            };
            let next = page.next_offset;
            walk.prefix.push((offset, page));
            match next {
                Some(n) if n > offset => offset = n,
                _ => break,
            }
        }
        let entry = entry_from_prefix(&Key::Albums, &walk, account.to_owned(), self.now());
        let changed = entry.rows != old_rows;
        {
            let mut st = self.lock();
            if self.generation() != g0 {
                return false;
            }
            let ls = &mut st.albums;
            if ls.prefix_epoch != epoch || ls.entry.is_none() {
                return false;
            }
            log::info!(
                "spotify cache: saved albums reloaded from network ({} rows)",
                rows_len(&entry.rows)
            );
            ls.entry = Some(Arc::new(entry));
            ls.from_disk = false;
            ls.reset_prefix();
        }
        self.persist(Key::Albums, g0);
        changed
    }

    /// Waits for every background task (tests).
    #[cfg(test)]
    pub(crate) async fn settle(&self) {
        loop {
            let tasks: Vec<JoinHandle<()>> =
                std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
            if tasks.is_empty() {
                return;
            }
            for t in tasks {
                let _ = t.await;
            }
        }
    }
}

/// Seconds since the Unix epoch (0 when the clock is before it).
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
