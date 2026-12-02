//! [`Library`] for Spotify: delegates to [`WebApi`], which validates arguments before any token
//! or network use. [`webapi::Error`] maps to [`LibraryError`] with the same wire kind, text and
//! retry seconds.

use crate::{provider::SpotifyProvider, webapi};
use whipspot_core::provider::{
    AlbumDetail, AlbumPage, ArtistPage, BoxFuture, LibErrorKind, Library, LibraryError,
    PlaylistPage, ReleaseGroup, TrackPage,
};

impl From<webapi::Error> for LibraryError {
    fn from(e: webapi::Error) -> Self {
        use webapi::Error as E;
        let kind = match &e {
            E::RateLimited { .. } => LibErrorKind::RateLimited,
            E::WebNotLoggedIn => LibErrorKind::WebNotLoggedIn,
            E::NotReadable => LibErrorKind::NotReadable,
            E::AccessDenied => LibErrorKind::AccessDenied,
            E::InvalidId | E::InvalidOffset | E::InvalidQuery => LibErrorKind::InvalidArgument,
            E::UnexpectedShape => LibErrorKind::UnexpectedShape,
            E::Http(_) => LibErrorKind::Http,
            E::Network => LibErrorKind::Network,
            E::CredentialStore => LibErrorKind::CredentialStore,
            E::AuthFailed => LibErrorKind::AuthFailed,
        };
        LibraryError {
            kind,
            message: e.to_string(),
            retry_after_secs: e.retry_after_secs(),
        }
    }
}

/// Logs a failed library call with what was asked and the error's kind and text (fixed texts),
/// then maps it over.
fn logged<T>(
    r: Result<T, webapi::Error>,
    what: impl FnOnce() -> String,
) -> Result<T, LibraryError> {
    r.map_err(|e| {
        log::warn!("spotify library: {} failed: {} ({e})", what(), e.kind());
        e.into()
    })
}

impl SpotifyProvider {
    /// A `WebNotLoggedIn` means the stored Web login is gone: the library cache is cleared.
    async fn seen<T>(&self, r: Result<T, webapi::Error>) -> Result<T, webapi::Error> {
        if let (Err(webapi::Error::WebNotLoggedIn), Some(c)) = (&r, &self.cache) {
            c.clear().await;
        }
        r
    }
}

