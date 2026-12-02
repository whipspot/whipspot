//! The Search route's notes: the top bar owns the search field (MD54) and the track page draws
//! what the last query found; this tells when there is nothing to list yet. A provider that also
//! searches albums and playlists gets a chip row (D10) over the kind on show.

use lune_ui::paint::Rect;
use lune_ui::ui::Ui;
use whipspot_core::provider::model::Capabilities;

use crate::artist::{CHIP_GAP, CHIP_H, chip_button, chip_width};
use crate::library::{LibraryModel, ListKind, SearchKinds};
use crate::theme::Look;

/// What a search finds, one chip each.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchKind {
    #[default]
    Songs,
    Albums,
    Playlists,
}

impl SearchKind {
    /// The chip's text (no count: the row must not reflow as answers arrive).
    pub fn label(self) -> &'static str {
        match self {
            SearchKind::Songs => "Songs",
            SearchKind::Albums => "Albums",
            SearchKind::Playlists => "Playlists",
        }
    }

    /// The list that holds this kind's results.
    pub fn list(self) -> ListKind {
        match self {
            SearchKind::Songs => ListKind::Search,
            SearchKind::Albums => ListKind::SearchAlbums,
            SearchKind::Playlists => ListKind::SearchPlaylists,
        }
    }
}

/// The kinds beyond songs a provider with `caps` can search.
pub fn kinds_of(caps: &Capabilities) -> SearchKinds {
    SearchKinds {
        albums: caps.search && caps.search_albums,
        playlists: caps.search && caps.search_playlists,
    }
}

/// The chips to show for `kinds`: none when songs are all there is (the page is then the plain
/// track page).
pub fn chips(kinds: SearchKinds) -> Vec<SearchKind> {
    let mut out = vec![SearchKind::Songs];
    if kinds.albums {
        out.push(SearchKind::Albums);
    }
    if kinds.playlists {
        out.push(SearchKind::Playlists);
    }
    if out.len() == 1 { Vec::new() } else { out }
}

/// What the Search route says instead of a list: the provider cannot search, or no query has run.
/// `None` once there are results (or a pending search) to list.
pub fn message(supported: bool, library: &LibraryModel) -> Option<&'static str> {
    if !supported {
        Some("Search is not available.")
    } else if library.search.is_none() {
        Some("Search for tracks by title, artist or album.")
    } else {
        None
    }
}

/// Draws the chip row with its left edge at `x` and its top at `y`; the chip pressed, if any.
pub fn chip_row(
    ui: &mut Ui<'_>,
    k: &Look,
    (x, y): (f32, f32),
    chips: &[SearchKind],
    selected: SearchKind,
) -> Option<SearchKind> {
    let mut cx = x;
    let mut chosen = None;
    for &kind in chips {
        let w = chip_width(kind.label());
        let r = Rect::new(cx, y, w, CHIP_H);
        if chip_button(
            ui,
            k,
            ("search-chip", kind as u8),
            r,
            kind.label(),
            kind == selected,
        ) {
            chosen = Some(kind);
        }
        cx += w + CHIP_GAP;
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chips_follow_the_kinds_and_are_none_for_songs_only() {
        let none = SearchKinds::default();
        assert!(chips(none).is_empty());
        let albums = SearchKinds {
            albums: true,
            playlists: false,
        };
        assert_eq!(chips(albums), [SearchKind::Songs, SearchKind::Albums]);
        let both = SearchKinds {
            albums: true,
            playlists: true,
        };
        assert_eq!(
            chips(both),
            [SearchKind::Songs, SearchKind::Albums, SearchKind::Playlists]
        );
    }
}
