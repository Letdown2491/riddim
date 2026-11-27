use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use futures::TryStreamExt;
use gpui_kit::SharedString;
use rspotify::{
    AuthCodePkceSpotify, Config, Credentials, OAuth, Token,
    model::{
        AlbumId, AlbumType, ArtistId, FullAlbum, FullArtist, FullPlaylist, FullShow, FullTrack, Id,
        Image, LibraryId, Market, Page, PlayableId, PlayableItem, PlaylistId, SavedTrack,
        SearchResult, SearchType, ShowId, SimplifiedAlbum, SimplifiedArtist, SimplifiedEpisode,
        SimplifiedPlaylist, SimplifiedShow, SimplifiedTrack, TrackId,
    },
    prelude::{BaseClient, OAuthClient},
    scopes,
};
use tokio::{
    net::TcpListener,
    time::{Duration, timeout},
};

use crate::{
    credential_worker, credentials,
    model::{
        Album, AlbumRef, Artist, ArtistRef, MediaKind, Playlist, Provider, Show, Track, UserProfile,
    },
    oauth_callback::receive_callback,
    oauth_page::{AuthorizationFailure, failure_page, success_page},
};

const REDIRECT_URI: &str = "http://127.0.0.1:8888/callback";
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Spotify's page-size ceiling, used for the head probes.
const HEAD_PAGE_SIZE: u32 = 50;
/// How many single-track lookups overlap: enough to fit a 30-track radio
/// seed inside its timeout, small enough not to burst the rate limit.
const RESOLVE_CONCURRENCY: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientIdSource {
    Environment,
    Saved,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpotifyConfiguration {
    pub client_id: String,
    pub source: ClientIdSource,
}

pub fn resolve_configuration(
    environment_client_id: Option<&str>,
    saved_client_id: Option<&str>,
) -> Option<SpotifyConfiguration> {
    environment_client_id
        .and_then(normalized_client_id)
        .map(|client_id| SpotifyConfiguration {
            client_id,
            source: ClientIdSource::Environment,
        })
        .or_else(|| {
            saved_client_id
                .and_then(normalized_client_id)
                .map(|client_id| SpotifyConfiguration {
                    client_id,
                    source: ClientIdSource::Saved,
                })
        })
}

pub fn valid_client_id(client_id: &str) -> bool {
    let client_id = client_id.trim();
    client_id.len() == 32 && client_id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// What a failed Spotify request means for the caller, recovered from the
/// error chain before it is flattened into text. rspotify has no rate-limit
/// handling of its own; the 429 status and its Retry-After header only
/// survive inside `HttpError::StatusCode`, so this is the one place that
/// reads them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    /// The app exceeded Spotify's rolling rate-limit window. Retry no
    /// earlier than `retry_after` when Spotify sent one.
    RateLimited { retry_after: Option<Duration> },
    /// The token is missing, rejected, or expired beyond refresh: only a new
    /// sign-in can help.
    AuthExpired,
    /// Network trouble or a Spotify-side failure, worth retrying later.
    Transient,
    /// Everything else: bad request, parse failure, programmer error.
    Other,
}

/// The client has no token at all: the listener has to sign in.
#[derive(Debug)]
pub struct NotAuthorized;

impl std::fmt::Display for NotAuthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Spotify is not authorized")
    }
}

impl std::error::Error for NotAuthorized {}

/// A request was refused locally because the rate-limit gate is open: an
/// earlier request got a 429 and its cooldown has not passed yet.
#[derive(Debug)]
pub struct RateLimitActive {
    pub retry_after: Duration,
}

impl std::fmt::Display for RateLimitActive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Spotify is rate limiting requests; retry in {}s",
            self.retry_after.as_secs().max(1)
        )
    }
}

impl std::error::Error for RateLimitActive {}

/// Fallback cooldown growth per consecutive 429 without a Retry-After
/// answer, and its cap.
const RATE_LIMIT_FALLBACK_BASE: Duration = Duration::from_secs(2);
const RATE_LIMIT_FALLBACK_MAX: Duration = Duration::from_secs(60);
/// Random extra hold-off so clients do not retry in lockstep.
const RATE_LIMIT_MAX_JITTER_MS: u64 = 750;

/// Cooldown shared by every Web API request. A 429 opens it for Spotify's
/// Retry-After answer (or an escalating fallback); while open, every request
/// fails fast with [`RateLimitActive`] instead of going to the network.
#[derive(Default)]
struct RateLimitGate {
    state: std::sync::Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    open_until: Option<std::time::Instant>,
    strikes: u32,
}

impl RateLimitGate {
    fn check(&self) -> Result<()> {
        self.check_at(std::time::Instant::now())
    }

    fn check_at(&self, now: std::time::Instant) -> Result<()> {
        let state = self.state.lock().expect("rate-limit gate lock");
        match state.open_until {
            Some(until) if until > now => Err(RateLimitActive {
                retry_after: until - now,
            }
            .into()),
            _ => Ok(()),
        }
    }

    fn trip(&self, retry_after: Option<Duration>) {
        self.trip_at(retry_after, std::time::Instant::now(), jitter());
    }

    fn trip_at(&self, retry_after: Option<Duration>, now: std::time::Instant, jitter: Duration) {
        let mut state = self.state.lock().expect("rate-limit gate lock");
        state.strikes = state.strikes.saturating_add(1);
        let wait = retry_after.unwrap_or_else(|| fallback_cooldown(state.strikes));
        state.open_until = Some(now + wait + jitter);
    }

    fn reset(&self) {
        self.reset_at(std::time::Instant::now());
    }

    fn reset_at(&self, now: std::time::Instant) {
        let mut state = self.state.lock().expect("rate-limit gate lock");
        // A success that was already in flight when a concurrent 429 opened
        // the cooldown must not clear it, or the strikes it earned.
        let cooling = state.open_until.is_some_and(|until| until > now);
        if !cooling {
            *state = GateState::default();
        }
    }
}

fn fallback_cooldown(strikes: u32) -> Duration {
    let exponent = strikes.saturating_sub(1).min(5);
    (RATE_LIMIT_FALLBACK_BASE * 2u32.pow(exponent)).min(RATE_LIMIT_FALLBACK_MAX)
}

fn jitter() -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64;
    Duration::from_millis(nanos % (RATE_LIMIT_MAX_JITTER_MS + 1))
}

pub fn classify_error(error: &anyhow::Error) -> ErrorKind {
    for cause in error.chain() {
        if let Some(client_error) = cause.downcast_ref::<rspotify::ClientError>() {
            return classify_client_error(client_error);
        }
        if let Some(cooldown) = cause.downcast_ref::<RateLimitActive>() {
            return ErrorKind::RateLimited {
                retry_after: Some(cooldown.retry_after),
            };
        }
        if cause.downcast_ref::<NotAuthorized>().is_some() {
            return ErrorKind::AuthExpired;
        }
        if cause
            .downcast_ref::<tokio::time::error::Elapsed>()
            .is_some()
        {
            return ErrorKind::Transient;
        }
    }
    ErrorKind::Other
}