impl Library for SpotifyProvider {
    fn playlists(&self, offset: u32) -> BoxFuture<'_, Result<PlaylistPage, LibraryError>> {
        Box::pin(async move {
            // The cache clears itself on `WebNotLoggedIn`; without one `seen` has nothing to do.
            let r = match &self.cache {
                Some(c) => c.playlists(offset).await,
                None => self.api.playlists(offset).await,
            };
            logged(r, || format!("playlists offset {offset}"))
        })
    }

    fn liked_tracks(&self, offset: u32) -> BoxFuture<'_, Result<TrackPage, LibraryError>> {
        Box::pin(async move {
            // The cache clears itself on `WebNotLoggedIn`; without one `seen` has nothing to do.
            let r = match &self.cache {
                Some(c) => c.liked_tracks(offset).await,
                None => self.api.liked_tracks(offset).await,
            };
            logged(r, || format!("liked tracks offset {offset}"))
        })
    }

    fn playlist_items<'a>(
        &'a self,
        id: &'a str,
        offset: u32,
    ) -> BoxFuture<'a, Result<TrackPage, LibraryError>> {
        Box::pin(async move {
            let r = match &self.cache {
                Some(c) => c.playlist_items(id, offset).await,
                None => self.api.playlist_items(id, offset).await,
            };
            logged(r, || format!("playlist {id} items offset {offset}"))
        })
    }

    fn albums(&self, offset: u32) -> BoxFuture<'_, Result<AlbumPage, LibraryError>> {
        Box::pin(async move {
            let r = match &self.cache {
                Some(c) => c.saved_albums(offset).await,
                None => self.api.saved_albums(offset).await,
            };
            logged(r, || format!("saved albums offset {offset}"))
        })
    }

    fn album_tracks<'a>(
        &'a self,
        id: &'a str,
        offset: u32,
    ) -> BoxFuture<'a, Result<TrackPage, LibraryError>> {
        Box::pin(async move {
            let r = match &self.cache {
                Some(c) => c.album_tracks(id, offset).await,
                None => self.api.album_tracks(id, offset).await,
            };
            logged(r, || format!("album {id} tracks offset {offset}"))
        })
    }

    fn search<'a>(
        &'a self,
        query: &'a str,
        offset: u32,
    ) -> BoxFuture<'a, Result<TrackPage, LibraryError>> {
        Box::pin(async move {
            let r = match &self.cache {
                Some(c) => c.search_tracks(query, offset).await,
                None => self.api.search_tracks(query, offset).await,
            };
            logged(self.seen(r).await, || format!("search offset {offset}"))
        })
    }

    fn search_albums<'a>(
        &'a self,
        query: &'a str,
        offset: u32,
    ) -> BoxFuture<'a, Result<AlbumPage, LibraryError>> {
        Box::pin(async move {
            let r = match &self.cache {
                Some(c) => c.search_albums(query, offset).await,
                None => self.api.search_albums(query, offset).await,
            };
            logged(self.seen(r).await, || {
                format!("album search offset {offset}")
            })
        })
    }

    fn search_playlists<'a>(
        &'a self,
        query: &'a str,
        offset: u32,
    ) -> BoxFuture<'a, Result<PlaylistPage, LibraryError>> {
        Box::pin(async move {
            let r = match &self.cache {
                Some(c) => c.search_playlists(query, offset).await,
                None => self.api.search_playlists(query, offset).await,
            };
            logged(self.seen(r).await, || {
                format!("playlist search offset {offset}")
            })
        })
    }

    fn liked<'a>(&'a self, uris: &'a [String]) -> BoxFuture<'a, Result<Vec<bool>, LibraryError>> {
        Box::pin(async move {
            // The cache clears itself on `WebNotLoggedIn`; without one `seen` has nothing to do.
            let r = match &self.cache {
                Some(c) => c.liked(uris).await,
                None => self.api.liked(uris).await,
            };
            logged(r, || format!("liked check of {} uris", uris.len()))
        })
    }

    fn set_liked<'a>(
        &'a self,
        uri: &'a str,
        liked: bool,
    ) -> BoxFuture<'a, Result<(), LibraryError>> {
        Box::pin(async move {
            let r = self.api.set_liked(uri, liked).await;
            if r.is_ok()
                && let Some(c) = &self.cache
            {
                c.after_set_saved(uri, liked).await;
            }
            logged(self.seen(r).await, || format!("set liked {uri} {liked}"))
        })
    }

    fn can_change_likes(&self) -> bool {
        self.api.can_change_likes()
    }

    fn artist<'a>(&'a self, uri: &'a str) -> BoxFuture<'a, Result<ArtistPage, LibraryError>> {
        Box::pin(async move {
            let r = match &self.cache {
                Some(c) => c.artist_page(uri).await,
                None => self.api.artist_page(uri).await,
            };
            logged(self.seen(r).await, || format!("artist {uri}"))
        })
    }

    fn album<'a>(&'a self, uri: &'a str) -> BoxFuture<'a, Result<AlbumDetail, LibraryError>> {
        Box::pin(async move {
            let r = match &self.cache {
                Some(c) => c.album(uri).await,
                None => self.api.album(uri).await,
            };
            logged(self.seen(r).await, || format!("album {uri}"))
        })
    }

    fn artist_releases<'a>(
        &'a self,
        uri: &'a str,
        group: ReleaseGroup,
        offset: u32,
    ) -> BoxFuture<'a, Result<AlbumPage, LibraryError>> {
        Box::pin(async move {
            let r = match &self.cache {
                Some(c) => c.artist_releases(uri, group, offset).await,
                None => self.api.artist_releases(uri, group, offset).await,
            };
            logged(self.seen(r).await, || {
                format!("artist {uri} releases {group:?} offset {offset}")
            })
        })
    }

    fn check_changes(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.watch.check_limited())
    }
}
