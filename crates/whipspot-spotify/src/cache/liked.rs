//! Liked songs in the cache (D4 of liked-cache).
//!
//! * A complete entry serves every page (500 rows) and every like-state read of a track, with no
//!   request.
//! * Without one, pages come from the network as before and the contiguous run of them from
//!   offset 0 (the prefix, memory only) is kept and served again; a background fill continues it
//!   from its end, [`crate::webapi::pace::BULK_GAP`] between pages, until the list is complete,
//!   then installs and writes it. A fill that stopped (an error) resumes from the prefix on the
//!   next page request.
//! * A head sync fetches from the top until the newest cached row (uri and `added_at`), at most
//!   [`HEAD_MAX_PAGES`] pages, merges (a re-liked song moves up) and installs only when the counts
//!   agree; anything else starts a full reload in the background, the old rows serving until it
//!   installs.
//! * An in-app unlike removes the row locally; an in-app like runs a head sync. Neither waits for
//!   a running walk: an unlike made during one (or a re-like of a row already listed, which moves
//!   rows up too) makes the walk run again; a like of a new song does not (it only shifts rows
//!   down, which the dedup absorbs): the walk installs with its total minus those likes, and a
//!   head sync follows it and adds them.

use std::collections::HashSet;
use std::sync::Arc;

use super::store::{Entry, Key, Rows, TrackRow};
use super::{CACHED_PAGE, LibraryCache, now_secs};
use crate::uri::{album_uri_id, parse_track_uri};
use crate::webapi::model::LikedPage;
use crate::webapi::{Error, LIBRARY_MAX_ROWS, TrackPage};

/// Most pages a head sync fetches before it gives up and reloads the whole list.
pub(crate) const HEAD_MAX_PAGES: u32 = 4;

/// What a fingerprint says of Liked: the total and the newest `added_at`.
pub(crate) type LikedStamp = (u32, Option<String>);

#[derive(Default)]
pub(super) struct LikedState {
    /// The disk was looked at in this generation.
    loaded: bool,
    /// The complete list.
    pub(super) entry: Option<Arc<Entry>>,
    /// `entry` came from disk and no walk has replaced it yet.
    pub(super) from_disk: bool,
    /// Network pages from offset 0 on, contiguous (memory only).
    prefix: Vec<PrefixPage>,
    /// The offset the prefix continues at.
    prefix_next: u32,
    /// The prefix reached the end of the list.
    prefix_done: bool,
    fill_running: bool,
    reload_running: bool,
    /// A walk or sync holds `liked_sync`.
    syncing: bool,
    /// A like or unlike was made in the app while a sync or reload ran: its result is
    /// discarded (the list it read may have shifted under it).
    dirty: bool,
    /// The uris of songs not in the list liked in the app while a walk or sync ran. A reload
    /// keeps its result past them (see [`LibraryCache::install_liked`]); a head sync does not.
    liked_during: Vec<String>,
    /// Bumped whenever the prefix is dropped, so a page fetched for the old one is not added.
    prefix_epoch: u64,
    /// A like was made in the app: a head sync follows as soon as a complete list exists and
    /// no walk holds the list.
    resync: bool,
}

/// What [`LibraryCache::install_liked`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Installed {
    Yes,
    /// A like or unlike in the app during the sync: nothing installed.
    Dirty,
    /// A clear came first: nothing installed.
    Stale,
}

struct PrefixPage {
    offset: u32,
    page: LikedPage,
}