fn classify_client_error(error: &rspotify::ClientError) -> ErrorKind {
    use rspotify::http::HttpError;
    match error {
        rspotify::ClientError::InvalidToken => ErrorKind::AuthExpired,
        rspotify::ClientError::Io(_) => ErrorKind::Transient,
        rspotify::ClientError::Http(http) => match http.as_ref() {
            HttpError::Client(_) => ErrorKind::Transient,
            HttpError::StatusCode(response) => match response.status().as_u16() {
                429 => ErrorKind::RateLimited {
                    retry_after: response
                        .headers()
                        .get("retry-after")
                        .and_then(|value| value.to_str().ok())
                        .and_then(|seconds| seconds.parse().ok())
                        .map(Duration::from_secs),
                },
                401 => ErrorKind::AuthExpired,
                500..=599 => ErrorKind::Transient,
                _ => ErrorKind::Other,
            },
        },
        _ => ErrorKind::Other,
    }
}

/// The HTTP status of a failed Web API request, when one is in the chain.
fn status_of(error: &anyhow::Error) -> Option<u16> {
    for cause in error.chain() {
        if let Some(client_error) = cause.downcast_ref::<rspotify::ClientError>()
            && let rspotify::ClientError::Http(http) = client_error
            && let rspotify::http::HttpError::StatusCode(response) = http.as_ref()
        {
            return Some(response.status().as_u16());
        }
    }
    None
}

/// Whether a failed write's status and body mean the token predates the
/// write scopes: Spotify answers 403 with "Insufficient client scope" in
/// the body. The fix is one browser re-approval, not a retry, so this
/// gets a message a user can act on.
fn is_scope_error(status: u16, body: &str) -> bool {
    if status != 403 {
        return false;
    }
    let body = body.to_lowercase();
    body.contains("insufficient") && body.contains("scope")
}

const SCOPE_ERROR_MESSAGE: &str = "Spotify needs a one-time re-approval for likes and \
     playlist edits: sign out and back in from Settings to grant it";

/// Maps a failed write request to an error whose message a user can act
/// on. The 403 body is only readable here, while rspotify still holds the
/// response — once the error is an anyhow string, the distinction is lost.
/// Everything else passes through as itself: `gated` classifies by
/// downcasting, so a 429 from a write must still arrive as a `ClientError`.
/// Maps a failed write request to an error whose message a user can act
/// on. The 403 body is only readable here, while rspotify still holds the
/// response — once the error is an anyhow string, the distinction is lost.
/// Non-403 errors pass through untouched: `gated` classifies them by
/// downcasting, so a 429 from a write must still arrive as a `ClientError`.
async fn write_error(error: rspotify::ClientError) -> anyhow::Error {
    let scope_candidate = matches!(
        &error,
        rspotify::ClientError::Http(http)
            if matches!(
                http.as_ref(),
                rspotify::http::HttpError::StatusCode(response)
                    if response.status().as_u16() == 403
            )
    );
    if !scope_candidate {
        return error.into();
    }
    match error {
        rspotify::ClientError::Http(http) => match *http {
            rspotify::http::HttpError::StatusCode(response) => {
                let body = response.text().await.unwrap_or_default();
                if is_scope_error(403, &body) {
                    anyhow!(SCOPE_ERROR_MESSAGE)
                } else {
                    // A non-scope 403 — e.g. editing someone else's
                    // playlist. The classifiers mark any 403 as Other
                    // either way; only the wording differs.
                    anyhow!("Spotify rejected the edit: status code 403")
                }
            }
            other => anyhow::Error::new(other),
        },
        other => other.into(),
    }
}

fn convert_saved_track(saved: SavedTrack) -> Result<Option<Track>> {
    if saved.track.is_local || saved.track.id.is_none() {
        return Ok(None);
    }
    convert_track(saved.track).map(|track| track.is_displayable().then_some(track))
}

fn normalized_client_id(client_id: &str) -> Option<String> {
    let client_id = client_id.trim();
    (!client_id.is_empty()).then(|| client_id.to_owned())
}

/// A fresh CSRF nonce for one authorization attempt, carried in the OAuth
/// `state` parameter: 32 random bytes from the OS entropy pool, URL-safe
/// base64 so the browser round-trips them unchanged.
fn authorization_nonce() -> Result<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).context("the OS entropy source is unavailable")?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

#[derive(Clone)]
pub struct Spotify {
    client: AuthCodePkceSpotify,
    /// The scopes this build asks for, so a token granted by an older
    /// consent screen can be diffed against what the app needs now.
    requested_scopes: Vec<String>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
    gate: Arc<RateLimitGate>,
}

impl Spotify {
    pub async fn from_client_id(client_id: &str, load_saved_token: bool) -> Result<Self> {
        let credentials = Credentials::new_pkce(client_id);
        let oauth = OAuth {
            redirect_uri: REDIRECT_URI.to_owned(),
            scopes: scopes!(
                "streaming",
                "user-library-read",
                // The modify scopes cover writes to playlists the user
                // already had before riddim asked for edits: which of the
                // two a request needs depends on the playlist's own
                // public/private state, so both are granted up front.
                // user-library-modify is where Spotify folded playlist
                // follow/unfollow (the dedicated endpoints are deprecated).
                "user-library-modify",
                "playlist-read-private",
                "playlist-read-collaborative",
                "playlist-modify-private",
                "playlist-modify-public",
                "user-read-private"
            ),
            ..Default::default()
        };
        let config = Config {
            token_refreshing: false,
            ..Default::default()
        };
        let requested_scopes: Vec<String> = oauth.scopes.iter().cloned().collect();
        let client = AuthCodePkceSpotify::with_config(credentials, oauth, config);
        let saved_token = if load_saved_token {
            credential_worker::run(TokenVault::load).await?
        } else {
            None
        };
        if let Some(token) = saved_token {
            *client
                .token
                .lock()
                .await
                .map_err(|_| anyhow!("could not lock Spotify token state"))? = Some(token);
        }
        Ok(Self {
            client,
            requested_scopes,
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            gate: Arc::new(RateLimitGate::default()),
        })
    }

    /// The scopes this build asks for that the current token was not
    /// granted. A token keeps the scope set of the consent screen that
    /// produced it across every refresh — Spotify never broadens on
    /// refresh — so features added later fail their writes with
    /// "Insufficient client scope" until one browser re-approval. Empty
    /// when the token covers everything, or when there is no token yet
    /// (an unauthorized account is a different state, handled upstream).
    pub async fn missing_scopes(&self) -> Result<Vec<String>> {
        let guard = self
            .client
            .token
            .lock()
            .await
            .map_err(|_| anyhow!("could not lock Spotify token state"))?;
        let Some(token) = guard.as_ref() else {
            return Ok(Vec::new());
        };
        let mut missing: Vec<String> = self
            .requested_scopes
            .iter()
            .filter(|scope| !token.scopes.contains(scope.as_str()))
            .cloned()
            .collect();
        missing.sort();
        Ok(missing)
    }

