//! The cache over a scripted Web API (the shared mock of `webapi/tests.rs`, routed by request
//! line), a `MemoryStore` login and a temp folder. Waits are recorded, never slept.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::sync::broadcast;
use whipspot_core::credential_store::CredentialStore;
use whipspot_core::events::UiEvent;
use whipspot_core::provider::{AuthFlow, LibErrorKind, Library, ProviderContext};
use whipspot_testkit::MemoryStore;

use super::LibraryCache;
use super::store::{Entry, Key, Rows, Store, TrackRow};
use crate::auth::Secret;
use crate::provider::SpotifyProvider;
use crate::webapi::model::{EntityRef, Track};
use crate::webapi::pace::BULK_GAP;
use crate::webapi::tests::{Canned, FakeWeb, Mock, ok, paced_api, status};
use crate::{accounts, provider::STEP_WEB};

/// A 22-character id for song `i`.
fn id(i: u32) -> String {
    format!("{i:0>22}")
}

fn uri(i: u32) -> String {
    format!("spotify:track:{}", id(i))
}

/// The Web API's side: the liked list (newest first) and the user.
struct Server {
    /// `(song, added_at)`.
    liked: Mutex<Vec<(u32, String)>>,
    stamp: AtomicU32,
    me: Mutex<String>,
    unauthorized: AtomicBool,
    /// The n-th `/me/tracks` request (1-based) answers 500.
    fail_tracks_request: Mutex<Option<usize>>,
    tracks_requests: AtomicUsize,
    /// The n-th `/me/tracks` request waits: it says so on the first channel and answers once
    /// the second one says go.
    pause: Mutex<Option<Pause>>,
}

struct Pause {
    at: usize,
    reached: std::sync::mpsc::Sender<()>,
    go: std::sync::mpsc::Receiver<()>,
}

impl Server {
    fn new(n: u32) -> Arc<Server> {
        Arc::new(Server {
            liked: Mutex::new((0..n).map(|i| (i, format!("t{:08}", n - i))).collect()),
            stamp: AtomicU32::new(n),
            me: Mutex::new("user-a".to_owned()),
            unauthorized: AtomicBool::new(false),
            fail_tracks_request: Mutex::new(None),
            tracks_requests: AtomicUsize::new(0),
            pause: Mutex::new(None),
        })
    }

    /// Likes song `i` now (it goes to the top; a liked one moves there).
    fn like(&self, i: u32) {
        let s = self.stamp.fetch_add(1, SeqCst) + 1;
        let mut l = self.liked.lock().unwrap();
        l.retain(|(x, _)| *x != i);
        l.insert(0, (i, format!("t{s:08}")));
    }

    fn unlike(&self, i: u32) {
        self.liked.lock().unwrap().retain(|(x, _)| *x != i);
    }

    fn uris(&self) -> Vec<String> {
        self.liked
            .lock()
            .unwrap()
            .iter()
            .map(|(i, _)| uri(*i))
            .collect()
    }