fn rows(e: &Entry) -> &[TrackRow] {
    match &e.rows {
        Rows::Tracks(r) => r,
        _ => &[],
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn newest(rows: &[TrackRow]) -> Option<String> {
    rows.first().and_then(|r| r.added_at.clone())
}

/// Exactly `spotify:track:<22 base62>`: the only URIs Liked answers for.
fn is_track_uri(u: &str) -> bool {
    parse_track_uri(u).as_deref() == Some(u)
}

/// Rows `offset..offset + CACHED_PAGE` of a complete list.
fn serve(e: &Entry, offset: u32) -> TrackPage {
    let rows = rows(e);
    let len = rows.len();
    let start = usize::try_from(offset).unwrap_or(usize::MAX).min(len);
    let end = start.saturating_add(CACHED_PAGE).min(len);
    let next_offset = (end < len).then(|| count(end));
    TrackPage {
        items: rows[start..end].iter().map(|r| r.track.clone()).collect(),
        skipped: 0,
        next_offset,
        total: Some(count(len)),
        // The cap stopped the walk (the API's total is past it).
        truncated: next_offset.is_none() && e.total > LIBRARY_MAX_ROWS,
    }
}

fn to_track_page(p: &LikedPage) -> TrackPage {
    let items: Vec<_> = p.entries.iter().flatten().map(|(t, _)| t.clone()).collect();
    TrackPage {
        skipped: count(p.entries.len() - items.len()),
        items,
        next_offset: p.next_offset,
        total: p.total,
        truncated: p.truncated,
    }
}

/// The first row of each uri, in order.
fn dedup(rows: Vec<TrackRow>) -> Vec<TrackRow> {
    let mut seen = HashSet::new();
    rows.into_iter()
        .filter(|r| seen.insert(r.track.uri.clone()))
        .collect()
}

/// A complete Liked entry; `total` is the API's (rows plus the entries it skipped).
fn liked_entry(account: String, rows: Vec<TrackRow>, total: u32) -> Entry {
    Entry {
        account,
        stamp: newest(&rows),
        total,
        fetched_at: now_secs(),
        rows: Rows::Tracks(rows),
    }
}

fn entry_from_prefix(l: &LikedState, account: String) -> Entry {
    let mut rows = Vec::new();
    let mut skipped = 0u32;
    for e in l.prefix.iter().flat_map(|p| &p.page.entries) {
        match e {
            Some((t, a)) => rows.push(TrackRow {
                track: t.clone(),
                added_at: a.clone(),
            }),
            None => skipped += 1,
        }
    }
    let total = l
        .prefix
        .last()
        .and_then(|p| p.page.total)
        .unwrap_or(count(rows.len()).saturating_add(skipped));
    liked_entry(account, dedup(rows), total)
}

/// Marks a walk or sync of Liked as running while it lives (its holder has `liked_sync`).
struct SyncGuard<'a> {
    cache: &'a LibraryCache,
    g0: u64,
}

impl<'a> SyncGuard<'a> {
    fn new(cache: &'a LibraryCache, g0: u64) -> SyncGuard<'a> {
        let mut st = cache.lock();
        if cache.generation() == g0 {
            st.liked.syncing = true;
            st.liked.dirty = false;
            st.liked.liked_during.clear();
        }
        SyncGuard { cache, g0 }
    }
}

impl Drop for SyncGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.cache.lock();
        if self.cache.generation() == self.g0 {
            st.liked.syncing = false;
        }
    }
}

impl LibraryCache {
    /// Looks at `liked.json` once per generation.
    async fn load_liked(&self) {
        if self.lock().liked.loaded {
            return;
        }
        let _l = self.load_lock.lock().await;
        let g0 = {
            let st = self.lock();
            if st.liked.loaded {
                return;
            }
            self.generation()
        };
        let store = self.store.clone();
        let loaded = tokio::task::spawn_blocking(move || store.load(&Key::Liked))
            .await
            .ok()
            .flatten();
        let mut st = self.lock();
        if self.generation() != g0 || st.liked.loaded {
            return;
        }
        st.liked.loaded = true;
        if let Some(e) = loaded.filter(|e| matches!(e.rows, Rows::Tracks(_)))
            && st.liked.entry.is_none()
        {
            log::info!(
                "spotify cache: liked loaded from disk ({} rows)",
                rows(&e).len()
            );
            st.liked.entry = Some(Arc::new(e));
            st.liked.from_disk = true;
        }
    }