    pub async fn is_authorized(&self) -> Result<bool> {
        Ok(self
            .client
            .token
            .lock()
            .await
            .map_err(|_| anyhow!("could not lock Spotify token state"))?
            .is_some())
    }

    pub async fn logout(&self) -> Result<()> {
        let _refresh_guard = self.refresh_lock.lock().await;
        *self
            .client
            .token
            .lock()
            .await
            .map_err(|_| anyhow!("could not lock Spotify token state"))? = None;
        credential_worker::run(TokenVault::delete).await
    }

    pub async fn authorize(&mut self) -> Result<()> {
        if self.is_authorized().await? {
            return Ok(());
        }
        let listener = TcpListener::bind("127.0.0.1:8888")
            .await
            .context("could not listen for the Spotify authorization callback")?;
        // A nonce per attempt, not per client: rspotify only compares the
        // callback's `state` against the stored value, so reusing one nonce
        // across attempts would let a copied sign-in URL complete a later
        // login.
        let state = authorization_nonce()?;
        self.client.oauth.state = state.clone();
        let authorize_url = self.client.get_authorize_url(None)?;
        tokio::task::spawn_blocking(move || open::that(authorize_url))
            .await
            .context("browser task failed")?
            .context("could not open the Spotify authorization page")?;

        let mut callback = receive_callback(&listener, "/callback")
            .await
            .context("could not receive the Spotify authorization callback")?;
        let returned_state = callback
            .url()
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.into_owned());
        // Every exit answers the browser, so it shows an explanation instead
        // of a dropped connection.
        if returned_state.as_deref() != Some(state.as_str()) {
            let _ = callback
                .respond_html(&failure_page(AuthorizationFailure::StaleLink))
                .await;
            bail!("Spotify returned a mismatched authorization state; start the sign-in again");
        }
        let Some(code) = self.client.parse_response_code(callback.url().as_str()) else {
            let _ = callback
                .respond_html(&failure_page(AuthorizationFailure::Declined))
                .await;
            bail!("Spotify did not return an authorization code");
        };
        if let Err(error) = self.exchange_and_store(&code).await {
            let _ = callback
                .respond_html(&failure_page(AuthorizationFailure::ExchangeFailed))
                .await;
            return Err(error);
        }
        callback.respond_html(&success_page()).await?;
        Ok(())
    }

    /// Trades the authorization code for a token and stores it.
    async fn exchange_and_store(&self, code: &str) -> Result<()> {
        timeout(TOKEN_REQUEST_TIMEOUT, self.client.request_token(code))
            .await
            .context("Spotify token request timed out")??;
        let token = self
            .client
            .token
            .lock()
            .await
            .map_err(|_| anyhow!("could not lock Spotify token state"))?
            .clone()
            .context("Spotify did not return an access token")?;
        credential_worker::run(move || TokenVault::save(&token)).await
    }

    pub async fn search_tracks(&self, query: &str) -> Result<Vec<Track>> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        self.gated(async {
            let result = self
                .client
                .search(query, SearchType::Track, None, None, Some(10), None)
                .await?;
            match result {
                SearchResult::Tracks(page) => page
                    .items
                    .into_iter()
                    .filter(|track| !track.is_local && track.id.is_some())
                    .map(convert_track)
                    .filter(|track| track.as_ref().is_ok_and(Track::is_displayable))
                    .collect::<Result<Vec<_>>>(),
                _ => bail!("Spotify returned an unexpected search result"),
            }
        })
        .await
    }

    pub async fn search_playlists(&self, query: &str) -> Result<Vec<Playlist>> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        self.gated(async {
            let result = self
                .client
                .search(query, SearchType::Playlist, None, None, Some(10), None)
                .await?;
            match result {
                SearchResult::Playlists(page) => {
                    Ok(page.items.into_iter().map(convert_playlist).collect())
                }
                _ => bail!("Spotify returned an unexpected playlist search result"),
            }
        })
        .await
    }

    pub async fn search_artists(&self, query: &str) -> Result<Vec<Artist>> {
        match self.search(query, SearchType::Artist, None).await? {
            Some(SearchResult::Artists(page)) => {
                Ok(page.items.into_iter().map(convert_artist).collect())
            }
            Some(_) => bail!("Spotify returned an unexpected artist search result"),
            None => Ok(Vec::new()),
        }
    }

    pub async fn search_albums(&self, query: &str) -> Result<Vec<Album>> {
        match self.search(query, SearchType::Album, None).await? {
            Some(SearchResult::Albums(page)) => Ok(page
                .items
                .into_iter()
                .filter_map(convert_simplified_album)
                .collect()),
            Some(_) => bail!("Spotify returned an unexpected album search result"),
            None => Ok(Vec::new()),
        }
    }

    /// Podcasts are licensed per country, so the search runs in the
    /// account's market.
    pub async fn search_shows(&self, query: &str) -> Result<Vec<Show>> {
        match self
            .search(query, SearchType::Show, Some(Market::FromToken))
            .await?
        {
            Some(SearchResult::Shows(page)) => Ok(page
                .items
                .into_iter()
                .filter_map(convert_simplified_show)
                .collect()),
            Some(_) => bail!("Spotify returned an unexpected podcast search result"),
            None => Ok(Vec::new()),
        }
    }

    /// One page of search results, or `None` for a blank query.
    async fn search(
        &self,
        query: &str,
        kind: SearchType,
        market: Option<Market>,
    ) -> Result<Option<SearchResult>> {
        if query.trim().is_empty() {
            return Ok(None);
        }
        self.gated(async {
            Ok(Some(
                self.client
                    .search(query, kind, market, None, Some(10), None)
                    .await?,
            ))
        })
        .await
    }

    pub async fn liked_tracks(&self) -> Result<Vec<Track>> {
        self.gated(async {
            self.client
                .current_user_saved_tracks(None)
                .map_err(anyhow::Error::from)
                .and_then(|saved| async move { convert_saved_track(saved) })
                .try_filter_map(|track| async move { Ok(track) })
                .try_collect()
                .await
        })
        .await
    }

    /// First page of the liked collection plus Spotify's total, for change
    /// detection before committing to a full walk.
    pub async fn liked_tracks_head(&self) -> Result<(Vec<Track>, u32)> {
        self.gated(async {
            let page = self
                .client
                .current_user_saved_tracks_manual(None, Some(HEAD_PAGE_SIZE), Some(0))
                .await?;
            let total = page.total;
            let tracks = page
                .items
                .into_iter()
                .filter_map(|saved| convert_saved_track(saved).transpose())
                .collect::<Result<Vec<_>>>()?;
            Ok((tracks, total))
        })
        .await
    }

    pub async fn profile(&self) -> Result<UserProfile> {
        self.gated(async {
            let profile = self.client.current_user().await?;
            Ok(UserProfile {
                display_name: profile
                    .display_name
                    .unwrap_or_else(|| profile.id.id().to_owned())
                    .into(),
                user_id: Some(profile.id.id().to_owned()),
                artwork_url: profile
                    .images
                    .and_then(|images| images.into_iter().next())
                    .map(|image| image.url),
            })
        })
        .await
    }

    pub async fn playlists(&self) -> Result<Vec<Playlist>> {
        self.gated(async {
            self.client
                .current_user_playlists()
                .map_err(anyhow::Error::from)
                .map_ok(convert_playlist)
                .try_collect()
                .await
        })
        .await
    }

    /// First page of the playlist list plus Spotify's total, for change
    /// detection before committing to a full walk. Each playlist comes with
    /// its snapshot_id, which Spotify changes on every playlist edit, so
    /// in-playlist changes are visible without fetching any tracks.
    pub async fn playlists_head(&self) -> Result<(Vec<(Playlist, String)>, u32)> {
        self.gated(async {
            let page = self
                .client
                .current_user_playlists_manual(Some(HEAD_PAGE_SIZE), Some(0))
                .await?;
            let total = page.total;
            let playlists = page
                .items
                .into_iter()
                .map(|playlist| {
                    let snapshot = playlist.snapshot_id.clone();
                    (convert_playlist(playlist), snapshot)
                })
                .collect();
            Ok((playlists, total))
        })
        .await
    }

    pub async fn playlist_tracks(&self, source_id: &str) -> Result<Vec<Track>> {
        let playlist_id = PlaylistId::from_id(source_id)?;
        self.gated(async {
            let items = self
                .client
                .playlist_items(playlist_id, None, None)
                .map_err(|error| {
                    let error = anyhow::Error::from(error);
                    if status_of(&error) == Some(403) {
                        error.context(
                            "Spotify only lets Development Mode apps read playlists you own \
                             or collaborate on; use Play to hand the playlist to the player",
                        )
                    } else {
                        error
                    }
                });
            items
                .and_then(|item| async move {
                    if item.is_local {
                        return Ok(None);
                    }
                    match item.item {
                        Some(PlayableItem::Track(track)) if track.id.is_some() => {
                            let track = convert_track(track)?;
                            Ok(track.is_displayable().then_some(track))
                        }
                        _ => Ok(None),
                    }
                })
                .try_filter_map(|track| async move { Ok(track) })
                .try_collect()
                .await
        })
        .await
    }

    pub async fn artist(&self, source_id: &str) -> Result<(Artist, Vec<Track>, Vec<Album>)> {
        self.gated(self.artist_request(source_id)).await
    }

    /// The playlist as its full payload describes it — name, description
    /// and artwork — for the details editor, which must save the
    /// description back unchanged if the listener only renamed.
    pub async fn playlist_details(&self, source_id: &str) -> Result<Playlist> {
        let playlist_id = PlaylistId::from_id(source_id)?;
        self.gated(async {
            match self.client.playlist(playlist_id, None, None).await {
                Ok(full) => Ok(convert_full_playlist(full)),
                Err(error) => Err(write_error(error).await),
            }
        })
        .await
    }

    /// Creates a playlist for the signed-in user. Private by default:
    /// riddim manages a personal library, and private is the safe default
    /// (Spotify's own client now does the same). Exposing one stays a
    /// Spotify-app edit for now.
    pub async fn create_playlist(&self, name: &str, description: Option<&str>) -> Result<Playlist> {
        self.gated(async {
            let user = match self.client.current_user().await {
                Ok(user) => user,
                Err(error) => return Err(write_error(error).await),
            };
            match self
                .client
                .user_playlist_create(user.id, name, Some(false), None, description)
                .await
            {
                Ok(full) => Ok(convert_full_playlist(full)),
                Err(error) => Err(write_error(error).await),
            }
        })
        .await
    }

    /// Saves or unsaves a track in the user's Liked Songs (me/tracks).
    pub async fn set_track_liked(&self, uri: &str, liked: bool) -> Result<()> {
        let track_id = TrackId::from_uri(uri)?;
        self.gated(async move {
            let item = [LibraryId::Track(track_id)];
            let result = if liked {
                self.client.library_add(item).await
            } else {
                self.client.library_remove(item).await
            };
            match result {
                Ok(()) => Ok(()),
                Err(error) => Err(write_error(error).await),
            }
        })
        .await
    }

    /// Appends tracks to the end of a playlist. Spotify caps a single add
    /// at 100 URIs, so a larger request chunks into calls (a fresh 429
    /// between chunks trips the same gate as any other request).
    pub async fn playlist_add_tracks(&self, source_id: &str, uris: &[String]) -> Result<()> {
        let playlist_id = PlaylistId::from_id(source_id)?;
        let mut playable = Vec::new();
        for uri in uris {
            playable.push(PlayableId::Track(TrackId::from_uri(uri)?));
        }
        self.gated(async move {
            for chunk in playable.chunks(100) {
                match self
                    .client
                    .playlist_add_items(playlist_id.as_ref(), chunk.to_vec(), None)
                    .await
                {
                    Ok(_) => {}
                    Err(error) => return Err(write_error(error).await),
                }
            }
            Ok(())
        })
        .await
    }

    /// Removes every occurrence of a track. The uri-keyed removal, not a
    /// positions-keyed one: positions go stale the moment anything else
    /// edits the playlist, and a stale position fails the whole call.
    pub async fn playlist_remove_track(&self, source_id: &str, uri: &str) -> Result<()> {
        let playlist_id = PlaylistId::from_id(source_id)?;
        let playable = PlayableId::Track(TrackId::from_uri(uri)?);
        self.gated(async move {
            match self
                .client
                .playlist_remove_all_occurrences_of_items(playlist_id, [playable], None)
                .await
            {
                Ok(_) => Ok(()),
                Err(error) => Err(write_error(error).await),
            }
        })
        .await
    }

    /// Moves one track. `range_start` is its index before the move;
    /// `insert_before` is the index it should sit at afterwards ("down"
    /// past its new neighbor is range_start + 2).
    pub async fn playlist_reorder_track(
        &self,
        source_id: &str,
        range_start: usize,
        insert_before: usize,
    ) -> Result<()> {
        let playlist_id = PlaylistId::from_id(source_id)?;
        self.gated(async move {
            match self
                .client
                .playlist_reorder_items(
                    playlist_id,
                    Some(range_start as i32),
                    Some(insert_before as i32),
                    Some(1),
                    None,
                )
                .await
            {
                Ok(_) => Ok(()),
                Err(error) => Err(write_error(error).await),
            }
        })
        .await
    }

    /// Renames a playlist and/or sets its description.
    pub async fn rename_playlist(
        &self,
        source_id: &str,
        name: &str,
        description: Option<&str>,
    ) -> Result<()> {
        let playlist_id = PlaylistId::from_id(source_id)?;
        self.gated(async move {
            match self
                .client
                .playlist_change_detail(playlist_id, Some(name), None, description, None)
                .await
            {
                Ok(_) => Ok(()),
                Err(error) => Err(write_error(error).await),
            }
        })
        .await
    }

    /// Follows or unfollows a playlist. Spotify folded the dedicated
    /// follow endpoints into the Library API (rspotify 0.16 deprecates the
    /// old methods), which takes playlist URIs like any other save.
    pub async fn set_playlist_followed(&self, source_id: &str, followed: bool) -> Result<()> {
        let playlist_id = PlaylistId::from_id(source_id)?;
        self.gated(async move {
            let followed_result = if followed {
                self.client
                    .library_add([LibraryId::Playlist(playlist_id)])
                    .await
            } else {
                self.client
                    .library_remove([LibraryId::Playlist(playlist_id)])
                    .await
            };
            match followed_result {
                Ok(()) => Ok(()),
                Err(error) => Err(write_error(error).await),
            }
        })
        .await
    }

    /// Whether the signed-in user follows a playlist, for the page
    /// header's follow toggle.
    pub async fn playlist_followed(&self, source_id: &str) -> Result<bool> {
        let playlist_id = PlaylistId::from_id(source_id)?;
        self.gated(async move {
            match self
                .client
                .library_contains([LibraryId::Playlist(playlist_id)])
                .await
            {
                Ok(followed) => Ok(followed.first().copied().unwrap_or(false)),
                Err(error) => Err(write_error(error).await),
            }
        })
        .await
    }

    async fn artist_request(&self, source_id: &str) -> Result<(Artist, Vec<Track>, Vec<Album>)> {
        let artist_id = ArtistId::from_id(source_id)?;
        let artist = self
            .client
            .artist(artist_id.as_ref())
            .await
            .context("could not load Spotify artist metadata")?;
        let albums = self
            .client
            .artist_albums_manual(
                artist_id.as_ref(),
                [AlbumType::Album, AlbumType::Single, AlbumType::Compilation],
                None,
                // Spotify Development Mode rejects artist-album limits above 10.
                Some(10),
                None,
            )
            .await
            .context("could not load Spotify artist albums")?
            .items;
        let mut artist = convert_artist(artist);
        let albums = albums
            .into_iter()
            .filter_map(convert_simplified_album)
            .collect::<Vec<_>>();
        if artist.artwork_url.is_none() {
            artist.artwork_url = albums.iter().find_map(|album| album.artwork_url.clone());
        }
        let query = format!("artist:\"{}\"", artist.name.replace('"', ""));
        let tracks = self
            .search_tracks(&query)
            .await?
            .into_iter()
            .filter(|track| {
                track
                    .artists
                    .iter()
                    .any(|candidate| candidate.source_id.as_deref() == Some(source_id))
            })
            .collect();
        Ok((artist, tracks, albums))
    }

    pub async fn album(&self, source_id: &str) -> Result<(Album, Vec<Track>)> {
        let album_id = AlbumId::from_id(source_id)?;
        self.gated(self.album_request(album_id)).await
    }

    async fn album_request(&self, album_id: AlbumId<'_>) -> Result<(Album, Vec<Track>)> {
        let album = self.client.album(album_id.as_ref(), None).await?;
        let album_model = convert_full_album(&album);
        let album_ref = album_ref_from_full(&album);
        let initial_track_count = album.tracks.items.len();
        let tracks = if initial_track_count == album.tracks.total as usize {
            album.tracks.items
        } else {
            self.client
                .album_track(album_id, None)
                .map_err(anyhow::Error::from)
                .try_collect()
                .await?
        };
        let tracks = tracks
            .into_iter()
            .map(|track| convert_simplified_track(track, album_ref.clone()))
            .filter(|track| track.as_ref().is_ok_and(Track::is_displayable))
            .collect::<Result<Vec<_>>>()?;
        Ok((album_model, tracks))
    }

    /// The listener's saved podcast shows. rspotify has no wrapper for this
    /// endpoint, so the pages come through the authenticated GET helper.
    pub async fn saved_shows(&self) -> Result<Vec<Show>> {
        self.gated(async {
            let mut shows = Vec::new();
            let mut offset = 0u32;
            loop {
                let offset_string = offset.to_string();
                let query = [("limit", "50"), ("offset", offset_string.as_str())]
                    .into_iter()
                    .collect::<std::collections::HashMap<&str, &str>>();
                let body = self
                    .client
                    // Relative to rspotify's API base; `api_get` prepends it.
                    .api_get("me/shows", &query)
                    .await?;
                let page: Page<rspotify::model::Show> = serde_json::from_str(&body)?;
                let returned = page.items.len() as u32;
                shows.extend(page.items.into_iter().filter_map(convert_saved_show));
                offset += returned;
                if returned == 0 || offset >= page.total {
                    break;
                }
            }
            Ok(shows)
        })
        .await
    }

    /// A podcast show with its playable episodes, newest first.
    pub async fn show(&self, source_id: &str) -> Result<(Show, Vec<Track>)> {
        let show_id = ShowId::from_id(source_id)?;
        self.gated(self.show_request(show_id)).await
    }

    async fn show_request(&self, show_id: ShowId<'_>) -> Result<(Show, Vec<Track>)> {
        let full = self.client.get_a_show(show_id.as_ref(), None).await?;
        let show = convert_full_show(&full);
        let mut episodes = Vec::new();
        let mut offset = 0u32;
        loop {
            let page = self
                .client
                .get_shows_episodes_manual(show_id.as_ref(), None, Some(50), Some(offset))
                .await?;
            let returned = page.items.len() as u32;
            episodes.extend(
                page.items
                    .into_iter()
                    .filter(|episode| episode.is_playable)
                    .map(|episode| convert_simplified_episode(episode, &show))
                    .collect::<Result<Vec<_>>>()?,
            );
            offset += returned;
            if returned == 0 || offset >= page.total {
                break;
            }
        }
        let episodes = episodes
            .into_iter()
            .filter(|track| track.is_displayable())
            .collect();
        Ok((show, episodes))
    }

    /// Resolves URIs one track at a time; Spotify removed the batch tracks
    /// endpoint in March 2026. Lookups overlap a few at a time and a missing
    /// track is skipped. A 429 trips the gate and returns what
    /// resolved so far: a radio that starts with 29 of 30 tracks beats none.
    /// Auth failure is fatal: nothing later can succeed.
    pub async fn resolve_track_uris(&self, uris: &[String]) -> Result<Vec<Track>> {
        self.resolve_tracks(uris, None).await
    }

    /// Like [`Self::resolve_track_uris`], but asks Spotify for the listener's own
    /// market so tracks that cannot play there are skipped. Spotify only
    /// reports playability when a market is given.
    pub async fn resolve_playable_track_uris(&self, uris: &[String]) -> Result<Vec<Track>> {
        self.resolve_tracks(uris, Some(Market::FromToken)).await
    }

    /// Track radio: similar-track URIs for autoplay, seeded on one track.
    ///
    /// Spotify's native radio station lives on an endpoint only the embedded
    /// players can reach, so this uses the Web API recommendations endpoint.
    /// That endpoint is deprecated upstream; when it stops answering, autoplay
    /// degrades gracefully (the caller logs and moves on).
    pub async fn radio_track_uris(&self, seed_uri: &str) -> Result<Vec<String>> {
        self.gated(async {
            let seed = TrackId::from_uri(seed_uri).context("invalid radio seed track URI")?;
            let recommendations = self
                .client
                .recommendations(
                    [],
                    None::<Vec<ArtistId<'static>>>,
                    None::<Vec<&str>>,
                    Some(vec![seed.into_static()]),
                    Some(Market::FromToken),
                    Some(30),
                )
                .await
                .context("Spotify recommendations failed")?;
            let uris: Vec<String> = recommendations
                .tracks
                .iter()
                .filter_map(|track| track.id.clone())
                .map(|id| id.uri())
                .collect();
            Ok(uris)
        })
        .await
    }

    async fn resolve_tracks(&self, uris: &[String], market: Option<Market>) -> Result<Vec<Track>> {
        self.gated(async {
            let ids: Vec<TrackId<'static>> = uris
                .iter()
                .filter_map(|uri| TrackId::from_uri(uri).ok())
                .map(TrackId::into_static)
                .collect();
            let mut tracks = Vec::with_capacity(ids.len());
            'batches: for batch in ids.chunks(RESOLVE_CONCURRENCY) {
                let lookups = batch.iter().map(|id| self.client.track(id.clone(), market));
                for result in futures::future::join_all(lookups).await {
                    let track = match result {
                        Ok(track) => track,
                        Err(error) => {
                            let error = anyhow::Error::from(error);
                            match classify_error(&error) {
                                ErrorKind::RateLimited { retry_after } => {
                                    self.gate.trip(retry_after);
                                    break 'batches;
                                }
                                ErrorKind::AuthExpired => return Err(error),
                                _ => continue,
                            }
                        }
                    };
                    if track.is_local || track.is_playable == Some(false) || track.id.is_none() {
                        continue;
                    }
                    let track = convert_track(track)?;
                    if track.is_displayable() {
                        tracks.push(track);
                    }
                }
            }
            Ok(tracks)
        })
        .await
    }

    /// Runs one Web API request behind the rate-limit gate: fail fast while
    /// a cooldown is open, trip it on a fresh 429, clear it on success. The
    /// token refresh runs inside the match, so its 429s trip the gate too.
    async fn gated<T>(&self, request: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        self.gate.check()?;
        let result = match self.refresh_if_needed().await {
            Ok(()) => request.await,
            Err(error) => Err(error),
        };
        match &result {
            Ok(_) => self.gate.reset(),
            Err(error) => {
                if let ErrorKind::RateLimited { retry_after } = classify_error(error) {
                    self.gate.trip(retry_after);
                }
            }
        }
        result
    }

    async fn refresh_if_needed(&self) -> Result<()> {
        let _refresh_guard = self.refresh_lock.lock().await;
        let previous = self
            .client
            .token
            .lock()
            .await
            .map_err(|_| anyhow!("could not lock Spotify token state"))?
            .clone();
        let Some(previous) = previous else {
            return Err(NotAuthorized.into());
        };
        if !previous.is_expired() {
            return Ok(());
        }

        let mut refreshed = timeout(TOKEN_REQUEST_TIMEOUT, self.client.refetch_token())
            .await
            .context("Spotify token refresh timed out")??
            .context("Spotify did not return a refreshed token")?;
        if refreshed.refresh_token.is_none() {
            refreshed.refresh_token = previous.refresh_token;
        }
        let token_to_save = refreshed.clone();
        credential_worker::run(move || TokenVault::save(&token_to_save)).await?;
        *self
            .client
            .token
            .lock()
            .await
            .map_err(|_| anyhow!("could not lock Spotify token state"))? = Some(refreshed);
        Ok(())
    }
}