    fn handle(&self, line: &str) -> Canned {
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        if path == "/me" {
            return ok(json!({ "id": *self.me.lock().unwrap() }));
        }
        if let Some(q) = path.strip_prefix("/me/tracks?") {
            let n = self.tracks_requests.fetch_add(1, SeqCst) + 1;
            if self.unauthorized.load(SeqCst) {
                return status(401);
            }
            if *self.fail_tracks_request.lock().unwrap() == Some(n) {
                return status(500);
            }
            let pause = self.pause.lock().unwrap().take_if(|p| p.at == n);
            if let Some(p) = pause {
                p.reached.send(()).unwrap();
                p.go.recv().unwrap();
            }
            let param = |k: &str| {
                q.split('&')
                    .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0)
            };
            let (limit, offset) = (param("limit"), param("offset"));
            let l = self.liked.lock().unwrap();
            let items: Vec<_> = l
                .iter()
                .skip(offset)
                .take(limit)
                .map(|(i, at)| {
                    json!({ "added_at": at, "track": {
                        "type": "track", "uri": uri(*i), "name": format!("Song {i}"),
                        "duration_ms": 1000,
                        "artists": [{ "name": "A", "uri": format!("spotify:artist:{}", id(*i)) }],
                        "album": { "name": "Al", "uri": format!("spotify:album:{}", id(*i)) }
                    }})
                })
                .collect();
            let more = offset + items.len() < l.len();
            return ok(json!({
                "items": items, "total": l.len(), "next": if more { json!("x") } else { json!(null) }
            }));
        }
        if let Some(q) = path.strip_prefix("/me/library/contains?uris=") {
            let n = q.split("%2C").flat_map(|p| p.split(',')).count();
            return ok(json!(vec![true; n]));
        }
        if path.starts_with("/me/library?") && (method == "PUT" || method == "DELETE") {
            return ok(json!({}));
        }
        status(404)
    }
}

struct Rig {
    p: SpotifyProvider,
    cache: Arc<LibraryCache>,
    mock: Mock,
    server: Arc<Server>,
    sleeps: Arc<Mutex<Vec<Duration>>>,
    dir: tempfile::TempDir,
    rx: broadcast::Receiver<UiEvent>,
}

fn rig_with(server: Arc<Server>, logged_in: bool, dir: tempfile::TempDir) -> Rig {
    let store = Arc::new(MemoryStore::default());
    if logged_in {
        store
            .set(accounts::WEB_REFRESH, &Secret::new("web-refresh"))
            .unwrap();
        store
            .set(
                accounts::WEB_CLIENT_ID,
                &Secret::new("0123456789abcdef0123456789abcdef"),
            )
            .unwrap();
    }
    let (events, rx) = broadcast::channel(64);
    let source = whipspot_core::engine::Engine::new(Default::default(), None).source;
    let p = SpotifyProvider::with_backends(
        store,
        FakeWeb::new(),
        FakeWeb::new(),
        ProviderContext { source, events },
    );
    let s = server.clone();
    let mock = Mock::route(move |line| s.handle(line));
    let (api, sleeps) = paced_api(p.auth.web(), mock.base.clone());
    let p = p.with_api(Arc::new(api)).with_library_cache(dir.path());
    let cache = p.cache.clone().unwrap();
    Rig {
        p,
        cache,
        mock,
        server,
        sleeps,
        dir,
        rx,
    }
}

fn rig(n: u32) -> Rig {
    rig_with(Server::new(n), true, tempfile::tempdir().unwrap())
}

fn track(i: u32) -> Track {
    Track {
        uri: uri(i),
        name: format!("Song {i}"),
        artist: "A".to_owned(),
        album: "Al".to_owned(),
        duration_ms: 1000,
        images: vec![],
        year: None,
        artists: vec![EntityRef {
            uri: format!("spotify:artist:{}", id(i)),
            name: "A".to_owned(),
        }],
        album_ref: Some(EntityRef {
            uri: format!("spotify:album:{}", id(i)),
            name: "Al".to_owned(),
        }),
    }
}

/// A folder holding a complete `liked.json` of the server's list (cut at the row cap), for
/// `account`.
fn dir_with_file(server: &Server, account: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let all = server.liked.lock().unwrap().len();
    let rows: Vec<TrackRow> = server
        .liked
        .lock()
        .unwrap()
        .iter()
        .take(crate::webapi::LIBRARY_MAX_ROWS as usize)
        .map(|(i, at)| TrackRow {
            track: track(*i),
            added_at: Some(at.clone()),
        })
        .collect();
    let entry = Entry {
        account: account.to_owned(),
        stamp: rows.first().and_then(|r| r.added_at.clone()),
        total: all as u32,
        fetched_at: 1,
        rows: Rows::Tracks(rows),
    };
    assert!(Store::new(dir.path().join("spotify-library")).save(&Key::Liked, &entry));
    dir
}

