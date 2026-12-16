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
use whipspot_core::provider::{AuthFlow, LibErrorKind, Library, ProviderContext, ReleaseGroup};
use whipspot_testkit::MemoryStore;

use super::LibraryCache;
use super::store::{AlbumRow, Entry, Key, PlaylistRow, Rows, Store, TrackRow};
use crate::auth::Secret;
use crate::provider::SpotifyProvider;
use crate::webapi::model::{Album, AlbumKind, EntityRef, Playlist, Readable, Track};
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
    /// The playlists: `(id, snapshot_id)`.
    playlists: Mutex<Vec<(String, String)>>,
    /// The saved albums: `(id, added_at)`, newest first.
    albums: Mutex<Vec<(String, String)>>,
    /// Songs `0..list_tracks` are the tracks of every playlist and album.
    list_tracks: AtomicU32,
    /// The next request whose path starts with this answers 500.
    fail_once: Mutex<Option<String>>,
    /// Playlist names by id ("PL" when not here).
    names: Mutex<std::collections::HashMap<String, String>>,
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
            playlists: Mutex::new(Vec::new()),
            albums: Mutex::new(Vec::new()),
            list_tracks: AtomicU32::new(3),
            fail_once: Mutex::new(None),
            names: Mutex::new(Default::default()),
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
        if self
            .fail_once
            .lock()
            .unwrap()
            .take_if(|p| path.starts_with(p.as_str()))
            .is_some()
        {
            return status(500);
        }
        if let Some(q) = path.strip_prefix("/me/playlists?") {
            let rows: Vec<_> = self
                .playlists
                .lock()
                .unwrap()
                .iter()
                .map(|(i, snap)| {
                    let name = self.names.lock().unwrap().get(i).cloned();
                    let name = name.unwrap_or_else(|| "PL".to_owned());
                    json!({ "id": i, "name": name, "snapshot_id": snap,
                        "owner": { "id": "user-a" }, "collaborative": false,
                        "tracks": { "total": self.list_tracks.load(SeqCst) } })
                })
                .collect();
            return paged(q, rows);
        }
        if let Some(q) = path.strip_prefix("/me/albums?") {
            let rows: Vec<_> = self
                .albums
                .lock()
                .unwrap()
                .iter()
                .map(|(i, at)| json!({ "added_at": at, "album": album_json(i) }))
                .collect();
            return paged(q, rows);
        }
        if let Some(rest) = path.strip_prefix("/playlists/") {
            let q = rest.split_once("/items?").map(|(_, q)| q).unwrap_or("");
            let rows: Vec<_> = (0..self.list_tracks.load(SeqCst))
                .map(|i| json!({ "added_at": "x", "track": song_json(i) }))
                .collect();
            return paged(q, rows);
        }
        if path.starts_with("/search?") {
            let (key, row) = if path.contains("type=album") {
                ("albums", album_json(&id(2)))
            } else if path.contains("type=playlist") {
                (
                    "playlists",
                    json!({ "id": id(9), "name": "PL", "snapshot_id": "s",
                        "owner": { "id": "user-a" }, "collaborative": false,
                        "tracks": { "total": 3 } }),
                )
            } else {
                ("tracks", song_json(1))
            };
            return ok(json!({ key: { "items": [row], "total": 1, "next": null } }));
        }
        if let Some(rest) = path.strip_prefix("/artists/") {
            if rest.contains("/albums?") {
                return ok(json!({ "items": [album_json(&id(3))], "total": 1, "next": null }));
            }
            return ok(json!({ "id": rest, "name": "Oruna" }));
        }
        if let Some(rest) = path.strip_prefix("/albums/").filter(|r| !r.contains('/')) {
            let mut a = album_json(rest);
            a["tracks"] = json!({
                "items": (0..3).map(song_json).collect::<Vec<_>>(), "total": 3, "next": null
            });
            return ok(a);
        }
        if let Some(rest) = path.strip_prefix("/albums/") {
            let q = rest.split_once("/tracks?").map(|(_, q)| q).unwrap_or("");
            let rows: Vec<_> = (0..self.list_tracks.load(SeqCst)).map(song_json).collect();
            return paged(q, rows);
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

fn song_json(i: u32) -> serde_json::Value {
    json!({
        "type": "track", "uri": uri(i), "name": format!("Song {i}"), "duration_ms": 1000,
        "artists": [{ "name": "A", "uri": format!("spotify:artist:{}", id(i)) }],
        "album": { "name": "Al", "uri": format!("spotify:album:{}", id(i)) }
    })
}

fn album_json(album: &str) -> serde_json::Value {
    json!({
        "id": album, "name": "Alb", "total_tracks": 3, "album_type": "album",
        "release_date": "2000-01-01",
        "artists": [{ "name": "A", "uri": format!("spotify:artist:{}", id(1)) }]
    })
}

/// A page of `rows` for the query `limit=..&offset=..`.
fn paged(q: &str, rows: Vec<serde_json::Value>) -> Canned {
    let param = |k: &str| {
        q.split('&')
            .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
    };
    let (limit, offset) = (param("limit"), param("offset"));
    let total = rows.len();
    let items: Vec<_> = rows.into_iter().skip(offset).take(limit).collect();
    let more = offset + items.len() < total;
    ok(
        json!({ "items": items, "total": total, "next": if more { json!("x") } else { json!(null) } }),
    )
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

// F7 (a): a like of a new song only shifts rows down, so the reload keeps its walk.
#[tokio::test]
async fn a_like_during_a_reload_does_not_walk_it_again() {
    let mut r = rig(120);
    r.filled().await;
    let before = r.tracks_requests();
    r.server.unlike(30);
    // The head sync is request +1, the reload's pages +2 (offset 0) and +3 (offset 50).
    let (reached, go) = pause_at(&r.server, before + 3);
    assert_eq!(r.cache.head_sync(None, true).await, Ok(false));
    wait(reached).await;
    r.server.like(900);
    r.cache.after_set_liked(&uri(900), true).await;
    go.send(()).unwrap();
    r.cache.settle().await;
    // One walk (3 pages) and the head sync that adds the like (1 page): nothing more.
    assert_eq!(r.tracks_requests(), before + 1 + 3 + 1);
    let (uris, _) = r.page_all().await;
    assert_eq!(uris, r.server.uris());
    assert_eq!(uris.len(), 120);
    assert_eq!(r.tracks_requests(), before + 1 + 3 + 1, "served from cache");
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
}

// F7 (c): a like that lands before the reload reads page 0 is in the walk's rows already, so the
// total is not cut for it: the file's total stays the server's and a check with its stamp is quiet.
#[tokio::test]
async fn a_like_before_page_zero_is_read_leaves_the_total_whole() {
    let mut r = rig(120);
    r.filled().await;
    let before = r.tracks_requests();
    r.server.unlike(30);
    // The head sync is request +1; the reload's page 0 is +2.
    let (reached, go) = pause_at(&r.server, before + 2);
    assert_eq!(r.cache.head_sync(None, true).await, Ok(false));
    wait(reached).await;
    r.server.like(900);
    r.cache.after_set_liked(&uri(900), true).await;
    go.send(()).unwrap();
    r.cache.settle().await;
    // One walk (3 pages) and the head sync after it (1 page): nothing more.
    assert_eq!(r.tracks_requests(), before + 1 + 3 + 1);
    let e = Store::new(r.folder()).load(&Key::Liked).unwrap();
    let Rows::Tracks(rows) = &e.rows else {
        panic!("tracks")
    };
    assert_eq!(e.total, 120, "the server's count");
    assert_eq!(rows.len(), 120);
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
    // A check with the server's own stamp finds nothing to do and sends nothing.
    let want = (120, rows[0].added_at.clone());
    let requests = r.tracks_requests();
    assert!(
        !r.cache
            .reconcile_liked(r.cache.generation(), want, true)
            .await
    );
    r.cache.settle().await;
    assert_eq!(r.tracks_requests(), requests);
}

// F7 (b): liking a song already listed moves it up and shifts the rows after it: walk again.
#[tokio::test]
async fn a_re_like_during_a_reload_walks_it_again() {
    let mut r = rig(120);
    r.filled().await;
    let before = r.tracks_requests();
    r.server.unlike(30);
    let (reached, go) = pause_at(&r.server, before + 3);
    assert_eq!(r.cache.head_sync(None, true).await, Ok(false));
    wait(reached).await;
    r.server.like(10);
    r.cache.after_set_liked(&uri(10), true).await;
    go.send(()).unwrap();
    r.cache.settle().await;
    assert!(r.tracks_requests() >= before + 1 + 3 + 3, "a second walk");
    let (uris, _) = r.page_all().await;
    assert_eq!(uris, r.server.uris());
    assert_eq!(uris.len(), 119);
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

// Step 3b: the other lists.

const PL1: &str = "0000000000000000000PL1";
const PL2: &str = "0000000000000000000PL2";
const AL1: &str = "00000000000000000000A1";
const AL2: &str = "00000000000000000000A2";

fn entry(account: &str, stamp: Option<&str>, total: u32, fetched_at: u64, rows: Rows) -> Entry {
    Entry {
        account: account.to_owned(),
        stamp: stamp.map(str::to_owned),
        total,
        fetched_at,
        rows,
    }
}

fn playlist(id: &str) -> Playlist {
    Playlist {
        id: id.to_owned(),
        name: "PL".to_owned(),
        readable: Readable::Readable,
        track_count: Some(3),
        images: vec![],
    }
}

fn album(id: &str) -> Album {
    Album {
        id: id.to_owned(),
        uri: format!("spotify:album:{id}"),
        name: "Alb".to_owned(),
        artist: "A".to_owned(),
        track_count: Some(3),
        images: vec![],
        year: Some(2000),
        artists: vec![EntityRef {
            uri: format!("spotify:artist:{}", id_of(1)),
            name: "A".to_owned(),
        }],
        kind: AlbumKind::Album,
    }
}

fn id_of(i: u32) -> String {
    id(i)
}

fn songs(n: u32) -> Rows {
    Rows::Tracks(
        (0..n)
            .map(|i| TrackRow {
                track: track(i),
                added_at: None,
            })
            .collect(),
    )
}

fn playlists_rows(list: &[(&str, &str)]) -> Rows {
    Rows::Playlists(
        list.iter()
            .map(|(i, s)| PlaylistRow {
                playlist: playlist(i),
                snapshot: Some((*s).to_owned()),
            })
            .collect(),
    )
}

fn albums_rows(list: &[(&str, &str)]) -> Rows {
    Rows::Albums(
        list.iter()
            .map(|(i, at)| AlbumRow {
                album: album(i),
                added_at: Some((*at).to_owned()),
            })
            .collect(),
    )
}

/// A folder holding the given entries as files (account `user-a`).
fn dir_with(entries: Vec<(Key, Entry)>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("spotify-library"));
    for (k, e) in entries {
        assert!(store.save(&k, &e), "{k:?}");
    }
    dir
}

impl Rig {
    fn requests(&self, part: &str) -> usize {
        self.mock
            .lines()
            .iter()
            .filter(|l| l.contains(part))
            .count()
    }

    fn stored(&self, key: &Key) -> Option<Entry> {
        Store::new(self.folder()).load(key)
    }
}

fn server_with_lists() -> Arc<Server> {
    let s = Server::new(0);
    *s.playlists.lock().unwrap() = vec![(PL1.to_owned(), "snap-1".to_owned())];
    *s.albums.lock().unwrap() = vec![(AL1.to_owned(), "at-1".to_owned())];
    s
}

#[tokio::test]
async fn complete_playlist_and_album_files_serve_with_no_request() {
    let dir = dir_with(vec![
        (
            Key::Playlists,
            entry(
                "user-a",
                None,
                2,
                1,
                playlists_rows(&[(PL1, "snap-1"), (PL2, "snap-2")]),
            ),
        ),
        (
            Key::Albums,
            entry("user-a", Some("at-1"), 1, 1, albums_rows(&[(AL1, "at-1")])),
        ),
    ]);
    let r = rig_with(server_with_lists(), true, dir);
    let pl = r.p.playlists(0).await.unwrap();
    assert_eq!(
        pl.items.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        [PL1, PL2]
    );
    assert_eq!((pl.total, pl.next_offset, pl.skipped), (Some(2), None, 0));
    let al = r.p.albums(0).await.unwrap();
    assert_eq!(al.items.len(), 1);
    assert_eq!(al.items[0].id, AL1);
    r.cache.settle().await;
    assert_eq!(r.requests("/me/playlists"), 0);
    assert_eq!(r.requests("/me/albums"), 0);
    // The account check's one `me()` aside, nothing was asked.
    assert_eq!(r.mock.lines().len(), 1, "{:?}", r.mock.lines());
}

#[tokio::test]
async fn a_playlist_serves_by_its_snapshot_in_the_playlists_entry() {
    let list = |snap: &str| {
        (
            Key::Playlists,
            entry("user-a", None, 1, 1, playlists_rows(&[(PL1, snap)])),
        )
    };
    let tracks = (
        Key::Playlist(PL1.to_owned()),
        entry("user-a", Some("snap-1"), 3, 1, songs(3)),
    );
    // Equal snapshots: no request.
    let r = rig_with(
        server_with_lists(),
        true,
        dir_with(vec![list("snap-1"), tracks.clone()]),
    );
    let page = r.p.playlist_items(PL1, 0).await.unwrap();
    assert_eq!(page.items.len(), 3);
    assert_eq!((page.total, page.next_offset), (Some(3), None));
    r.cache.settle().await;
    assert_eq!(r.requests("/playlists/"), 0);
    // The playlist changed: the old rows are dropped, one request, the new entry is stored.
    let r = rig_with(
        server_with_lists(),
        true,
        dir_with(vec![list("snap-2"), tracks]),
    );
    r.server.list_tracks.store(2, SeqCst);
    let page = r.p.playlist_items(PL1, 0).await.unwrap();
    assert_eq!(page.items.len(), 2);
    r.cache.settle().await;
    assert_eq!(r.requests("/playlists/"), 1);
    let e = r.stored(&Key::Playlist(PL1.to_owned())).unwrap();
    assert_eq!(e.stamp.as_deref(), Some("snap-2"));
    assert!(matches!(&e.rows, Rows::Tracks(t) if t.len() == 2));
    // And it serves again with no request.
    assert_eq!(r.p.playlist_items(PL1, 0).await.unwrap().items.len(), 2);
    assert_eq!(r.requests("/playlists/"), 1);
}

#[tokio::test]
async fn a_playlist_not_in_the_playlists_entry_is_never_cached() {
    let dir = dir_with(vec![(
        Key::Playlists,
        entry("user-a", None, 1, 1, playlists_rows(&[(PL1, "snap-1")])),
    )]);
    let r = rig_with(server_with_lists(), true, dir);
    for _ in 0..2 {
        assert_eq!(r.p.playlist_items(PL2, 0).await.unwrap().items.len(), 3);
        r.cache.settle().await;
    }
    assert_eq!(r.requests("/playlists/"), 2);
    assert!(r.stored(&Key::Playlist(PL2.to_owned())).is_none());
    // Without any playlists entry nothing is kept either.
    let r = rig_with(server_with_lists(), true, tempfile::tempdir().unwrap());
    r.p.playlist_items(PL1, 0).await.unwrap();
    r.cache.settle().await;
    assert!(r.stored(&Key::Playlist(PL1.to_owned())).is_none());
}

#[tokio::test]
async fn a_stale_file_of_a_playlist_that_left_the_list_is_deleted() {
    let dir = dir_with(vec![
        (
            Key::Playlists,
            entry("user-a", None, 1, 1, playlists_rows(&[(PL1, "snap-1")])),
        ),
        (
            Key::Playlist(PL2.to_owned()),
            entry("user-a", Some("snap-9"), 3, 1, songs(3)),
        ),
    ]);
    let r = rig_with(server_with_lists(), true, dir);
    r.p.playlist_items(PL2, 0).await.unwrap();
    r.cache.settle().await;
    assert_eq!(r.requests("/playlists/"), 1);
    assert!(r.stored(&Key::Playlist(PL2.to_owned())).is_none());
}

#[tokio::test]
async fn an_albums_tracks_expire_after_thirty_days() {
    const DAY: u64 = 24 * 60 * 60;
    let t0 = 1_000_000u64;
    let make = || {
        dir_with(vec![(
            Key::Album(AL1.to_owned()),
            entry("user-a", None, 3, t0, songs(3)),
        )])
    };
    let at = |days: u64| -> super::Clock { Arc::new(move || t0 + days * DAY) };
    let r = rig_with(server_with_lists(), true, make());
    r.cache.set_clock(at(29));
    assert_eq!(r.p.album_tracks(AL1, 0).await.unwrap().items.len(), 3);
    r.cache.settle().await;
    assert_eq!(r.requests("/albums/"), 0);

    let r = rig_with(server_with_lists(), true, make());
    r.cache.set_clock(at(31));
    r.server.list_tracks.store(2, SeqCst);
    assert_eq!(r.p.album_tracks(AL1, 0).await.unwrap().items.len(), 2);
    r.cache.settle().await;
    assert_eq!(r.requests("/albums/"), 1);
    // Replaced, stamped with the time of the fetch.
    let e = r.stored(&Key::Album(AL1.to_owned())).unwrap();
    assert_eq!(e.fetched_at, t0 + 31 * DAY);
    assert_eq!(r.p.album_tracks(AL1, 0).await.unwrap().items.len(), 2);
    assert_eq!(r.requests("/albums/"), 1);
}

#[tokio::test]
async fn like_reads_answer_albums_from_the_saved_albums_list() {
    let server = Server::new(120);
    let dir = dir_with_file(&server, "user-a");
    let store = Store::new(dir.path().join("spotify-library"));
    assert!(store.save(
        &Key::Albums,
        &entry("user-a", Some("at-1"), 1, 1, albums_rows(&[(AL1, "at-1")]))
    ));
    let r = rig_with(server, true, dir);
    let asked = [
        format!("spotify:album:{AL1}"),
        format!("spotify:album:{AL2}"),
        uri(3),
    ];
    assert_eq!(r.p.liked(&asked).await.unwrap(), [true, false, true]);
    r.cache.settle().await;
    assert_eq!(r.requests("/me/library/contains"), 0);
    // A saved-albums list that is not complete leaves albums to the network, as before.
    let server = Server::new(120);
    let dir = dir_with_file(&server, "user-a");
    let r = rig_with(server, true, dir);
    assert_eq!(r.p.liked(&asked).await.unwrap(), [true, true, true]);
    assert_eq!(r.requests("/me/library/contains"), 1);
    let last = r.mock.lines().last().cloned().unwrap();
    assert!(!last.contains("track"), "{last}");
}

#[tokio::test]
async fn saving_or_removing_an_album_drops_the_saved_albums_list() {
    let dir = dir_with(vec![(
        Key::Albums,
        entry("user-a", Some("at-9"), 1, 1, albums_rows(&[(AL2, "at-9")])),
    )]);
    let r = rig_with(server_with_lists(), true, dir);
    // Served from the file: no request.
    assert_eq!(r.p.albums(0).await.unwrap().items[0].id, AL2);
    assert_eq!(r.requests("/me/albums"), 0);
    r.p.set_liked(&format!("spotify:album:{AL2}"), false)
        .await
        .unwrap();
    r.cache.settle().await;
    assert!(!r.folder().join("albums.json").exists());
    // The next first page reloads from the network and fills the entry again.
    let al = r.p.albums(0).await.unwrap();
    assert_eq!(al.items[0].id, AL1);
    r.cache.settle().await;
    assert_eq!(r.requests("/me/albums"), 1);
    assert_eq!(r.requests("DELETE /me/library"), 1);
    let e = r.stored(&Key::Albums).unwrap();
    assert_eq!(e.stamp.as_deref(), Some("at-1"));
    // A like of a track leaves it alone.
    r.p.set_liked(&uri(1), true).await.unwrap();
    r.cache.settle().await;
    assert!(r.folder().join("albums.json").exists());
}

#[tokio::test]
async fn pages_fetched_in_order_are_kept_and_the_finished_list_is_written() {
    let r = rig_with(server_with_lists(), true, tempfile::tempdir().unwrap());
    r.server.list_tracks.store(120, SeqCst);
    // The playlists list first: one page, so it is complete and written with its snapshots.
    let pl = r.p.playlists(0).await.unwrap();
    assert_eq!(pl.items.len(), 1);
    r.cache.settle().await;
    let e = r.stored(&Key::Playlists).unwrap();
    assert!(matches!(&e.rows, Rows::Playlists(p) if p[0].snapshot.as_deref() == Some("snap-1")));
    // A playlist of 120 tracks: 3 pages of 50.
    assert_eq!(r.p.playlist_items(PL1, 0).await.unwrap().items.len(), 50);
    assert_eq!(r.requests("/playlists/"), 1);
    // The same page again: from memory.
    assert_eq!(r.p.playlist_items(PL1, 0).await.unwrap().items.len(), 50);
    assert_eq!(r.requests("/playlists/"), 1);
    // Not the next page: the network, kept nowhere.
    assert_eq!(r.p.playlist_items(PL1, 100).await.unwrap().items.len(), 20);
    assert_eq!(r.requests("/playlists/"), 2);
    r.cache.settle().await;
    assert!(r.stored(&Key::Playlist(PL1.to_owned())).is_none());
    assert_eq!(r.p.playlist_items(PL1, 50).await.unwrap().items.len(), 50);
    assert_eq!(r.p.playlist_items(PL1, 100).await.unwrap().items.len(), 20);
    assert_eq!(r.requests("/playlists/"), 4);
    r.cache.settle().await;
    let e = r.stored(&Key::Playlist(PL1.to_owned())).unwrap();
    assert_eq!(e.stamp.as_deref(), Some("snap-1"));
    assert!(matches!(&e.rows, Rows::Tracks(t) if t.len() == 120));
    // Complete: one page of all 120, no request.
    let all = r.p.playlist_items(PL1, 0).await.unwrap();
    assert_eq!(
        (all.items.len(), all.total, all.next_offset),
        (120, Some(120), None)
    );
    assert_eq!(r.requests("/playlists/"), 4);
}

#[tokio::test]
async fn an_error_is_returned_and_nothing_is_kept() {
    let r = rig_with(server_with_lists(), true, tempfile::tempdir().unwrap());
    *r.server.fail_once.lock().unwrap() = Some("/me/albums".to_owned());
    let e = r.p.albums(0).await.unwrap_err();
    assert_eq!(e.kind, LibErrorKind::Http);
    r.cache.settle().await;
    assert!(!r.folder().join("albums.json").exists());
    assert_eq!(r.p.albums(0).await.unwrap().items.len(), 1);
    r.cache.settle().await;
    assert!(r.folder().join("albums.json").exists());
    assert_eq!(r.requests("/me/albums"), 2);
}

#[tokio::test]
async fn the_other_lists_follow_the_login_and_the_account() {
    let files = || {
        vec![
            (
                Key::Playlists,
                entry("user-a", None, 1, 1, playlists_rows(&[(PL1, "snap-1")])),
            ),
            (
                Key::Albums,
                entry("user-a", Some("at-1"), 1, 1, albums_rows(&[(AL1, "at-1")])),
            ),
        ]
    };
    // No stored login: nothing is served, the call fails as today.
    let r = rig_with(server_with_lists(), false, dir_with(files()));
    assert_eq!(
        r.p.playlists(0).await.unwrap_err().kind,
        LibErrorKind::WebNotLoggedIn
    );
    assert_eq!(
        r.p.albums(0).await.unwrap_err().kind,
        LibErrorKind::WebNotLoggedIn
    );
    assert_eq!(r.mock.lines().len(), 0);
    // A logout empties the folder and nothing serves afterwards.
    let r = rig_with(server_with_lists(), true, dir_with(files()));
    assert_eq!(r.p.albums(0).await.unwrap().items.len(), 1);
    r.p.logout(STEP_WEB).await.unwrap();
    r.cache.settle().await;
    assert!(!r.folder().join("albums.json").exists());
    assert!(!r.folder().join("playlists.json").exists());
    assert_eq!(
        r.p.albums(0).await.unwrap_err().kind,
        LibErrorKind::WebNotLoggedIn
    );
    // Another account's files, with only a list (no Liked) on disk: cleared once.
    let server = server_with_lists();
    *server.me.lock().unwrap() = "user-b".to_owned();
    let mut r = rig_with(server, true, dir_with(files()));
    assert_eq!(r.p.albums(0).await.unwrap().items.len(), 1);
    r.cache.settle().await;
    assert!(!r.folder().join("albums.json").exists());
    assert!(!r.folder().join("playlists.json").exists());
    assert_eq!(r.changes(), 1);
}

// ---------------------------------------------------------------- the watch's reconcile (step 4)

/// A folder with a complete Liked file of the server's list and the given entries (`user-a`).
fn dir_with_liked(server: &Server, entries: Vec<(Key, Entry)>) -> tempfile::TempDir {
    let dir = dir_with_file(server, "user-a");
    let store = Store::new(dir.path().join("spotify-library"));
    for (k, e) in entries {
        assert!(store.save(&k, &e), "{k:?}");
    }
    dir
}

/// The server's lists of `server_with_lists`, over `n` liked songs.
fn server_with(n: u32) -> Arc<Server> {
    let s = Server::new(n);
    *s.playlists.lock().unwrap() = vec![(PL1.to_owned(), "snap-1".to_owned())];
    *s.albums.lock().unwrap() = vec![(AL1.to_owned(), "at-1".to_owned())];
    s
}

/// Entries equal to `server_with`'s lists.
fn matching_lists() -> Vec<(Key, Entry)> {
    vec![
        (
            Key::Playlists,
            entry("user-a", None, 1, 1, playlists_rows(&[(PL1, "snap-1")])),
        ),
        (
            Key::Albums,
            entry("user-a", Some("at-1"), 1, 1, albums_rows(&[(AL1, "at-1")])),
        ),
    ]
}

impl Rig {
    /// One library check (the timer's or a hint's), and the events it sent at once.
    async fn check(&mut self) -> usize {
        self.p.watch.check_now().await;
        self.changes()
    }
}

#[tokio::test]
async fn a_check_whose_liked_stamp_differs_head_syncs_then_sends_one_event() {
    let server = Server::new(100);
    let dir = dir_with_liked(&server, vec![]);
    let mut r = rig_with(server, true, dir);
    r.server.like(500);
    r.server.like(501);
    // The first check after a start acts on what differs from the files.
    assert_eq!(r.check().await, 1);
    r.cache.settle().await;
    assert_eq!(r.changes(), 0);
    // The fingerprint's one liked request and one head-sync page.
    assert_eq!(r.requests(" /me/tracks?limit=1 "), 1);
    assert_eq!(r.requests(" /me/tracks?limit=50"), 1);
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
    let page = r.p.liked_tracks(0).await.unwrap();
    assert_eq!(page.items[0].uri, uri(501));
    assert_eq!(page.total, Some(102));
    // Agreeing now: the next check syncs nothing.
    assert_eq!(r.check().await, 0);
    r.cache.settle().await;
    assert_eq!(r.requests(" /me/tracks?limit=50"), 1);
}

#[tokio::test]
async fn a_first_check_with_equal_stamps_asks_only_the_fingerprint_in_order() {
    let server = server_with(10);
    let dir = dir_with_liked(&server, matching_lists());
    let mut r = rig_with(server, true, dir);
    assert_eq!(r.check().await, 0);
    r.cache.settle().await;
    assert_eq!(r.changes(), 0);
    assert_eq!(
        r.mock.lines(),
        [
            "GET /me HTTP/1.1",
            "GET /me/playlists?limit=50&offset=0 HTTP/1.1",
            "GET /me/tracks?limit=1 HTTP/1.1",
            "GET /me/albums?limit=1 HTTP/1.1",
        ]
    );
    // The lists still serve from the files.
    r.p.playlists(0).await.unwrap();
    r.p.albums(0).await.unwrap();
    r.p.liked_tracks(0).await.unwrap();
    r.cache.settle().await;
    assert_eq!(r.mock.lines().len(), 4);
}

#[tokio::test]
async fn a_renamed_playlist_with_the_same_snapshot_replaces_the_playlists_list() {
    let server = server_with(10);
    let tracks = (
        Key::Playlist(PL1.to_owned()),
        entry("user-a", Some("snap-1"), 3, 1, songs(3)),
    );
    let mut lists = matching_lists();
    lists.push(tracks);
    let dir = dir_with_liked(&server, lists);
    let mut r = rig_with(server, true, dir);
    r.server
        .names
        .lock()
        .unwrap()
        .insert(PL1.to_owned(), "Renamed".to_owned());
    assert_eq!(r.check().await, 1);
    r.cache.settle().await;
    let e = r.stored(&Key::Playlists).unwrap();
    match &e.rows {
        Rows::Playlists(p) => {
            assert_eq!(p.len(), 1);
            assert_eq!(p[0].playlist.name, "Renamed");
        }
        _ => panic!("not playlists"),
    }
    // No request beyond the fingerprint; the playlist's tracks keep their entry.
    assert_eq!(r.mock.lines().len(), 4);
    assert!(r.stored(&Key::Playlist(PL1.to_owned())).is_some());
    let pl = r.p.playlists(0).await.unwrap();
    assert_eq!(pl.items[0].name, "Renamed");
    assert_eq!(r.requests("/me/playlists?limit=50"), 1);
    // The same again is no change.
    assert_eq!(r.check().await, 0);
}

#[tokio::test]
async fn a_changed_snapshot_drops_only_that_playlists_tracks() {
    let server = server_with(10);
    *server.playlists.lock().unwrap() = vec![
        (PL1.to_owned(), "snap-1".to_owned()),
        (PL2.to_owned(), "snap-9".to_owned()),
    ];
    let mut lists = matching_lists();
    lists[0] = (
        Key::Playlists,
        entry(
            "user-a",
            None,
            2,
            1,
            playlists_rows(&[(PL1, "snap-1"), (PL2, "snap-2")]),
        ),
    );
    lists.push((
        Key::Playlist(PL1.to_owned()),
        entry("user-a", Some("snap-1"), 3, 1, songs(3)),
    ));
    lists.push((
        Key::Playlist(PL2.to_owned()),
        entry("user-a", Some("snap-2"), 3, 1, songs(3)),
    ));
    let dir = dir_with_liked(&server, lists);
    let mut r = rig_with(server, true, dir);
    // A track list read before the check is in memory too.
    assert_eq!(r.p.playlist_items(PL2, 0).await.unwrap().items.len(), 3);
    assert_eq!(r.check().await, 1);
    r.cache.settle().await;
    assert!(r.stored(&Key::Playlist(PL2.to_owned())).is_none());
    assert!(r.stored(&Key::Playlist(PL1.to_owned())).is_some());
    assert_eq!(r.requests("/playlists/"), 0);
    r.p.playlist_items(PL1, 0).await.unwrap();
    assert_eq!(r.requests("/playlists/"), 0);
    r.p.playlist_items(PL2, 0).await.unwrap();
    assert_eq!(r.requests("/playlists/"), 1);
}

#[tokio::test]
async fn a_failed_albums_reload_keeps_the_old_list_and_the_next_check_retries() {
    let server = server_with(10);
    *server.albums.lock().unwrap() = vec![
        (AL2.to_owned(), "at-2".to_owned()),
        (AL1.to_owned(), "at-1".to_owned()),
    ];
    let dir = dir_with_liked(&server, matching_lists());
    let mut r = rig_with(server, true, dir);
    *r.server.fail_once.lock().unwrap() = Some("/me/albums?limit=50".to_owned());
    assert_eq!(r.check().await, 0);
    r.cache.settle().await;
    let ids = |r: &Rig| match r.stored(&Key::Albums).unwrap().rows {
        Rows::Albums(a) => a.into_iter().map(|a| a.album.id).collect::<Vec<_>>(),
        _ => panic!("not albums"),
    };
    assert_eq!(ids(&r), [AL1]);
    assert_eq!(r.p.albums(0).await.unwrap().items.len(), 1);
    // The same fingerprint again: the cache's stamp still differs, so it retries.
    assert_eq!(r.check().await, 1);
    r.cache.settle().await;
    assert_eq!(ids(&r), [AL2, AL1]);
    assert_eq!(r.p.albums(0).await.unwrap().items.len(), 2);
    assert_eq!(r.requests("/me/albums?limit=50"), 2);
    // Agreeing now.
    assert_eq!(r.check().await, 0);
    assert_eq!(r.requests("/me/albums?limit=50"), 2);
}

#[tokio::test]
async fn a_reload_the_check_starts_sends_its_own_event_when_it_installs() {
    let server = server_with(100);
    let dir = dir_with_liked(&server, matching_lists());
    let mut r = rig_with(server, true, dir);
    assert_eq!(r.check().await, 0);
    // An unlike elsewhere: the head sync cannot explain the count, a full reload follows.
    r.server.unlike(5);
    assert_eq!(r.check().await, 1);
    // The old rows serve until the reload installs.
    r.cache.settle().await;
    assert_eq!(r.changes(), 1);
    assert_eq!(r.file_uris().unwrap(), r.server.uris());
    assert_eq!(r.p.liked_tracks(0).await.unwrap().total, Some(99));
}

#[tokio::test]
async fn a_check_in_flight_across_a_clear_changes_nothing() {
    for reset_watch in [true, false] {
        let server = Server::new(100);
        let dir = dir_with_liked(&server, vec![]);
        let mut r = rig_with(server, true, dir);
        r.server.like(500);
        // The fingerprint's liked request is the first `/me/tracks` one.
        let (reached, go) = pause_at(&r.server, 1);
        let watch = r.p.watch.clone();
        let task = tokio::spawn(async move { watch.check_now().await });
        wait(reached).await;
        // A login change (the watch reset too) or a lost login (the cache alone).
        r.cache.clear().await;
        if reset_watch {
            r.p.watch.reset();
        }
        go.send(()).unwrap();
        task.await.unwrap();
        r.cache.settle().await;
        assert_eq!(r.changes(), 0, "reset_watch {reset_watch}");
        assert_eq!(r.requests(" /me/tracks?limit=50"), 0);
        assert!(r.file_uris().is_none());
        assert!(r.stored(&Key::Playlists).is_none());
    }
}

// ---------------------------------------------------------------- search and explore (step 5)

const MIN: u64 = 60;

/// A clock the test moves, in seconds.
fn moving_clock(r: &Rig) -> Arc<std::sync::atomic::AtomicU64> {
    let t = Arc::new(std::sync::atomic::AtomicU64::new(1_000_000));
    let c = t.clone();
    r.cache.set_clock(Arc::new(move || c.load(SeqCst)));
    t
}

fn artist_uri() -> String {
    format!("spotify:artist:{}", id(5))
}

fn album_uri() -> String {
    format!("spotify:album:{}", id(6))
}

#[tokio::test]
async fn a_repeated_search_sends_no_request_until_it_expires() {
    let r = rig(0);
    let t = moving_clock(&r);
    let a = r.p.search("q", 0).await.unwrap();
    assert_eq!(r.p.search("q", 0).await.unwrap(), a);
    let b = r.p.search_albums("q", 0).await.unwrap();
    assert_eq!(r.p.search_albums("q", 0).await.unwrap(), b);
    let c = r.p.search_playlists("q", 0).await.unwrap();
    assert_eq!(r.p.search_playlists("q", 0).await.unwrap(), c);
    assert_eq!(r.requests("/search?type=track"), 1);
    assert_eq!(r.requests("/search?type=album"), 1);
    assert_eq!(r.requests("/search?type=playlist"), 1);
    // Another offset or another text is another answer.
    r.p.search("q", 20).await.unwrap();
    r.p.search("other", 0).await.unwrap();
    assert_eq!(r.requests("/search?type=track"), 3);
    // Just inside ten minutes: still kept; past them: one request, then kept again.
    t.fetch_add(10 * MIN - 1, SeqCst);
    r.p.search("q", 0).await.unwrap();
    assert_eq!(r.requests("/search?type=track"), 3);
    t.fetch_add(1, SeqCst);
    assert_eq!(r.p.search("q", 0).await.unwrap(), a);
    assert_eq!(r.requests("/search?type=track"), 4);
    r.p.search("q", 0).await.unwrap();
    assert_eq!(r.requests("/search?type=track"), 4);
    // Memory only: nothing was written.
    r.cache.settle().await;
    assert!(
        std::fs::read_dir(r.folder())
            .map(|d| d.count() == 0)
            .unwrap_or(true)
    );
}

#[tokio::test]
async fn explore_answers_are_kept_for_an_hour() {
    let r = rig(0);
    let t = moving_clock(&r);
    let (au, bu) = (artist_uri(), album_uri());
    let artist = r.p.artist(&au).await.unwrap();
    let album = r.p.album(&bu).await.unwrap();
    let rel =
        r.p.artist_releases(&au, ReleaseGroup::Singles, 0)
            .await
            .unwrap();
    let sent = r.mock.lines().len();
    assert_eq!(r.p.artist(&au).await.unwrap(), artist);
    assert_eq!(r.p.album(&bu).await.unwrap(), album);
    assert_eq!(
        r.p.artist_releases(&au, ReleaseGroup::Singles, 0)
            .await
            .unwrap(),
        rel
    );
    assert_eq!(r.mock.lines().len(), sent);
    // Another group is another answer.
    r.p.artist_releases(&au, ReleaseGroup::Albums, 0)
        .await
        .unwrap();
    assert_eq!(r.mock.lines().len(), sent + 1);
    t.fetch_add(60 * MIN - 1, SeqCst);
    r.p.album(&bu).await.unwrap();
    assert_eq!(r.mock.lines().len(), sent + 1);
    t.fetch_add(1, SeqCst);
    assert_eq!(r.p.album(&bu).await.unwrap(), album);
    assert_eq!(r.mock.lines().len(), sent + 2);
    r.p.artist(&au).await.unwrap();
    assert!(r.mock.lines().len() > sent + 2);
}

#[tokio::test]
async fn an_error_is_never_kept_by_search_or_explore() {
    let r = rig(0);
    *r.server.fail_once.lock().unwrap() = Some("/search?type=album".to_owned());
    assert_eq!(
        r.p.search_albums("q", 0).await.unwrap_err().kind,
        LibErrorKind::Http
    );
    assert_eq!(r.p.search_albums("q", 0).await.unwrap().items.len(), 1);
    assert_eq!(r.requests("/search?type=album"), 2);
    *r.server.fail_once.lock().unwrap() = Some("/albums/".to_owned());
    let bu = album_uri();
    assert!(r.p.album(&bu).await.is_err());
    assert!(r.p.album(&bu).await.is_ok());
    assert_eq!(r.requests("/albums/"), 2);
    // An invalid query is an error and is not kept either.
    assert_eq!(
        r.p.search("", 0).await.unwrap_err().kind,
        LibErrorKind::InvalidArgument
    );
    assert!(r.cache.lock().search.map.len() <= 1);
}

#[tokio::test]
async fn a_logout_empties_the_kept_answers() {
    let r = rig(0);
    r.p.search("q", 0).await.unwrap();
    r.p.album(&album_uri()).await.unwrap();
    assert_eq!(r.cache.lock().search.map.len(), 1);
    assert_eq!(r.cache.lock().explore.map.len(), 1);
    r.p.logout(STEP_WEB).await.unwrap();
    r.cache.settle().await;
    assert!(r.cache.lock().search.map.is_empty());
    assert!(r.cache.lock().explore.map.is_empty());
    // Not served any more: the call goes to the Web API and fails as it does without a login.
    let sent = r.mock.lines().len();
    assert_eq!(
        r.p.search("q", 0).await.unwrap_err().kind,
        LibErrorKind::WebNotLoggedIn
    );
    assert_eq!(r.mock.lines().len(), sent);
}

#[tokio::test]
async fn a_clear_during_a_fetch_keeps_nothing() {
    let r = rig(0);
    let g0 = r.cache.generation();
    let c = r.cache.clone();
    // The answer arrives after a clear: it is returned, not kept.
    let v = r
        .cache
        .memoized(super::MemoKey::Artist("x".to_owned()), async move {
            c.clear().await;
            Ok(super::MemoVal::Albums(crate::webapi::AlbumPage {
                items: vec![],
                skipped: 0,
                next_offset: None,
                total: Some(0),
            }))
        })
        .await;
    assert!(v.is_ok());
    assert_ne!(r.cache.generation(), g0);
    assert!(r.cache.lock().explore.map.is_empty());
}

#[test]
fn the_sixty_fifth_answer_evicts_the_oldest() {
    let mut m = super::Memo::default();
    let page = super::MemoVal::Albums(crate::webapi::AlbumPage {
        items: vec![],
        skipped: 0,
        next_offset: None,
        total: Some(0),
    });
    for i in 0..65u32 {
        m.put(super::MemoKey::Songs(format!("q{i}"), 0), 1, page.clone());
    }
    assert_eq!(m.map.len(), 64);
    assert_eq!(m.order.len(), 64);
    assert!(
        m.get(&super::MemoKey::Songs("q0".into(), 0), 1, 10)
            .is_none()
    );
    assert!(
        m.get(&super::MemoKey::Songs("q1".into(), 0), 1, 10)
            .is_some()
    );
    assert!(
        m.get(&super::MemoKey::Songs("q64".into(), 0), 1, 10)
            .is_some()
    );
    // A key put again moves to the back and does not grow the map.
    m.put(super::MemoKey::Songs("q1".into(), 0), 2, page.clone());
    m.put(super::MemoKey::Songs("new".into(), 0), 2, page);
    assert_eq!(m.map.len(), 64);
    assert!(
        m.get(&super::MemoKey::Songs("q2".into(), 0), 2, 10)
            .is_none()
    );
    assert!(
        m.get(&super::MemoKey::Songs("q1".into(), 0), 2, 10)
            .is_some()
    );
}