    fn complete_liked(&self) -> Option<Arc<Entry>> {
        self.lock().liked.entry.clone()
    }

    /// One page of Liked (see the module doc). Without a stored Web login it is the Web API's
    /// own call, which fails as before.
    pub(crate) async fn liked_tracks(self: &Arc<Self>, offset: u32) -> Result<TrackPage, Error> {
        if !self.login_ok().await {
            let r = self.api.liked_tracks(offset).await;
            if let Err(e) = &r {
                self.on_error(e).await;
            }
            return r;
        }
        if offset >= LIBRARY_MAX_ROWS {
            return Err(Error::InvalidOffset);
        }
        self.load_liked().await;
        if let Some(e) = self.complete_liked() {
            self.verify_once();
            let page = serve(&e, offset);
            log::debug!(
                "spotify cache: liked page from cache ({} rows)",
                page.items.len()
            );
            return Ok(page);
        }
        let page = self.liked_from_prefix(offset).await?;
        self.ensure_fill();
        Ok(page)
    }

    async fn liked_from_prefix(self: &Arc<Self>, offset: u32) -> Result<TrackPage, Error> {
        if let Some(p) = self.prefix_page(offset) {
            return Ok(p);
        }
        if !self.is_prefix_next(offset) {
            return self.fetch_liked(offset).await.map(|p| to_track_page(&p));
        }
        let _f = self.prefix_fetch.lock().await;
        // The fill may have fetched it while this call waited.
        if let Some(p) = self.prefix_page(offset) {
            return Ok(p);
        }
        let mark = self.prefix_mark();
        let p = self.fetch_liked(offset).await?;
        self.append_prefix(mark, offset, &p);
        Ok(to_track_page(&p))
    }

    fn prefix_page(&self, offset: u32) -> Option<TrackPage> {
        let st = self.lock();
        let page = st
            .liked
            .prefix
            .iter()
            .find(|p| p.offset == offset)
            .map(|p| to_track_page(&p.page))?;
        log::debug!(
            "spotify cache: liked page from memory ({} rows)",
            page.items.len()
        );
        Some(page)
    }

    fn is_prefix_next(&self, offset: u32) -> bool {
        let st = self.lock();
        let l = &st.liked;
        l.entry.is_none() && !l.prefix_done && l.prefix_next == offset
    }

    /// The Web API's like check; a `WebNotLoggedIn` clears the cache.
    async fn api_liked(&self, uris: &[String]) -> Result<Vec<bool>, Error> {
        let r = self.api.liked(uris).await;
        if let Err(e) = &r {
            self.on_error(e).await;
        }
        r
    }

    /// One page from the network; a `WebNotLoggedIn` clears the cache.
    async fn fetch_liked(&self, offset: u32) -> Result<LikedPage, Error> {
        let r = self.api.liked_page(offset).await;
        if let Err(e) = &r {
            self.on_error(e).await;
        }
        r
    }

    /// The generation and prefix epoch a fetch for the prefix starts in.
    fn prefix_mark(&self) -> (u64, u64) {
        let st = self.lock();
        (self.generation(), st.liked.prefix_epoch)
    }

    /// Adds `page` to the prefix when it continues it in the generation and prefix epoch it was
    /// fetched in.
    fn append_prefix(&self, (g0, epoch): (u64, u64), offset: u32, page: &LikedPage) {
        let mut st = self.lock();
        let l = &mut st.liked;
        if self.generation() != g0
            || l.prefix_epoch != epoch
            || l.entry.is_some()
            || l.prefix_done
            || l.prefix_next != offset
        {
            return;
        }
        let page = page.clone();
        match page.next_offset {
            Some(n) if n > offset => l.prefix_next = n,
            _ => l.prefix_done = true,
        }
        l.prefix.push(PrefixPage { offset, page });
    }

    /// Starts the background fill unless the list is complete or a fill runs.
    pub(super) fn ensure_fill(self: &Arc<Self>) {
        let g0 = {
            let mut st = self.lock();
            let l = &mut st.liked;
            if l.entry.is_some() || l.fill_running {
                return;
            }
            l.fill_running = true;
            self.generation()
        };
        let this = self.clone();
        self.spawn(async move { this.fill_liked(g0).await });
    }