impl Rig {
    fn tracks_requests(&self) -> usize {
        self.mock
            .lines()
            .iter()
            .filter(|l| l.contains(" /me/tracks?"))
            .count()
    }

    fn bulk_pauses(&self) -> usize {
        self.sleeps
            .lock()
            .unwrap()
            .iter()
            .filter(|d| **d == BULK_GAP)
            .count()
    }

    fn folder(&self) -> PathBuf {
        self.dir.path().join("spotify-library")
    }

    fn file_uris(&self) -> Option<Vec<String>> {
        let e = Store::new(self.folder()).load(&Key::Liked)?;
        match e.rows {
            Rows::Tracks(r) => Some(r.into_iter().map(|r| r.track.uri).collect()),
            _ => None,
        }
    }

    /// Pages Liked from 0 to the end as the UI's filter does; the uris and page sizes.
    async fn page_all(&self) -> (Vec<String>, Vec<usize>) {
        let (mut uris, mut sizes) = (Vec::new(), Vec::new());
        let mut offset = Some(0);
        while let Some(o) = offset {
            let p = self.p.liked_tracks(o).await.unwrap();
            if let Some(n) = p.next_offset {
                assert!(n > o, "next offset must move on");
            }
            sizes.push(p.items.len());
            uris.extend(p.items.into_iter().map(|t| t.uri));
            offset = p.next_offset;
        }
        (uris, sizes)
    }

    fn changes(&mut self) -> usize {
        let mut n = 0;
        while let Ok(e) = self.rx.try_recv() {
            if matches!(e, UiEvent::LibraryChanged { .. }) {
                n += 1;
            }
        }
        n
    }

    /// Fills Liked from the network and waits until it is installed.
    async fn filled(&mut self) {
        self.p.liked_tracks(0).await.unwrap();
        self.cache.settle().await;
        assert!(self.file_uris().is_some());
        self.changes();
    }
}

// 1
#[tokio::test]
async fn a_complete_file_serves_every_page_with_no_liked_request() {
    let server = Server::new(1200);
    let dir = dir_with_file(&server, "user-a");
    let r = rig_with(server, true, dir);
    let (uris, sizes) = r.page_all().await;
    assert_eq!(sizes, [500, 500, 200]);
    assert_eq!(uris, r.server.uris());
    r.cache.settle().await;
    assert_eq!(r.tracks_requests(), 0);
    // The account check's one `me()` aside, nothing was asked.
    assert_eq!(r.mock.lines().len(), 1, "{:?}", r.mock.lines());
    let past = r.p.liked_tracks(1200).await.unwrap();
    assert!(past.items.is_empty() && past.next_offset.is_none());
}

// 2
#[tokio::test]
async fn the_first_fill_walks_once_paced_and_then_serves_from_memory() {
    let r = rig(3500);
    let first = r.p.liked_tracks(0).await.unwrap();
    assert_eq!(first.items.len(), 50);
    assert!(r.mock.lines()[0].contains("/me/tracks?limit=50&offset=0 "));
    r.cache.settle().await;
    assert_eq!(r.tracks_requests(), 70);
    assert_eq!(r.bulk_pauses(), 69);
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
    let again = r.p.liked_tracks(0).await.unwrap();
    assert_eq!(again.items.len(), 500);
    assert_eq!(again.total, Some(3500));
    assert_eq!(r.tracks_requests(), 70);
}

// 3
#[tokio::test]
async fn paging_during_the_fill_never_fetches_a_page_twice() {
    let r = rig(3500);
    let (uris, _) = r.page_all().await;
    assert_eq!(uris, r.server.uris());
    r.cache.settle().await;
    let n = r.tracks_requests();
    assert!((70..=72).contains(&n), "{n} requests");
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
}

