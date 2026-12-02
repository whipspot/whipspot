//! The Spotify library cache (D1, D3 and D8 of liked-cache): the user's library lists kept on
//! disk under `<cache_dir>/spotify-library/`, per account, so a start shows them without a
//! request. Deleting the folder is always safe.

// Used from step 3 of liked-cache on (the serving and syncing rules).
#[allow(dead_code)]
pub(crate) mod store;
