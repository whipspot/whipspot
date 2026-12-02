//! The right-click menus (D11): what each one offers, built from a neutral target and what its
//! owner provider can do, and what a picked entry does. Pure: no drawing here and no state; the
//! sheet keeps the open menu and draws it with luneui's menu (`Browse::context_menu`), the queue
//! page draws its own row menu with the same trailing groups.
//!
//! An entry whose action is unavailable is left out, never shown disabled.

use lune_ui::widgets::menu::{MenuItem, MenuRow};
use whipspot_core::player::PlayerAction;
use whipspot_core::provider::{Album, EntityRef, Track};

/// Most "Go to" entries one menu offers.
pub(crate) const MAX_GO: usize = 3;

/// What the owner provider lets a menu offer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Offer {
    /// Likes can be written now (`caps.likes` and a login that may change them).
    pub likes: bool,
    /// Albums can be saved and removed (`caps.save_albums`, and likes writable).
    pub save_albums: bool,
}

/// One thing a menu entry can do.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Entry {
    /// Play the row (or open the card and play it).
    Play,
    /// Append the track to the queue.
    Queue(Track),
    /// Save or remove the track (`liked` is what it is now).
    Like { uri: String, liked: bool },
    /// Open an artist or album page.
    Go(EntityRef),
    /// Open the card's page without playing.
    Open,
    /// Save or remove the album (`saved` is what it is now).
    Save { uri: String, saved: bool },
}

/// One row of a menu: what it does and its text.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Item {
    pub entry: Entry,
    pub label: String,
}

/// The rows of a menu in groups; a separator is drawn between groups, and an empty group is not
/// kept.
pub(crate) type Groups = Vec<Vec<Item>>;

/// What a card is: a route's card (a playlist, Liked songs) or an album with its description.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Card {
    Route,
    Album(Album),
}

fn item(entry: Entry, label: impl Into<String>) -> Item {
    Item {
        entry,
        label: label.into(),
    }
}

/// The artists' "Go to" entries: one per link the app can open, at most [`MAX_GO`]; the text names
/// the artist when there is more than one.
fn go_artists(artists: &[EntityRef], can_open: &dyn Fn(&EntityRef) -> bool) -> Vec<Item> {
    let refs: Vec<&EntityRef> = artists
        .iter()
        .filter(|r| can_open(r))
        .take(MAX_GO)
        .collect();
    let named = refs.len() > 1;
    refs.into_iter()
        .map(|r| {
            let label = if named {
                format!("Go to {}", r.name)
            } else {
                "Go to artist".to_owned()
            };
            item(Entry::Go(r.clone()), label)
        })
        .collect()
}

/// The like entry of `track` when likes can be written: "Add to Liked" or "Remove from Liked".
fn like_entry(track: &Track, liked: Option<bool>, offer: Offer) -> Vec<Item> {
    if !offer.likes {
        return Vec::new();
    }
    let liked = liked == Some(true);
    let label = if liked {
        "Remove from Liked"
    } else {
        "Add to Liked"
    };
    vec![item(
        Entry::Like {
            uri: track.uri.clone(),
            liked,
        },
        label,
    )]
}

/// The like and go-to groups of a track: the whole menu of the media control's cover and title,
/// and what the queue's row menu adds after its own entries.
pub(crate) fn current_menu(
    track: &Track,
    liked: Option<bool>,
    offer: Offer,
    can_open: &dyn Fn(&EntityRef) -> bool,
) -> Groups {
    let mut go = go_artists(&track.artists, can_open);
    if let Some(album) = track.album_ref.as_ref().filter(|r| can_open(r)) {
        go.push(item(Entry::Go(album.clone()), "Go to album"));
    }
    [like_entry(track, liked, offer), go]
        .into_iter()
        .filter(|g| !g.is_empty())
        .collect()
}