// R2-1
#[tokio::test]
async fn a_fill_that_stopped_resumes_from_the_prefix() {
    let r = rig(500);
    *r.server.fail_tracks_request.lock().unwrap() = Some(4);
    r.p.liked_tracks(0).await.unwrap();
    r.cache.settle().await;
    assert_eq!(r.tracks_requests(), 4);
    assert!(r.file_uris().is_none());
    // The next page request is served from memory and starts the fill again at offset 150.
    let p = r.p.liked_tracks(0).await.unwrap();
    assert_eq!(p.items.len(), 50);
    r.cache.settle().await;
    assert_eq!(r.tracks_requests(), 4 + 7);
    let zero = r
        .mock
        .lines()
        .iter()
        .filter(|l| l.contains("offset=0 "))
        .count();
    assert_eq!(zero, 1);
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
}

// 4
#[tokio::test]
async fn a_head_sync_adds_new_likes_with_one_request() {
    let mut r = rig(120);
    r.filled().await;
    let before = r.tracks_requests();
    for i in [500, 501, 502] {
        r.server.like(i);
    }
    assert_eq!(r.cache.head_sync(None, true).await, Ok(true));
    r.cache.settle().await;
    assert_eq!(r.tracks_requests(), before + 1);
    let page = r.p.liked_tracks(0).await.unwrap();
    let top: Vec<_> = page.items.iter().take(3).map(|t| t.uri.clone()).collect();
    assert_eq!(top, [uri(502), uri(501), uri(500)]);
    assert_eq!(page.total, Some(123));
    assert_eq!(r.changes(), 1);
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
}

// 5
#[tokio::test]
async fn a_re_liked_song_moves_to_the_top_without_a_reload() {
    let mut r = rig(120);
    r.filled().await;
    let before = r.tracks_requests();
    r.server.like(50);
    assert_eq!(r.cache.head_sync(None, false).await, Ok(true));
    r.cache.settle().await;
    assert_eq!(r.tracks_requests(), before + 1);
    let (uris, _) = r.page_all().await;
    assert_eq!(uris, r.server.uris());
    assert_eq!(uris.iter().filter(|u| **u == uri(50)).count(), 1);
    assert_eq!(r.changes(), 0);
}

// 6
#[tokio::test]
async fn an_unlike_elsewhere_reloads_and_the_old_rows_serve_until_then() {
    let mut r = rig(120);
    r.filled().await;
    let before = r.tracks_requests();
    r.server.unlike(30);
    // The reload's first page fails: the old list keeps serving.
    *r.server.fail_tracks_request.lock().unwrap() = Some(before + 2);
    assert_eq!(r.cache.head_sync(None, true).await, Ok(false));
    r.cache.settle().await;
    assert_eq!(r.p.liked_tracks(0).await.unwrap().total, Some(120));
    assert_eq!(r.changes(), 0);
    // Again, and the reload installs.
    assert_eq!(r.cache.head_sync(None, true).await, Ok(false));
    r.cache.settle().await;
    let (uris, _) = r.page_all().await;
    assert_eq!(uris, r.server.uris());
    assert_eq!(uris.len(), 119);
    assert_eq!(r.changes(), 1);
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
}

// 7
#[tokio::test]
async fn like_reads_answer_tracks_from_the_list_and_ask_only_for_albums() {
    let mut r = rig(120);
    r.filled().await;
    let before = r.mock.lines().len();
    let album = format!("spotify:album:{}", id(7));
    let asked = [uri(3), uri(999), album];
    let got = r.p.liked(&asked).await.unwrap();
    assert_eq!(got, [true, false, true]);
    let lines = r.mock.lines();
    assert_eq!(lines.len(), before + 1);
    let last = lines.last().unwrap();
    assert!(
        last.contains("/me/library/contains?uris=spotify%3Aalbum%3A"),
        "{last}"
    );
    assert!(!last.contains("track"), "{last}");
    // Tracks only: no request at all.
    assert_eq!(r.p.liked(&[uri(3), uri(4)]).await.unwrap(), [true, true]);
    assert_eq!(r.mock.lines().len(), before + 1);
}