    /// Continues the prefix from its end, page by page, and installs it once complete (a first
    /// fill: no `LibraryChanged`, its rows reached the UI page by page).
    async fn fill_liked(self: Arc<Self>, g0: u64) {
        {
            let _g = self.liked_sync.lock().await;
            let _s = SyncGuard::new(&self, g0);
            let mut fetched = 0u32;
            loop {
                let next = {
                    let st = self.lock();
                    if self.generation() != g0 || st.liked.entry.is_some() {
                        break;
                    }
                    (!st.liked.prefix_done).then_some(st.liked.prefix_next)
                };
                let Some(next) = next else {
                    let (_, epoch) = self.prefix_mark();
                    let Some(account) = self.account_check(g0).await else {
                        break;
                    };
                    let entry = {
                        let st = self.lock();
                        if self.generation() != g0 || st.liked.entry.is_some() {
                            break;
                        }
                        // A like or unlike dropped the prefix meanwhile: walk it again.
                        if st.liked.prefix_epoch != epoch || !st.liked.prefix_done {
                            continue;
                        }
                        entry_from_prefix(&st.liked, account)
                    };
                    log::info!(
                        "spotify cache: liked filled from network ({} rows, {fetched} pages)",
                        rows(&entry).len()
                    );
                    self.install_liked(g0, entry, false, false);
                    break;
                };
                if next > 0 || fetched > 0 {
                    self.api.bulk_pause().await;
                }
                let _f = self.prefix_fetch.lock().await;
                if !self.is_prefix_next(next) {
                    continue;
                }
                let mark = self.prefix_mark();
                if mark.0 != g0 {
                    break;
                }
                match self.fetch_liked(next).await {
                    Ok(p) => {
                        fetched += 1;
                        self.append_prefix(mark, next, &p);
                    }
                    Err(e) => {
                        log::info!("spotify cache: liked fill stopped ({})", e.kind());
                        break;
                    }
                }
            }
        }
        {
            let mut st = self.lock();
            if self.generation() == g0 {
                st.liked.fill_running = false;
            }
        }
        self.after_sync();
    }

    /// Swaps in a complete list and writes it, unless a clear came first or (for a sync or a
    /// reload) a like or unlike in the app made the walk's result suspect. `notify`: a list that
    /// replaced an older one sends one `LibraryChanged`.
    /// `walk`: the entry is a whole walk from offset 0 (a reload); likes of new songs made during
    /// it left them out of the rows (unless they landed before page 0) but not out of the total
    /// its last page read, so the total drops by the ones missing and the head sync that follows
    /// finds them and agrees.
    fn install_liked(
        self: &Arc<Self>,
        g0: u64,
        mut entry: Entry,
        notify: bool,
        walk: bool,
    ) -> Installed {
        let replaced = {
            let mut st = self.lock();
            if self.generation() != g0 {
                return Installed::Stale;
            }
            let l = &mut st.liked;
            if l.syncing && (l.dirty || (!l.liked_during.is_empty() && !walk)) {
                log::info!("spotify cache: liked changed in the app during a sync, walking again");
                return Installed::Dirty;
            }
            if l.syncing && walk {
                // Only a like page 0 had not read yet is missing from the rows; one that landed
                // before it is in them, and the total counts it already.
                let listed: HashSet<&str> =
                    rows(&entry).iter().map(|r| r.track.uri.as_str()).collect();
                let missing = l
                    .liked_during
                    .iter()
                    .map(String::as_str)
                    .filter(|u| !listed.contains(u))
                    .collect::<HashSet<_>>()
                    .len();
                entry.total = entry.total.saturating_sub(count(missing));
            }
            let replaced = l.entry.is_some();
            l.entry = Some(Arc::new(entry));
            l.from_disk = false;
            l.prefix.clear();
            l.prefix_next = 0;
            l.prefix_done = false;
            replaced
        };
        self.persist_liked(g0);
        if replaced && notify {
            self.changed();
        }
        Installed::Yes
    }