fn convert_track(track: FullTrack) -> Result<Track> {
    let id = track.id.context("Spotify track has no ID")?;
    let source_id = id.id().to_owned();
    let duration_ms = u32::try_from(track.duration.num_milliseconds())
        .context("Spotify returned an invalid track duration")?;
    let artists = track
        .artists
        .into_iter()
        .map(convert_artist_ref)
        .collect::<Vec<_>>();
    let album_ref = AlbumRef {
        name: track.album.name.into(),
        source_id: track.album.id.as_ref().map(|id| id.id().to_owned()),
        spotify_uri: track.album.id.as_ref().map(Id::uri),
        artwork_url: artwork_url(&track.album.images),
    };
    Ok(Track {
        provider: Provider::Spotify,
        source_id,
        spotify_uri: Some(id.uri()),
        isrc: track.external_ids.get("isrc").cloned(),
        title: track.name.into(),
        artist: joined_artist_names(&artists),
        artists,
        album: album_ref.name.clone(),
        album_ref: Some(album_ref),
        duration_ms,
        artwork_url: artwork_url(&track.album.images),
        kind: MediaKind::Music,
        release_date: None,
    })
}

fn convert_simplified_track(track: SimplifiedTrack, album: AlbumRef) -> Result<Track> {
    let id = track.id.context("Spotify track has no ID")?;
    let duration_ms = u32::try_from(track.duration.num_milliseconds())
        .context("Spotify returned an invalid track duration")?;
    let artists = track
        .artists
        .into_iter()
        .map(convert_artist_ref)
        .collect::<Vec<_>>();
    Ok(Track {
        provider: Provider::Spotify,
        source_id: id.id().to_owned(),
        spotify_uri: Some(id.uri()),
        isrc: None,
        title: track.name.into(),
        artist: joined_artist_names(&artists),
        artists,
        album: album.name.clone(),
        album_ref: Some(album.clone()),
        duration_ms,
        artwork_url: album.artwork_url,
        kind: MediaKind::Music,
        release_date: None,
    })
}