/// The menu of a track row: Play and Add to queue, then [`current_menu`]'s groups.
pub(crate) fn track_menu(
    track: &Track,
    liked: Option<bool>,
    offer: Offer,
    can_open: &dyn Fn(&EntityRef) -> bool,
) -> Groups {
    let mut groups = vec![vec![
        item(Entry::Play, "Play"),
        item(Entry::Queue(track.clone()), "Add to queue"),
    ]];
    groups.extend(current_menu(track, liked, offer, can_open));
    groups
}

/// The menu of a card: Play and Open, then (an album) Save to library or Remove from library and
/// Go to artist.
pub(crate) fn card_menu(
    card: &Card,
    saved: Option<bool>,
    offer: Offer,
    can_open: &dyn Fn(&EntityRef) -> bool,
) -> Groups {
    let mut groups = vec![vec![item(Entry::Play, "Play"), item(Entry::Open, "Open")]];
    if let Card::Album(album) = card {
        if offer.save_albums && !album.uri.is_empty() {
            let saved = saved == Some(true);
            let label = if saved {
                "Remove from library"
            } else {
                "Save to library"
            };
            groups.push(vec![item(
                Entry::Save {
                    uri: album.uri.clone(),
                    saved,
                },
                label,
            )]);
        }
        let go = go_artists(&album.artists, can_open);
        if !go.is_empty() {
            groups.push(go);
        }
    }
    groups
}

/// What a picked entry asks of the app; the sheet carries it out.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Do {
    /// Append the track to the queue ([`Do::action`]).
    Enqueue(Track),
    /// Flip the track's saved state through the like book.
    Like(String),
    /// Flip the album's saved state through the like book, and load the albums list again.
    Save(String),
    /// Open the artist or album page (switching the library to the link's provider first).
    Go(EntityRef),
    /// The card's route opens, and with `true` plays once loaded.
    Route { play: bool },
    /// Play the row the menu is for (its context and index are the sheet's).
    PlayRow,
}

impl Do {
    /// The player action this asks for, when it is one.
    pub(crate) fn action(&self) -> Option<PlayerAction> {
        match self {
            Do::Enqueue(track) => Some(PlayerAction::Enqueue(vec![track.clone()])),
            _ => None,
        }
    }
}

/// What `entry` does.
pub(crate) fn resolve(entry: &Entry, card: bool) -> Do {
    match entry {
        Entry::Play if card => Do::Route { play: true },
        Entry::Play => Do::PlayRow,
        Entry::Queue(track) => Do::Enqueue(track.clone()),
        Entry::Like { uri, .. } => Do::Like(uri.clone()),
        Entry::Go(r) => Do::Go(r.clone()),
        Entry::Open => Do::Route { play: false },
        Entry::Save { uri, .. } => Do::Save(uri.clone()),
    }
}

/// The rows luneui draws for `groups` (a separator between groups) and, for each, the position in
/// the flat entry list of the item it is (`None` for a separator); `labels` holds the items' texts
/// in order.
pub(crate) fn rows<'a>(
    groups: &Groups,
    labels: &'a [String],
) -> (Vec<MenuRow<'a>>, Vec<Option<usize>>) {
    let mut rows = Vec::new();
    let mut at = Vec::new();
    let mut n = 0;
    for (g, group) in groups.iter().enumerate() {
        if g > 0 {
            rows.push(MenuRow::Separator);
            at.push(None);
        }
        for _ in group {
            rows.push(MenuRow::Entry(MenuItem {
                text: labels[n].as_str(),
                ..MenuItem::default()
            }));
            at.push(Some(n));
            n += 1;
        }
    }
    (rows, at)
}