    /// Starts a full reload in the background unless one runs.
    fn spawn_reload(self: &Arc<Self>) {
        let g0 = {
            let mut st = self.lock();
            if st.liked.reload_running {
                return;
            }
            st.liked.reload_running = true;
            self.generation()
        };
        let this = self.clone();
        self.spawn(async move { this.reload_liked(g0).await });
    }

    /// Walks the whole list from offset 0 into a fresh list and installs it over the old one,
    /// which serves until then.
    async fn reload_liked(self: Arc<Self>, g0: u64) {
        let mut again = false;
        {
            let _g = self.liked_sync.lock().await;
            let _s = SyncGuard::new(&self, g0);
            if self.generation() == g0
                && let Some(account) = self.account_check(g0).await
                && let Some((rows, total)) = self.walk_all(g0).await
            {
                log::info!(
                    "spotify cache: liked reloaded from network ({} rows)",
                    rows.len()
                );
                again = self.install_liked(g0, liked_entry(account, rows, total), true, true)
                    == Installed::Dirty;
            }
        }
        {
            let mut st = self.lock();
            if self.generation() == g0 {
                st.liked.reload_running = false;
            }
        }
        if again {
            self.spawn_reload();
        }
        self.after_sync();
    }

    async fn walk_all(&self, g0: u64) -> Option<(Vec<TrackRow>, u32)> {
        let mut rows = Vec::new();
        let mut skipped = 0u32;
        let mut offset = 0;
        let mut total;
        loop {
            if offset > 0 {
                self.api.bulk_pause().await;
            }
            if self.generation() != g0 {
                return None;
            }
            let p = self.fetch_liked(offset).await.ok()?;
            for e in p.entries {
                match e {
                    Some((track, added_at)) => rows.push(TrackRow { track, added_at }),
                    None => skipped += 1,
                }
            }
            total = p.total;
            match p.next_offset {
                Some(n) => offset = n,
                None => break,
            }
        }
        let total = total.unwrap_or(count(rows.len()).saturating_add(skipped));
        Some((dedup(rows), total))
    }

    /// A head sync of Liked (see the module doc). `want`: the fingerprint's stamp the result
    /// must match. `notify`: an install sends one `LibraryChanged`. `Ok(true)` when rows changed.
    pub(crate) async fn head_sync(
        self: &Arc<Self>,
        want: Option<LikedStamp>,
        notify: bool,
    ) -> Result<bool, Error> {
        let r = {
            let _g = self.liked_sync.lock().await;
            self.head_sync_locked(want, notify).await
        };
        self.after_sync();
        r
    }