fn joined_artist_names(artists: &[ArtistRef]) -> SharedString {
    artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
        .into()
}

fn convert_artist_ref(artist: SimplifiedArtist) -> ArtistRef {
    let (source_id, spotify_uri) = artist.id.map_or((None, None), |id| {
        (Some(id.id().to_owned()), Some(id.uri()))
    });
    ArtistRef {
        name: artist.name.into(),
        source_id,
        spotify_uri,
    }
}

fn convert_artist(artist: FullArtist) -> Artist {
    Artist {
        provider: Provider::Spotify,
        source_id: artist.id.id().to_owned(),
        spotify_uri: Some(artist.id.uri()),
        name: artist.name.into(),
        artwork_url: artwork_url(&artist.images),
    }
}

fn convert_simplified_album(album: SimplifiedAlbum) -> Option<Album> {
    let id = album.id?;
    Some(Album {
        provider: Provider::Spotify,
        source_id: id.id().to_owned(),
        spotify_uri: Some(id.uri()),
        name: album.name.into(),
        artists: album.artists.into_iter().map(convert_artist_ref).collect(),
        release_date: album.release_date,
        artwork_url: artwork_url(&album.images),
        track_count: None,
    })
}

fn convert_full_album(album: &FullAlbum) -> Album {
    Album {
        provider: Provider::Spotify,
        source_id: album.id.id().to_owned(),
        spotify_uri: Some(album.id.uri()),
        name: SharedString::from(&album.name),
        artists: album
            .artists
            .iter()
            .cloned()
            .map(convert_artist_ref)
            .collect(),
        release_date: Some(album.release_date.clone()),
        artwork_url: artwork_url(&album.images),
        track_count: Some(album.tracks.total),
    }
}

