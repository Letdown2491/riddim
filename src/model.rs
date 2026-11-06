use gpui_kit::SharedString;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Spotify,
    Tidal,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spotify => "spotify",
            Self::Tidal => "tidal",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "spotify" => Some(Self::Spotify),
            "tidal" => Some(Self::Tidal),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ArtistRef {
    pub name: SharedString,
    pub source_id: Option<String>,
    pub spotify_uri: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct AlbumRef {
    pub name: SharedString,
    pub source_id: Option<String>,
    pub spotify_uri: Option<String>,
    pub artwork_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Track {
    pub provider: Provider,
    pub source_id: String,
    pub spotify_uri: Option<String>,
    pub isrc: Option<String>,
    pub title: SharedString,
    pub artist: SharedString,
    #[serde(default)]
    pub artists: Vec<ArtistRef>,
    pub album: SharedString,
    #[serde(default)]
    pub album_ref: Option<AlbumRef>,
    pub duration_ms: u32,
    pub artwork_url: Option<String>,
    /// Podcast episodes ride the same pipeline as music: the kind only
    /// changes how rows present themselves and which page they open.
    #[serde(default)]
    pub kind: MediaKind,
    #[serde(default)]
    pub release_date: Option<String>,
}

/// What a playable is. Episodes live in the same queue, history, and player
/// as music, so the difference is presentation-level, not pipeline-level.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    #[default]
    Music,
    Episode,
}

impl MediaKind {
    pub fn is_episode(self) -> bool {
        matches!(self, Self::Episode)
    }
}

/// A podcast show. Its episodes are [`Track`]s with [`MediaKind::Episode`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Show {
    pub provider: Provider,
    pub source_id: String,
    pub spotify_uri: Option<String>,
    pub name: SharedString,
    pub publisher: SharedString,
    pub description: SharedString,
    pub artwork_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Artist {
    pub provider: Provider,
    pub source_id: String,
    pub spotify_uri: Option<String>,
    pub name: SharedString,
    pub artwork_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Album {
    pub provider: Provider,
    pub source_id: String,
    pub spotify_uri: Option<String>,
    pub name: SharedString,
    pub artists: Vec<ArtistRef>,
    pub release_date: Option<String>,
    pub artwork_url: Option<String>,
    pub track_count: Option<u32>,
}

impl Track {
    pub fn is_displayable(&self) -> bool {
        !self.title.trim().is_empty() && !self.artist.trim().is_empty() && self.duration_ms > 0
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Playlist {
    pub provider: Provider,
    pub source_id: String,
    pub name: SharedString,
    /// The playlist's description, when the API handed one over. The cheap
    /// library walk gets none; the full playlist fetched for the details
    /// editor does. Cached-library JSON written before the field existed
    /// parses as `None`.
    #[serde(default)]
    pub description: Option<String>,
    pub owner: SharedString,
    /// The owner's Spotify user id, when the API hands it over. The
    /// display name is not identifying; this is what answers "can the
    /// signed-in user edit this playlist". Cached-library JSON written
    /// before the field existed parses as `None`.
    #[serde(default)]
    pub owner_id: Option<String>,
    pub track_count: u32,
    pub artwork_url: Option<String>,
}

/// What a cheap reload compares before committing to a full walk: the first
/// pages and Spotify's totals for both collections. The totals catch
/// removals past the first page; the heads catch additions and renames; the
/// snapshot ids catch edits inside a playlist, which move neither list.
/// Persisted beside the cache so the first probe after launch can answer too.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LibraryFingerprint {
    pub liked_head: Vec<String>,
    pub liked_total: u32,
    pub playlist_head: Vec<(String, String, String)>,
    pub playlist_total: u32,
}

/// The library as it was last persisted, painted before Spotify answers.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CachedLibrary {
    pub liked_tracks: Vec<Track>,
    pub playlists: Vec<Playlist>,
    pub fingerprint: Option<LibraryFingerprint>,
}

impl CachedLibrary {
    pub fn is_empty(&self) -> bool {
        self.liked_tracks.is_empty() && self.playlists.is_empty()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UserProfile {
    pub display_name: SharedString,
    /// The signed-in user's Spotify id, matched against `Playlist::
    /// owner_id` to decide which playlists riddim may edit. As with the
    /// playlist cache, older persisted profiles parse as `None`.
    #[serde(default)]
    pub user_id: Option<String>,
    pub artwork_url: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueueItem {
    pub id: i64,
    pub track: Track,
}

#[cfg(test)]
mod tests {
    use super::{MediaKind, Playlist, Track, UserProfile};

    #[test]
    fn persisted_tracks_without_artist_references_still_load() {
        let track: Track = serde_json::from_str(
            r#"{
                "provider":"spotify",
                "source_id":"track",
                "spotify_uri":"spotify:track:track",
                "isrc":null,
                "title":"Title",
                "artist":"Artist",
                "album":"Album",
                "duration_ms":1000,
                "artwork_url":null
            }"#,
        )
        .unwrap();

        assert!(track.artists.is_empty());
        assert!(track.album_ref.is_none());
        assert_eq!(track.kind, MediaKind::Music);
        assert!(track.release_date.is_none());
    }

    #[test]
    fn cached_playlists_from_before_owner_ids_still_load() {
        let playlist: Playlist = serde_json::from_str(
            r#"{
                "provider":"spotify",
                "source_id":"list",
                "name":"Road",
                "owner":"me",
                "track_count":3,
                "artwork_url":null
            }"#,
        )
        .unwrap();

        assert_eq!(playlist.owner_id, None);
        assert_eq!(playlist.description, None);
        // And a fresh playlist round-trips the id through the cache JSON.
        let owned = Playlist {
            owner_id: Some("user-1".to_owned()),
            ..playlist
        };
        let json = serde_json::to_string(&owned).unwrap();
        assert_eq!(serde_json::from_str::<Playlist>(&json).unwrap(), owned);
    }

    #[test]
    fn persisted_profiles_from_before_user_ids_still_load() {
        let profile: UserProfile =
            serde_json::from_str(r#"{ "display_name": "me", "artwork_url": null }"#).unwrap();

        assert_eq!(profile.user_id, None);
        assert_eq!(profile.display_name, "me");
    }
}