    /// [`LibraryCache::head_sync`]; the caller holds `liked_sync`.
    async fn head_sync_locked(
        self: &Arc<Self>,
        want: Option<LikedStamp>,
        notify: bool,
    ) -> Result<bool, Error> {
        self.load_liked().await;
        let g0 = self.generation();
        let _s = SyncGuard::new(self, g0);
        let Some(old) = self.complete_liked() else {
            self.ensure_fill();
            return Ok(false);
        };
        // This sync answers any like made before it.
        self.lock().liked.resync = false;
        let Some(account) = self.account_check(g0).await else {
            return Ok(false);
        };
        let old_rows = rows(&old);
        let anchor = old_rows
            .first()
            .and_then(|r| Some((r.track.uri.clone(), r.added_at.clone()?)));
        let Some((anchor_uri, anchor_at)) = anchor else {
            self.spawn_reload();
            return Ok(false);
        };
        let mut fresh = Vec::new();
        let mut fresh_skipped = 0u32;
        let mut total = None;
        let mut found = false;
        let mut offset = 0;
        for i in 0..HEAD_MAX_PAGES {
            if i > 0 {
                self.api.bulk_pause().await;
            }
            if self.generation() != g0 {
                return Ok(false);
            }
            let p = self.fetch_liked(offset).await?;
            total = p.total;
            for e in p.entries {
                match e {
                    None => fresh_skipped += 1,
                    Some((t, a)) => {
                        if t.uri == anchor_uri && a.as_deref() == Some(anchor_at.as_str()) {
                            found = true;
                            break;
                        }
                        fresh.push(TrackRow {
                            track: t,
                            added_at: a,
                        });
                    }
                }
            }
            match p.next_offset {
                Some(n) if !found => offset = n,
                _ => break,
            }
        }
        if !found {
            log::info!("spotify cache: liked head sync found no anchor, reloading");
            self.spawn_reload();
            return Ok(false);
        }
        let fresh = dedup(fresh);
        let fresh_uris: HashSet<&str> = fresh.iter().map(|r| r.track.uri.as_str()).collect();
        let mut merged = fresh.clone();
        merged.extend(
            old_rows
                .iter()
                .filter(|r| !fresh_uris.contains(r.track.uri.as_str()))
                .cloned(),
        );
        let old_skipped = old.total.saturating_sub(count(old_rows.len()));
        let count_now = count(merged.len())
            .saturating_add(old_skipped)
            .saturating_add(fresh_skipped);
        let newest_now = newest(&merged);
        let agrees = total == Some(count_now)
            && want
                .as_ref()
                .is_none_or(|(t, n)| *t == count_now && *n == newest_now);
        if !agrees {
            log::info!("spotify cache: liked counts disagree after a head sync, reloading");
            self.spawn_reload();
            return Ok(false);
        }
        if fresh.is_empty() && fresh_skipped == 0 {
            return Ok(false);
        }
        // The oldest rows drop off past the cap, as an API walk would stop there.
        merged.truncate(LIBRARY_MAX_ROWS as usize);
        log::info!("spotify cache: liked head sync added {} rows", fresh.len());
        match self.install_liked(g0, liked_entry(account, merged, count_now), notify, false) {
            Installed::Yes => Ok(true),
            Installed::Dirty => {
                self.lock().liked.resync = true;
                Ok(false)
            }
            Installed::Stale => Ok(false),
        }
    }

    /// A like made during a walk asked for a head sync after it.
    /// Consumed only once a complete list exists: until then the fill's own end calls this.
    fn after_sync(self: &Arc<Self>) {
        let resync = {
            let mut st = self.lock();
            let l = &mut st.liked;
            l.entry.is_some() && std::mem::take(&mut l.resync)
        };
        if resync {
            let this = self.clone();
            self.spawn(async move {
                let _ = this.head_sync(None, true).await;
            });
        }
    }

    /// The step-4 reconcile of Liked against a fingerprint's stamp, in generation `g0` (the one
    /// the fingerprint was read in): nothing when they agree, else a head sync; without a complete
    /// list, the fill (continuing any prefix) unless one runs. `quiet`: the caller sends the one
    /// `LibraryChanged`. True when rows changed.
    pub(crate) async fn reconcile_liked(
        self: &Arc<Self>,
        g0: u64,
        want: LikedStamp,
        quiet: bool,
    ) -> bool {
        if !self.login_ok().await {
            return false;
        }
        self.load_liked().await;
        if self.generation() != g0 {
            return false;
        }
        let Some(e) = self.complete_liked() else {
            self.ensure_fill();
            return false;
        };
        if e.total == want.0 && newest(rows(&e)) == want.1 {
            return false;
        }
        self.head_sync(Some(want), !quiet).await.unwrap_or(false)
    }