fn album_ref_from_full(album: &FullAlbum) -> AlbumRef {
    AlbumRef {
        name: SharedString::from(&album.name),
        source_id: Some(album.id.id().to_owned()),
        spotify_uri: Some(album.id.uri()),
        artwork_url: artwork_url(&album.images),
    }
}

fn artwork_url(images: &[Image]) -> Option<String> {
    const TARGET_ARTWORK_SIZE: u32 = 300;

    let image_size = |image: &Image| image.width.or(image.height);
    images
        .iter()
        .filter_map(|image| image_size(image).map(|size| (image, size)))
        .filter(|(_, size)| *size >= TARGET_ARTWORK_SIZE)
        .min_by_key(|(_, size)| *size)
        .map(|(image, _)| image)
        .or_else(|| {
            images
                .iter()
                .filter_map(|image| image_size(image).map(|size| (image, size)))
                .max_by_key(|(_, size)| *size)
                .map(|(image, _)| image)
        })
        .or_else(|| images.iter().find(|image| image_size(image).is_none()))
        .map(|image| image.url.clone())
}

fn convert_playlist(playlist: SimplifiedPlaylist) -> Playlist {
    Playlist {
        provider: Provider::Spotify,
        source_id: playlist.id.id().to_owned(),
        name: playlist.name.into(),
        // The cheap walk's payload carries no description; the full
        // playlist fetched for the details editor is the one that does.
        description: None,
        owner: playlist
            .owner
            .display_name
            .map_or_else(|| SharedString::new_static("Spotify"), SharedString::from),
        owner_id: Some(playlist.owner.id.id().to_owned()),
        track_count: playlist.items.total,
        artwork_url: artwork_url(&playlist.images),
    }
}