// 8
#[tokio::test]
async fn an_unlike_in_the_app_removes_the_row_with_only_the_write() {
    let mut r = rig(120);
    r.filled().await;
    let before = r.mock.lines().len();
    r.p.set_liked(&uri(5), false).await.unwrap();
    r.cache.settle().await;
    let lines = r.mock.lines();
    assert_eq!(lines.len(), before + 1);
    assert!(lines.last().unwrap().starts_with("DELETE /me/library?"));
    let (uris, _) = r.page_all().await;
    assert_eq!(uris.len(), 119);
    assert!(!uris.contains(&uri(5)));
    assert!(!r.file_uris().unwrap().contains(&uri(5)));
    assert_eq!(r.changes(), 0);
}

#[tokio::test]
async fn a_like_in_the_app_runs_a_head_sync() {
    let mut r = rig(120);
    r.filled().await;
    let before = r.tracks_requests();
    r.server.like(700);
    r.p.set_liked(&uri(700), true).await.unwrap();
    assert_eq!(r.tracks_requests(), before + 1);
    let page = r.p.liked_tracks(0).await.unwrap();
    assert_eq!(page.items[0].uri, uri(700));
    r.cache.settle().await;
    assert_eq!(r.changes(), 0);
}

// 9
#[tokio::test]
async fn a_web_logout_during_the_fill_leaves_nothing() {
    let r = rig(3500);
    r.p.liked_tracks(0).await.unwrap();
    r.p.logout(STEP_WEB).await.unwrap();
    r.cache.settle().await;
    assert!(r.file_uris().is_none());
    assert!(!r.folder().join("liked.json").exists());
    let e = r.p.liked_tracks(0).await.unwrap_err();
    assert_eq!(e.kind, LibErrorKind::WebNotLoggedIn);
}

// 10
#[tokio::test]
async fn another_account_clears_everything_once() {
    let server = Server::new(100);
    let dir = dir_with_file(&server, "user-a");
    *server.me.lock().unwrap() = "user-b".to_owned();
    let mut r = rig_with(server, true, dir);
    assert_eq!(r.p.liked_tracks(0).await.unwrap().items.len(), 100);
    r.cache.settle().await;
    assert!(!r.folder().join("liked.json").exists());
    assert_eq!(r.changes(), 1);
    // The next page comes from the network.
    let p = r.p.liked_tracks(0).await.unwrap();
    assert_eq!(p.items.len(), 50);
    assert!(r.tracks_requests() >= 1);
}

// 11
#[tokio::test]
async fn without_a_stored_login_nothing_is_served() {
    let server = Server::new(100);
    let dir = dir_with_file(&server, "user-a");
    let r = rig_with(server, false, dir);
    let e = r.p.liked_tracks(0).await.unwrap_err();
    assert_eq!(e.kind, LibErrorKind::WebNotLoggedIn);
    let e = r.p.liked(&[uri(1)]).await.unwrap_err();
    assert_eq!(e.kind, LibErrorKind::WebNotLoggedIn);
    assert_eq!(r.mock.lines().len(), 0);
}

// 12
#[tokio::test]
async fn not_logged_in_from_a_page_empties_the_folder() {
    let server = Server::new(100);
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("spotify-library");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("playlists.json"), b"{}").unwrap();
    server.unauthorized.store(true, SeqCst);
    let r = rig_with(server, true, dir);
    let e = r.p.liked_tracks(0).await.unwrap_err();
    assert_eq!(e.kind, LibErrorKind::WebNotLoggedIn);
    r.cache.settle().await;
    assert!(!r.folder().exists());
}