/// The items of `groups` in order.
pub(crate) fn flat(groups: &Groups) -> Vec<&Item> {
    groups.iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use whipspot_core::provider::AlbumKind;

    fn r(uri: &str, name: &str) -> EntityRef {
        EntityRef {
            uri: uri.into(),
            name: name.into(),
        }
    }

    fn track(artists: Vec<EntityRef>, album: Option<EntityRef>) -> Track {
        Track {
            uri: "p:track:1".into(),
            name: "T".into(),
            artist: "A".into(),
            album: "B".into(),
            duration_ms: 1000,
            images: vec![],
            year: None,
            album_ref: album,
            artists,
        }
    }

    fn album(artists: Vec<EntityRef>, uri: &str) -> Album {
        Album {
            id: "id".into(),
            uri: uri.into(),
            name: "B".into(),
            artist: "A".into(),
            track_count: None,
            images: vec![],
            year: None,
            artists,
            kind: AlbumKind::Album,
        }
    }

    fn labels(g: &Groups) -> Vec<Vec<String>> {
        g.iter()
            .map(|g| g.iter().map(|i| i.label.clone()).collect())
            .collect()
    }

    const ALL: Offer = Offer {
        likes: true,
        save_albums: true,
    };
    const NONE: Offer = Offer {
        likes: false,
        save_albums: false,
    };

    fn open_all(_: &EntityRef) -> bool {
        true
    }

    fn open_none(_: &EntityRef) -> bool {
        false
    }

    #[test]
    fn a_track_row_offers_play_and_queue_then_what_the_provider_can_do() {
        let a = r("p:artist:1", "Ann");
        let al = r("p:album:1", "B");
        let t = track(vec![a.clone()], Some(al));
        // Likes writable and explore: the whole menu.
        assert_eq!(
            labels(&track_menu(&t, Some(false), ALL, &open_all)),
            [
                vec!["Play", "Add to queue"],
                vec!["Add to Liked"],
                vec!["Go to artist", "Go to album"]
            ]
        );
        // A liked track offers its removal.
        assert_eq!(
            labels(&track_menu(&t, Some(true), ALL, &open_all))[1],
            ["Remove from Liked"]
        );
        // An unknown state is offered as Add (the heart's flip makes unknown liked).
        assert_eq!(
            labels(&track_menu(&t, None, ALL, &open_all))[1],
            ["Add to Liked"]
        );
        // No likes (none or read-only): the group is left out, not shown disabled.
        assert_eq!(
            labels(&track_menu(&t, Some(false), NONE, &open_all)),
            [
                vec!["Play", "Add to queue"],
                vec!["Go to artist", "Go to album"]
            ]
        );
        // No explore: no go-to entries.
        assert_eq!(
            labels(&track_menu(&t, Some(false), ALL, &open_none)),
            [vec!["Play", "Add to queue"], vec!["Add to Liked"]]
        );
        // Nothing to offer beyond the basics.
        assert_eq!(
            labels(&track_menu(&t, None, NONE, &open_none)),
            [vec!["Play", "Add to queue"]]
        );
    }

    #[test]
    fn go_to_names_each_artist_when_there_is_more_than_one_and_stops_at_three() {
        let refs = |n: usize| -> Vec<EntityRef> {
            (0..n)
                .map(|i| r(&format!("p:artist:{i}"), &format!("Ann{i}")))
                .collect()
        };
        let go = |n: usize, album: Option<EntityRef>| {
            let t = track(refs(n), album);
            labels(&current_menu(&t, None, NONE, &open_all))
        };
        assert!(go(0, None).is_empty(), "no refs: no go-to group at all");
        assert_eq!(go(1, None), [vec!["Go to artist"]]);
        assert_eq!(go(2, None), [vec!["Go to Ann0", "Go to Ann1"]]);
        assert_eq!(
            go(5, None),
            [vec!["Go to Ann0", "Go to Ann1", "Go to Ann2"]],
            "at most three artists"
        );
        // The album entry follows the artists; a missing album ref leaves it out.
        assert_eq!(
            go(3, Some(r("p:album:1", "B"))),
            [vec![
                "Go to Ann0",
                "Go to Ann1",
                "Go to Ann2",
                "Go to album"
            ]]
        );
        assert_eq!(
            go(1, Some(r("p:album:1", "B"))),
            [vec!["Go to artist", "Go to album"]]
        );
        // Only refs the app can open count: one open ref of three is "Go to artist".
        let t = track(refs(3), None);
        let only_second = |x: &EntityRef| x.uri == "p:artist:1";
        assert_eq!(
            labels(&current_menu(&t, None, NONE, &only_second)),
            [vec!["Go to artist"]]
        );
    }

    #[test]
    fn the_media_menu_is_the_like_and_go_to_groups_alone() {
        let t = track(vec![r("p:artist:1", "Ann")], Some(r("p:album:1", "B")));
        assert_eq!(
            labels(&current_menu(&t, Some(true), ALL, &open_all)),
            [
                vec!["Remove from Liked"],
                vec!["Go to artist", "Go to album"]
            ]
        );
        assert!(current_menu(&t, None, NONE, &open_none).is_empty());
    }

    #[test]
    fn a_card_offers_play_and_open_and_for_an_album_save_and_go_to_artist() {
        let a = r("p:artist:1", "Ann");
        let alb = Card::Album(album(vec![a], "p:album:9"));
        assert_eq!(
            labels(&card_menu(&alb, Some(false), ALL, &open_all)),
            [
                vec!["Play", "Open"],
                vec!["Save to library"],
                vec!["Go to artist"]
            ]
        );
        assert_eq!(
            labels(&card_menu(&alb, Some(true), ALL, &open_all))[1],
            ["Remove from library"]
        );
        // The provider cannot save albums (or likes are read-only): no save entry.
        assert_eq!(
            labels(&card_menu(&alb, Some(false), NONE, &open_all)),
            [vec!["Play", "Open"], vec!["Go to artist"]]
        );
        // An album without a uri cannot be saved.
        let nouri = Card::Album(album(vec![], ""));
        assert_eq!(
            labels(&card_menu(&nouri, None, ALL, &open_all)),
            [vec!["Play", "Open"]]
        );
        // A playlist or Liked songs card: Play and Open only.
        assert_eq!(
            labels(&card_menu(&Card::Route, None, ALL, &open_all)),
            [vec!["Play", "Open"]]
        );
    }

    #[test]
    fn a_picked_entry_maps_to_one_action() {
        let t = track(vec![], None);
        assert_eq!(resolve(&Entry::Play, false), Do::PlayRow);
        assert_eq!(resolve(&Entry::Play, true), Do::Route { play: true });
        assert_eq!(resolve(&Entry::Open, true), Do::Route { play: false });
        let queued = resolve(&Entry::Queue(t.clone()), false);
        assert_eq!(queued, Do::Enqueue(t.clone()));
        assert!(
            matches!(queued.action(), Some(PlayerAction::Enqueue(v)) if v == vec![t.clone()]),
            "Add to queue sends Enqueue with the one track"
        );
        assert!(resolve(&Entry::Open, true).action().is_none());
        let like = Entry::Like {
            uri: "p:track:1".into(),
            liked: false,
        };
        assert_eq!(resolve(&like, false), Do::Like("p:track:1".into()));
        let save = Entry::Save {
            uri: "p:album:9".into(),
            saved: true,
        };
        assert_eq!(resolve(&save, true), Do::Save("p:album:9".into()));
        let go = r("p:artist:1", "Ann");
        assert_eq!(resolve(&Entry::Go(go.clone()), false), Do::Go(go));
    }

    #[test]
    fn rows_put_a_separator_between_groups_and_index_the_items() {
        let t = track(vec![r("p:artist:1", "Ann")], None);
        let groups = track_menu(&t, None, ALL, &open_all);
        let texts: Vec<String> = flat(&groups).iter().map(|i| i.label.clone()).collect();
        let (rows, at) = rows(&groups, &texts);
        // Play, Add to queue | Add to Liked | Go to artist
        assert_eq!(rows.len(), 6);
        assert_eq!(
            at,
            [Some(0), Some(1), None, Some(2), None, Some(3)],
            "separators have no item"
        );
        assert!(matches!(rows[2], MenuRow::Separator));
    }
}