fn convert_full_playlist(playlist: FullPlaylist) -> Playlist {
    Playlist {
        provider: Provider::Spotify,
        source_id: playlist.id.id().to_owned(),
        name: playlist.name.into(),
        description: playlist
            .description
            .filter(|description| !description.is_empty()),
        owner: playlist
            .owner
            .display_name
            .map_or_else(|| SharedString::new_static("Spotify"), SharedString::from),
        owner_id: Some(playlist.owner.id.id().to_owned()),
        track_count: playlist.items.total,
        artwork_url: artwork_url(&playlist.images),
    }
}

fn convert_saved_show(saved: rspotify::model::Show) -> Option<Show> {
    convert_simplified_show(saved.show)
}

#[allow(deprecated)]
fn convert_simplified_show(show: SimplifiedShow) -> Option<Show> {
    if show.name.trim().is_empty() {
        return None;
    }
    Some(Show {
        provider: Provider::Spotify,
        source_id: show.id.id().to_owned(),
        spotify_uri: Some(show.id.uri()),
        name: show.name.trim().into(),
        publisher: show.publisher.trim().into(),
        description: show.description.trim().into(),
        artwork_url: artwork_url(&show.images),
    })
}

#[allow(deprecated)]
fn convert_full_show(show: &FullShow) -> Show {
    Show {
        provider: Provider::Spotify,
        source_id: show.id.id().to_owned(),
        spotify_uri: Some(show.id.uri()),
        name: show.name.trim().into(),
        publisher: show.publisher.trim().into(),
        description: show.description.trim().into(),
        artwork_url: artwork_url(&show.images),
    }
}

/// Podcast episodes ride the music pipeline: a show's publisher stands in for
/// the artist and the show for the album, with the kind marking the row as an
/// episode. Spotify reports `is_playable` per market, which callers filter on
/// before converting.
fn convert_simplified_episode(episode: SimplifiedEpisode, show: &Show) -> Result<Track> {
    let duration_ms = u32::try_from(episode.duration.num_milliseconds())
        .context("Spotify returned an invalid episode duration")?;
    let publisher = if show.publisher.trim().is_empty() {
        show.name.clone()
    } else {
        show.publisher.clone()
    };
    Ok(Track {
        provider: Provider::Spotify,
        source_id: episode.id.id().to_owned(),
        spotify_uri: Some(episode.id.uri()),
        isrc: None,
        title: episode.name.into(),
        artist: publisher,
        artists: Vec::new(),
        album: show.name.clone(),
        album_ref: None,
        duration_ms,
        artwork_url: artwork_url(&episode.images),
        kind: MediaKind::Episode,
        release_date: Some(episode.release_date),
    })
}

struct TokenVault;

impl TokenVault {
    fn load() -> Result<Option<Token>> {
        credentials::OAUTH_TOKEN
            .load()?
            .map(|json| serde_json::from_str(&json).map_err(Into::into))
            .transpose()
    }

    fn save(token: &Token) -> Result<()> {
        let mut token = token.clone();
        if token.refresh_token.is_none() {
            token.refresh_token = Self::load()?.and_then(|token| token.refresh_token);
        }
        credentials::OAUTH_TOKEN.save(&serde_json::to_string(&token)?)
    }

    fn delete() -> Result<()> {
        credentials::OAUTH_TOKEN.delete()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ClientIdSource, Duration, ErrorKind, NotAuthorized, RateLimitGate, Spotify, anyhow,
        artwork_url, classify_error, is_scope_error, resolve_configuration, valid_client_id,
    };
    use rspotify::model::Image;