    /// Like state of `uris`, in their order: track URIs from a complete Liked list and album URIs
    /// from a complete saved-albums list (no request), the rest in one Web API call as before.
    /// Without a complete list, its URIs go to the Web API.
    pub(crate) async fn liked(self: &Arc<Self>, uris: &[String]) -> Result<Vec<bool>, Error> {
        if !self.login_ok().await {
            return self.api_liked(uris).await;
        }
        self.load_liked().await;
        self.load_list(&Key::Albums).await;
        let tracks = self.complete_liked();
        let albums = self.complete_list(&Key::Albums);
        if tracks.is_none() && albums.is_none() {
            return self.api_liked(uris).await;
        }
        self.verify_once();
        let have_tracks: HashSet<&str> = tracks
            .as_deref()
            .map(|e| rows(e).iter().map(|r| r.track.uri.as_str()).collect())
            .unwrap_or_default();
        let have_albums: HashSet<&str> = albums
            .as_deref()
            .map(|e| match &e.rows {
                Rows::Albums(r) => r.iter().map(|r| r.album.id.as_str()).collect(),
                _ => HashSet::new(),
            })
            .unwrap_or_default();
        let mut out = vec![false; uris.len()];
        let mut rest = Vec::new();
        for (i, u) in uris.iter().enumerate() {
            if tracks.is_some() && is_track_uri(u) {
                out[i] = have_tracks.contains(u.as_str());
            } else if let (Some(_), Some(id)) = (&albums, album_uri_id(u)) {
                out[i] = have_albums.contains(id);
            } else {
                rest.push(i);
            }
        }
        if !rest.is_empty() {
            let ask: Vec<String> = rest.iter().map(|&i| uris[i].clone()).collect();
            let answers = self.api_liked(&ask).await?;
            for (&i, a) in rest.iter().zip(answers) {
                out[i] = a;
            }
        }
        Ok(out)
    }

    /// After a successful `set_liked` of `uri`: an unlike removes the track from the complete
    /// list, a like runs a head sync (its failure is ignored), or a head sync follows the walk
    /// that holds the list. A sync or reload running meanwhile discards its result and runs
    /// again; without a complete list the prefix is dropped and the fill starts again at offset
    /// 0. Album URIs change nothing here.
    pub(crate) async fn after_set_liked(self: &Arc<Self>, uri: &str, liked: bool) {
        if !is_track_uri(uri) || !self.login_ok().await {
            return;
        }
        // A write may be the first library call of a session: the list to edit is on disk.
        self.load_liked().await;
        let g0 = self.generation();
        let (complete, changed) = {
            let mut st = self.lock();
            if self.generation() != g0 {
                return;
            }
            let l = &mut st.liked;
            match l.entry.clone() {
                Some(e) => {
                    // A running sync or reload read a list that may have shifted under it. A
                    // like of a new song only shifts rows down: counted, not dirty.
                    if l.syncing {
                        if liked && !rows(&e).iter().any(|r| r.track.uri == uri) {
                            l.liked_during.push(uri.to_owned());
                        } else {
                            l.dirty = true;
                        }
                        l.resync = true;
                    }
                    // Set before `try_lock` below, so a walk ending meanwhile cannot miss it.
                    if liked {
                        l.resync = true;
                    }
                    let changed = !liked && rows(&e).iter().any(|r| r.track.uri == uri);
                    if changed {
                        let mut new = (*e).clone();
                        if let Rows::Tracks(rows) = &mut new.rows {
                            let before = rows.len();
                            rows.retain(|r| r.track.uri != uri);
                            new.total = new.total.saturating_sub(count(before - rows.len()));
                            new.stamp = newest(rows);
                        }
                        l.entry = Some(Arc::new(new));
                    }
                    (true, changed)
                }
                None => {
                    // The prefix was read before this change: walk it again from offset 0.
                    l.prefix.clear();
                    l.prefix_next = 0;
                    l.prefix_done = false;
                    l.prefix_epoch += 1;
                    (false, false)
                }
            }
        };
        if changed {
            log::debug!("spotify cache: liked row removed after an unlike");
            self.persist_liked(g0);
        }
        if !complete {
            self.ensure_fill();
            return;
        }
        if liked && let Ok(g) = self.liked_sync.try_lock() {
            let _ = self.head_sync_locked(None, false).await;
            drop(g);
        }
        self.after_sync();
    }
}