// 13
#[tokio::test]
async fn a_corrupt_file_goes_to_the_network() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("spotify-library");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("liked.json"), b"{\"version\":1,").unwrap();
    let r = rig_with(Server::new(100), true, dir);
    let p = r.p.liked_tracks(0).await.unwrap();
    assert_eq!(p.items.len(), 50);
    assert_eq!(r.tracks_requests(), 1);
    r.cache.settle().await;
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
}

/// Holds the `at`-th `/me/tracks` request; the returned pair waits for it and releases it.
fn pause_at(
    server: &Server,
    at: usize,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (reached_tx, reached) = std::sync::mpsc::channel();
    let (go, go_rx) = std::sync::mpsc::channel();
    *server.pause.lock().unwrap() = Some(Pause {
        at,
        reached: reached_tx,
        go: go_rx,
    });
    (reached, go)
}

async fn wait(rx: std::sync::mpsc::Receiver<()>) {
    tokio::task::spawn_blocking(move || rx.recv().unwrap())
        .await
        .unwrap();
}

// F1 (a)
#[tokio::test]
async fn an_unlike_during_a_reload_walks_it_again() {
    let mut r = rig(120);
    r.filled().await;
    let before = r.tracks_requests();
    r.server.unlike(30);
    // The head sync is request +1, the reload's pages +2 (offset 0) and +3 (offset 50).
    let (reached, go) = pause_at(&r.server, before + 3);
    assert_eq!(r.cache.head_sync(None, true).await, Ok(false));
    wait(reached).await;
    // Song 10 was on the reload's first page; unliking it shifts every later page by one.
    r.server.unlike(10);
    r.cache.after_set_liked(&uri(10), false).await;
    go.send(()).unwrap();
    r.cache.settle().await;
    let (uris, _) = r.page_all().await;
    assert_eq!(uris, r.server.uris());
    assert_eq!(uris.len(), 118);
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
}

// F1 (b)
#[tokio::test]
async fn a_like_while_a_fill_stopped_walks_the_list_again() {
    let r = rig(200);
    *r.server.fail_tracks_request.lock().unwrap() = Some(3);
    r.p.liked_tracks(0).await.unwrap();
    r.cache.settle().await;
    assert!(r.file_uris().is_none());
    r.server.like(900);
    r.p.set_liked(&uri(900), true).await.unwrap();
    r.cache.settle().await;
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
    assert_eq!(r.p.liked(&[uri(900)]).await.unwrap(), [true]);
}

// F2
#[tokio::test]
async fn a_write_before_any_read_edits_the_list_on_disk() {
    let server = Server::new(100);
    let dir = dir_with_file(&server, "user-a");
    let r = rig_with(server, true, dir);
    r.server.unlike(5);
    r.p.set_liked(&uri(5), false).await.unwrap();
    r.cache.settle().await;
    assert_eq!(r.p.liked(&[uri(5)]).await.unwrap(), [false]);
    assert!(!r.file_uris().unwrap().contains(&uri(5)));
    // A like first in a session costs one head sync, not a fill.
    r.server.like(300);
    r.p.set_liked(&uri(300), true).await.unwrap();
    r.cache.settle().await;
    assert_eq!(r.tracks_requests(), 1);
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
}

// F4
#[tokio::test]
async fn a_head_sync_keeps_a_capped_list_at_the_cap() {
    let cap = crate::webapi::LIBRARY_MAX_ROWS;
    let server = Server::new(cap + 5);
    let dir = dir_with_file(&server, "user-a");
    let mut r = rig_with(server, true, dir);
    r.server.like(20_000);
    r.server.like(20_001);
    assert_eq!(r.cache.head_sync(None, true).await, Ok(true));
    r.cache.settle().await;
    assert_eq!(r.changes(), 1);
    let file = r.file_uris().unwrap();
    assert_eq!(file.len(), cap as usize);
    assert_eq!(file[..2], [uri(20_001), uri(20_000)]);
    let mut want = r.server.uris();
    want.truncate(cap as usize);
    assert_eq!(file, want);
}