    #[tokio::test]
    async fn missing_scopes_reports_what_an_old_consent_did_not_grant() {
        let spotify = Spotify::from_client_id("test-client-id", false)
            .await
            .unwrap();

        // No token yet: an unauthorized account is a separate upstream
        // state, so the diff has nothing to say.
        assert_eq!(
            spotify.missing_scopes().await.unwrap(),
            Vec::<String>::new()
        );

        // A token from an older consent screen: only what riddim asked for
        // before likes and playlist edits arrived.
        let token = rspotify::Token {
            scopes: ["user-library-read", "streaming"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            ..Default::default()
        };
        *spotify.client.token.lock().await.unwrap() = Some(token);

        let missing = spotify.missing_scopes().await.unwrap();
        assert!(missing.contains(&"user-library-modify".to_string()));
        assert!(
            missing
                .iter()
                .any(|scope| scope.starts_with("playlist-modify"))
        );
        // Granted scopes stay out of the report.
        assert!(!missing.contains(&"streaming".to_string()));
        assert!(!missing.contains(&"user-library-read".to_string()));
    }

    fn status_error(status: u16, retry_after: Option<&str>) -> anyhow::Error {
        let mut builder = gpui_kit::http_client::http::Response::builder().status(status);
        if let Some(seconds) = retry_after {
            builder = builder.header("retry-after", seconds);
        }
        let response = rspotify_reqwest::Response::from(builder.body("").unwrap());
        anyhow::Error::from(rspotify::ClientError::Http(Box::new(
            rspotify::http::HttpError::StatusCode(response),
        )))
    }

    #[test]
    fn rate_limited_carries_retry_after() {
        assert_eq!(
            classify_error(&status_error(429, Some("7"))),
            ErrorKind::RateLimited {
                retry_after: Some(Duration::from_secs(7))
            }
        );
        assert_eq!(
            classify_error(&status_error(429, None)),
            ErrorKind::RateLimited { retry_after: None }
        );
    }

    #[test]
    fn scope_errors_are_403s_with_an_insufficient_scope_body() {
        // Spotify's wording today...
        assert!(is_scope_error(
            403,
            r#"{"error":{"status":403,"message":"Insufficient client scope"}}"#
        ));
        // ...and the historical variant.
        assert!(is_scope_error(403, "Insufficient or excessive scopes"));
        // A 403 that is not about scopes: the Development Mode restriction,
        // which reads the same status but asks for a different fix.
        assert!(!is_scope_error(
            403,
            "Only the owner of this playlist can edit it"
        ));
        assert!(!is_scope_error(401, "Insufficient client scope"));
        assert!(!is_scope_error(404, "not found"));
    }

    #[test]
    fn auth_failures_classify_as_auth_expired() {
        assert_eq!(
            classify_error(&status_error(401, None)),
            ErrorKind::AuthExpired
        );
        assert_eq!(
            classify_error(&anyhow::Error::from(rspotify::ClientError::InvalidToken)),
            ErrorKind::AuthExpired
        );
        // Context wrapping must not hide the classification.
        assert_eq!(
            classify_error(&anyhow::Error::new(NotAuthorized).context("loading library")),
            ErrorKind::AuthExpired
        );
    }

    #[test]
    fn server_failures_classify_as_transient() {
        assert_eq!(
            classify_error(&status_error(503, None)),
            ErrorKind::Transient
        );
    }

    #[tokio::test]
    async fn timeouts_classify_as_transient() {
        let elapsed = tokio::time::timeout(Duration::from_millis(1), std::future::pending::<()>())
            .await
            .unwrap_err();
        assert_eq!(
            classify_error(&anyhow::Error::new(elapsed).context("request timed out")),
            ErrorKind::Transient
        );
    }

    #[test]
    fn everything_else_classifies_as_other() {
        assert_eq!(classify_error(&anyhow!("boom")), ErrorKind::Other);
        assert_eq!(classify_error(&status_error(404, None)), ErrorKind::Other);
    }

    #[test]
    fn gate_holds_requests_for_the_cooldown() {
        let gate = RateLimitGate::default();
        let now = std::time::Instant::now();
        assert!(gate.check_at(now).is_ok());

        gate.trip_at(Some(Duration::from_secs(5)), now, Duration::ZERO);
        let held = gate.check_at(now + Duration::from_secs(4)).unwrap_err();
        assert!(matches!(
            classify_error(&held),
            ErrorKind::RateLimited {
                retry_after: Some(_)
            }
        ));
        assert!(gate.check_at(now + Duration::from_secs(6)).is_ok());
    }

    #[test]
    fn gate_fallback_escalates_and_resets() {
        let gate = RateLimitGate::default();
        let now = std::time::Instant::now();
        gate.trip_at(None, now, Duration::ZERO);
        assert!(gate.check_at(now + Duration::from_secs(3)).is_ok());

        gate.trip_at(None, now, Duration::ZERO);
        assert!(gate.check_at(now + Duration::from_secs(3)).is_err());
        assert!(gate.check_at(now + Duration::from_secs(5)).is_ok());

        // A success after the cooldown has passed clears the strikes.
        gate.reset_at(now + Duration::from_secs(10));
        gate.trip_at(None, now, Duration::ZERO);
        assert!(gate.check_at(now + Duration::from_secs(3)).is_ok());
    }

    #[test]
    fn gate_success_during_cooldown_does_not_clear_it() {
        let gate = RateLimitGate::default();
        let now = std::time::Instant::now();
        gate.trip_at(Some(Duration::from_secs(30)), now, Duration::ZERO);
        // An in-flight request finishing Ok must not wipe the cooldown a
        // concurrent 429 just opened.
        gate.reset_at(now + Duration::from_secs(1));
        assert!(gate.check_at(now + Duration::from_secs(2)).is_err());
        assert!(gate.check_at(now + Duration::from_secs(31)).is_ok());
    }

    #[test]
    fn gate_fallback_is_capped() {
        assert_eq!(super::fallback_cooldown(1), Duration::from_secs(2));
        assert_eq!(super::fallback_cooldown(3), Duration::from_secs(8));
        assert_eq!(super::fallback_cooldown(100), Duration::from_secs(60));
    }

    fn image(size: Option<u32>, url: &str) -> Image {
        Image {
            height: size,
            width: size,
            url: url.to_owned(),
        }
    }

    #[test]
    fn environment_configuration_takes_precedence_over_saved_configuration() {
        let configuration = resolve_configuration(
            Some(" 0123456789abcdef0123456789abcdef "),
            Some("fedcba9876543210fedcba9876543210"),
        )
        .unwrap();

        assert_eq!(configuration.source, ClientIdSource::Environment);
        assert_eq!(configuration.client_id, "0123456789abcdef0123456789abcdef");
    }

    #[test]
    fn saved_configuration_is_used_when_environment_is_blank() {
        let configuration =
            resolve_configuration(Some("   "), Some("fedcba9876543210fedcba9876543210")).unwrap();

        assert_eq!(configuration.source, ClientIdSource::Saved);
    }

    #[test]
    fn client_id_validation_requires_32_hexadecimal_characters() {
        assert!(valid_client_id("0123456789abcdef0123456789ABCDEF"));
        assert!(valid_client_id(" 0123456789abcdef0123456789abcdef "));
        assert!(!valid_client_id("0527571"));
        assert!(!valid_client_id("z123456789abcdef0123456789abcdef"));
    }

    #[test]
    fn chooses_artwork_closest_to_display_size() {
        let images = [
            image(Some(640), "large"),
            image(Some(64), "small"),
            image(Some(300), "target"),
        ];

        assert_eq!(artwork_url(&images).as_deref(), Some("target"));
    }

    #[test]
    fn falls_back_to_unknown_size_artwork() {
        assert_eq!(
            artwork_url(&[image(None, "unknown")]).as_deref(),
            Some("unknown")
        );
        assert_eq!(artwork_url(&[]), None);
    }

    #[test]
    fn prefers_the_largest_artwork_when_none_reaches_display_size() {
        let images = [image(Some(64), "small"), image(Some(200), "medium")];

        assert_eq!(artwork_url(&images).as_deref(), Some("medium"));
    }
}
