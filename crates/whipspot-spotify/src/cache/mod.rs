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
//!
//! Logs name the list's kind and counts only, never an id, a name or the account.

pub(crate) mod liked;
// Playlist and album entries, removal and eviction are used from step 3b of liked-cache on.
#[allow(dead_code)]
pub(crate) mod store;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use whipspot_core::events::UiEvent;

use crate::auth_manager::WebTokens;
use crate::provider::ID;
use crate::webapi::{Error, WebApi};
use store::{Key, Store};

/// Rows a page served from the cache carries (the UI appends any page size).
pub(crate) const CACHED_PAGE: usize = 500;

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
    /// One walk or sync of Liked at a time (serving never takes it).
    liked_sync: tokio::sync::Mutex<()>,
    /// One network fetch of the Liked prefix's next page at a time, so the background fill and
    /// the UI's paging never fetch the same page twice.
    prefix_fetch: tokio::sync::Mutex<()>,
    /// Background tasks, kept so tests can wait for them.
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

/// Everything a clear resets.
#[derive(Default)]
struct State {
    /// A stored Web login was seen in this generation.
    login_ok: bool,
    /// The account check of a served disk entry was started in this generation.
    verify_started: bool,
    liked: liked::LikedState,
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
            liked_sync: tokio::sync::Mutex::new(()),
            prefix_fetch: tokio::sync::Mutex::new(()),
            tasks: Mutex::new(Vec::new()),
        })
    }

    fn generation(&self) -> u64 {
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
            if st.verify_started || !st.liked.from_disk {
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
        match self.api.me().await {
            Ok(id) => {
                let differs = {
                    let st = self.lock();
                    self.generation() == g0
                        && st.liked.entry.as_ref().is_some_and(|e| e.account != id)
                };
                if differs {
                    log::warn!("spotify cache: the lists belong to another account, cleared");
                    self.clear().await;
                    self.changed();
                    return None;
                }
                Some(id)
            }
            Err(e) => {
                self.on_error(&e).await;
                None
            }
        }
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
