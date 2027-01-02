use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{mpsc as std_mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratune_subsonic::models::{SongReplayGainInfo, SongReplayGainMode};
use tokio::sync::mpsc;
use tokio::sync::Semaphore;

use ratune_player::{spawn_player, PlayerCommand, PlayerEvent, SampleBuffer};
use ratune_subsonic::{is_auth_failure, InternetRadioStation, StarItemType, SubsonicClient};

use serde::{Deserialize, Serialize};

use crate::action::{Action, Direction};
use crate::color::{extract_accent, extract_accent_from_image, lerp_color};
use crate::config::{AlbumArtBackend, BrowseMode, Config};
use crate::history::PlayRecord;
use crate::keybinds::Keybinds;
use crate::state::{
    album_track_rows, folder_left_default_row, folder_preview_rows, AlbumTrackRow, ConfirmAction,
    DirectoryListing, FavoritesCategory, FavoritesFocus, FavoritesOverlay, FolderBrowseState,
    FolderPreviewRow, GlobalConfirm, LibraryState, LoadingState, NowPlayingPaneFocus,
    PlaybackState, PlaylistFocus, PlaylistInputMode, PlaylistOverlay, QueueState, RadioField,
    RadioInputMode, RadioState, ServerSearchFocus, ServerSearchOverlay,
};
use crate::theme::Theme;
use image::{imageops::FilterType, DynamicImage};
use ratatui_image::picker::ProtocolType;
use ratatui_image::thread::{ResizeRequest, ResizeResponse, ThreadProtocol};
use ratatui_image::Resize;
use ratune_subsonic::LyricLine;

// ── Sizing helper (used in dispatch for scroll clamping) ──────────────────────

/// Move a list selection index by one row, one page, or to top/bottom.
fn move_list_index(cur: usize, len: usize, page: usize, dir: Direction) -> usize {
    if len == 0 {
        return 0;
    }
    let max = len - 1;
    let page = page.max(1);
    match dir {
        Direction::Up => cur.saturating_sub(1),
        Direction::Down => (cur + 1).min(max),
        Direction::Top => 0,
        Direction::Bottom => max,
        Direction::PageUp => cur.saturating_sub(page),
        Direction::PageDown => (cur + page).min(max),
    }
}

/// Map raw engine/network errors to a short status-bar line (no multiline chains).
fn humanize_playback_error(message: &str) -> String {
    let raw = message
        .strip_prefix("playback error: ")
        .or_else(|| message.strip_prefix("enqueue error: "))
        .unwrap_or(message);
    let lower = raw.to_lowercase();
    if lower.contains("decoding response body") || lower.contains("error decoding") {
        return "Playback failed: stream interrupted or invalid (retry)".to_string();
    }
    if lower.contains("stream http") || lower.contains("http 4") || lower.contains("http 5") {
        return "Playback failed: server error or denied".to_string();
    }
    if lower.contains("connecting to stream")
        || lower.contains("connection refused")
        || lower.contains("error sending request")
        || lower.contains("timeout")
        || lower.contains("dns")
    {
        return "Playback failed: network error".to_string();
    }
    if lower.contains("decoding live stream") || lower.contains("format of the data") {
        return "Playback failed: radio stream format not supported".to_string();
    }
    if lower.contains("live stream timed out") || lower.contains("timed out during decode") {
        return "Playback failed: radio stream timed out".to_string();
    }
    if lower.contains("hls stream") || lower.contains(".m3u8") {
        return "Playback failed: HLS streams are not supported".to_string();
    }
    if lower.contains("aac radio stream") {
        return "Playback failed: AAC stream could not start".to_string();
    }
    if lower.contains("ogg radio stream") {
        return "Playback failed: OGG stream could not start".to_string();
    }
    if lower.contains("playlist redirect limit") {
        return "Playback failed: too many playlist redirects — use a direct stream URL"
            .to_string();
    }
    if lower.contains("m3u playlist") || lower.contains("pls playlist") {
        return "Playback failed: use a direct stream URL, not a playlist file".to_string();
    }
    if lower.contains("returned a web page") {
        return "Playback failed: stream URL is not audio (check the station URL)".to_string();
    }
    if lower.contains("stream prebuffer timeout") {
        return "Playback failed: radio stream too slow to start (retry)".to_string();
    }
    if lower.contains("stream returned no data") {
        return "Playback failed: radio stream returned no data".to_string();
    }
    if lower.contains("enqueue error") {
        return "Next track: download failed".to_string();
    }
    if lower.contains("reading stream body") {
        return "Playback failed: stream interrupted (retry)".to_string();
    }
    if lower.contains("reading cached track") {
        return "Playback failed: offline cache unreadable".to_string();
    }
    let one_line: String = raw
        .lines()
        .next()
        .unwrap_or(raw)
        .trim()
        .chars()
        .take(70)
        .collect();
    if one_line.is_empty() {
        return "Playback failed".to_string();
    }
    if one_line.chars().count() == 70 {
        format!("{one_line}…")
    } else {
        one_line
    }
}

/// Subsonic stream URL vs on-disk offline cache (see [`App::resolve_playback`]).
enum ResolvedPlayback {
    Url(String),
    Cached(PathBuf),
    UnavailableOffline,
}

/// Prefix for synthetic [`Song::id`] values built from internet radio stations.
pub const RADIO_SONG_ID_PREFIX: &str = "radio:";

fn split_icy_stream_title(value: &str) -> Option<(&str, &str)> {
    let (artist, title) = value.split_once(" - ")?;
    let (artist, title) = (artist.trim(), title.trim());
    (!artist.is_empty() && !title.is_empty()).then_some((artist, title))
}

// ── Tab ───────────────────────────────────────────────────────────────────────

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tab {
    #[default]
    Home,
    Browser,
    NowPlaying,
}

impl<'de> Deserialize<'de> for Tab {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(match s.as_str() {
            "home" => Tab::Home,
            "browser" => Tab::Browser,
            "now_playing" => Tab::NowPlaying,
            "radio" => Tab::NowPlaying,
            _ => Tab::Home,
        })
    }
}

impl Tab {
    /// Cycle forward: Home → Browser → NowPlaying → Home
    pub fn next(self) -> Self {
        match self {
            Tab::Home => Tab::Browser,
            Tab::Browser => Tab::NowPlaying,
            Tab::NowPlaying => Tab::Home,
        }
    }

    /// Cycle backward: Home → NowPlaying → Browser → Home
    pub fn prev(self) -> Self {
        match self {
            Tab::Home => Tab::NowPlaying,
            Tab::Browser => Tab::Home,
            Tab::NowPlaying => Tab::Browser,
        }
    }

    #[allow(dead_code)]
    pub fn toggle(self) -> Self {
        self.next()
    }
}

// ── BrowserColumn ─────────────────────────────────────────────────────────────

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrowserColumn {
    #[default]
    Artists,
    Albums,
    Tracks,
}

/// Clear `slot` and return true when its deadline has passed.
pub(crate) fn take_expired(slot: &mut Option<Instant>, now: Instant) -> bool {
    if slot.is_some_and(|deadline| now >= deadline) {
        *slot = None;
        true
    } else {
        false
    }
}

/// Apply cached starred marks to one freshly loaded browse list. Use this rather than
/// `merge_server_starred` on per-keypress loads, which walks the whole library index.
fn mark_starred_albums(
    starred: Option<&ratune_subsonic::Starred2>,
    albums: &mut [ratune_subsonic::Album],
) {
    let Some(starred) = starred else { return };
    for a in albums {
        if let Some(s) = starred.album.iter().find(|s| s.id == a.id) {
            a.starred = Some(s.starred.clone().unwrap_or_default());
        }
    }
}

fn mark_starred_songs(
    starred: Option<&ratune_subsonic::Starred2>,
    songs: &mut [ratune_subsonic::Song],
) {
    let Some(starred) = starred else { return };
    for t in songs {
        if let Some(s) = starred.songs().iter().find(|s| s.id == t.id) {
            t.starred = Some(s.starred.clone().unwrap_or_default());
        }
    }
}

/// Where a background-fetched block of tracks lands in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueInsert {
    Append,
    /// Insert at the front (album / track order preserved).
    Prepend,
    /// Replace the queue contents (the caller has already stopped playback).
    Replace,
}

/// Outcome of a queue add. `focus` is the row the highlight moved to.
struct QueueAddResult {
    added: usize,
    skipped: usize,
    focus: Option<usize>,
}

/// True when a redraw was requested or the idle fallback interval has passed.
pub(crate) fn redraw_due(needs: bool, last: Instant, now: Instant, idle: Duration) -> bool {
    needs || now.duration_since(last) >= idle
}

impl App {
    /// Filter string for a browser column, if search was confirmed while that column was focused.
    pub fn browser_column_filter(&self, column: BrowserColumn) -> Option<&str> {
        match (&self.search_filter, self.search_filter_column) {
            (Some(q), Some(col)) if col == column => Some(q.as_str()),
            _ => None,
        }
    }

    pub fn clear_browser_search(&mut self) {
        self.search_filter = None;
        self.search_filter_column = None;
    }
}

impl BrowserColumn {
    pub fn left(self) -> Self {
        match self {
            BrowserColumn::Artists => BrowserColumn::Artists,
            BrowserColumn::Albums => BrowserColumn::Artists,
            BrowserColumn::Tracks => BrowserColumn::Albums,
        }
    }

    #[allow(dead_code)]
    pub fn right(self) -> Self {
        match self {
            BrowserColumn::Artists => BrowserColumn::Albums,
            BrowserColumn::Albums => BrowserColumn::Tracks,
            BrowserColumn::Tracks => BrowserColumn::Tracks,
        }
    }
}

// ── SearchMode ────────────────────────────────────────────────────────────────

#[derive(Debug, Default, Clone)]
pub struct SearchMode {
    pub active: bool,
    pub query: String,
    /// Index within the filtered result list that is currently selected.
    pub selected: usize,
}

// ── HomeSection / HomeState ───────────────────────────────────────────────────

/// A recently-played album entry for the Home tab art strip.
#[derive(Debug, Clone)]
pub struct RecentAlbum {
    pub album_id: String,
    pub album_name: String,
    pub artist_name: String,
}

/// A server-side album list entry (Recently Added / Recently Released panels).
#[derive(Debug, Clone)]
pub struct HomeServerAlbum {
    pub album_id: String,
    pub album_name: String,
    pub artist_name: String,
    pub year: Option<u32>,
}

/// Chronological sort key for the Recently Released panel: OpenSubsonic
/// `releaseDate` when tagged, otherwise the album year.
fn release_sort_key(a: &ratune_subsonic::Album) -> ratune_subsonic::ItemDate {
    match a.release_date {
        Some(d) if d.year.is_some_and(|y| y > 0) => d,
        _ => ratune_subsonic::ItemDate {
            year: a.year.map(|y| y as i32),
            month: None,
            day: None,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HomeSection {
    #[default]
    RecentAlbums,
    RecentTracks,
    #[allow(dead_code)]
    TopArtists,
    Rediscover,
    RecentlyAdded,
    RecentlyReleased,
}

#[derive(Debug, Default)]
pub struct HomeState {
    pub active_section: HomeSection,
    /// Up to 20 recently-played unique albums (most recent first) for the art strip.
    pub recent_albums: Vec<RecentAlbum>,
    /// Scroll offset for the art strip (horizontal).
    pub album_scroll_offset: usize,
    /// Selected album index within `recent_albums`.
    pub album_selected_index: usize,
    /// Last 10 plays from history, most recent first.
    pub recent_tracks: Vec<PlayRecord>,
    /// Top artists: (artist_id, artist_name, play_count).
    pub top_artists: Vec<(String, String, u64)>,
    /// Rediscover suggestions: (artist_id, artist_name).
    pub rediscover: Vec<(String, String)>,
    /// Recently added albums from the server (`getAlbumList2 type=newest`).
    pub recently_added: Vec<HomeServerAlbum>,
    /// Recently released albums from the server (release date / year, newest first).
    pub recently_released: Vec<HomeServerAlbum>,
    /// Cursor within the active section.
    pub selected_index: usize,
}

// ── LibraryUpdate: messages sent back from background fetch tasks ─────────────

/// Successful library metadata index refresh.
#[derive(Debug)]
pub struct LibraryIndexRefreshed {
    /// Fresh index contents. `None` when the on-disk index the UI already holds is unchanged.
    pub index: Option<RefreshedLibraryIndex>,
    /// Whether this refresh was explicitly forced by the user (e.g. Ctrl+g).
    pub forced: bool,
    /// Non-fatal fetch warning count (details in library_index_refresh.log).
    pub warning_count: usize,
    /// `refreshed_at_unix` written to disk, when the save succeeded.
    pub saved_at: Option<u64>,
}

#[derive(Debug)]
pub struct RefreshedLibraryIndex {
    pub tracks: Vec<ratune_subsonic::Song>,
    /// Artist/album/track tree built off the UI thread from `tracks`.
    pub snapshot: std::sync::Arc<crate::library_index::BrowseSnapshot>,
    /// Disc subtitles keyed by album id.
    pub disc_titles: HashMap<String, Vec<ratune_subsonic::DiscTitle>>,
}

/// Save errors stay off the TUI; the refresh log is the place for diagnostics.
fn log_library_index_save_error(e: &anyhow::Error) {
    if let Some(log_path) = crate::library_index::default_refresh_log_path() {
        let msg = format!("library index save: {e}");
        let _ = crate::library_index::write_refresh_log(&log_path, &[msg]);
    }
}

/// Hand freed heap pages back to the OS. glibc keeps them in per-thread arenas otherwise,
/// which after a large library index swap leaves hundreds of MB resident.
fn release_freed_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}

#[derive(Debug)]
pub enum LibraryUpdate {
    Artists(Result<Vec<ratune_subsonic::Artist>, String>),
    Albums {
        artist_id: String,
        result: Result<Vec<ratune_subsonic::Album>, String>,
    },
    /// Flat album list for Albums browse mode (`getAlbumList2` fallback or index).
    FlatAlbums(Result<Vec<ratune_subsonic::Album>, String>),
    Tracks {
        album_id: String,
        result: Result<Vec<ratune_subsonic::Song>, String>,
        disc_titles: Vec<ratune_subsonic::DiscTitle>,
    },
    /// All tracks across every album for an artist; carries whether playback
    /// should auto-start (true when the queue was empty at dispatch time).
    AllTracksForArtist {
        songs: Vec<ratune_subsonic::Song>,
        start_playing: bool,
        insert: QueueInsert,
    },
    /// Raw image bytes for a cover art ID fetched from Navidrome.
    CoverArt {
        cover_id: String,
        bytes: Vec<u8>,
    },
    /// Brief status line (used for `RATUNE_DEBUG` diagnostics from background tasks).
    StatusFlash {
        msg: String,
        secs: u64,
    },
    /// Lyrics fetched for a song; `lines` is empty when the track has no lyrics.
    Lyrics {
        request_id: u64,
        song_id: String,
        lines: Vec<LyricLine>,
    },
    /// Track bytes downloaded for offline caching.
    CacheTrack {
        song_id: String,
        album_id: String,
        bytes: Vec<u8>,
    },
    /// Cover art fetched for a home-tab album strip thumbnail.
    HomeArt {
        album_id: String,
        bytes: Vec<u8>,
    },
    /// Home strip cover fetch failed. Release loading slot so more fetches can run.
    HomeArtFetchFailed {
        album_id: String,
    },
    /// Server album list for a Home panel (`released` selects which one).
    HomeAlbumList {
        released: bool,
        albums: Vec<ratune_subsonic::Album>,
    },
    /// All playlists fetched from `getPlaylists`.
    Playlists(Vec<ratune_subsonic::Playlist>),
    /// Full track list for a single playlist fetched from `getPlaylist`.
    PlaylistTracks {
        playlist_id: String,
        songs: Vec<ratune_subsonic::Song>,
    },
    /// `getPlaylist` failed for a playlist preview fetch.
    PlaylistTracksError {
        playlist_id: String,
        error: String,
    },
    /// A new playlist was successfully created.
    PlaylistCreated(ratune_subsonic::Playlist),
    /// A playlist was successfully deleted (carries the deleted ID).
    PlaylistDeleted(String),
    /// A playlist was successfully renamed.
    PlaylistRenamed {
        id: String,
        new_name: String,
    },
    /// A track was successfully added to a playlist.
    PlaylistTrackAdded {
        _playlist_id: String,
        playlist_name: String,
    },
    /// A track was successfully removed from a playlist.
    PlaylistTrackRemoved {
        _playlist_id: String,
        index: usize,
    },
    /// Playlist list fetched for the picker (separate from the overlay's list).
    PlaylistsForPicker(Vec<ratune_subsonic::Playlist>),
    /// Full library metadata index finished refreshing (background task).
    LibraryIndexRefreshComplete {
        result: Result<LibraryIndexRefreshed, String>,
    },
    /// Full-library fetch (from server) finished for "append whole library" when index is disabled.
    LibraryServerAppendQueueComplete {
        result: Result<Vec<ratune_subsonic::Song>, String>,
    },
    /// Top-level folders from `getMusicFolders` (file browse mode).
    MusicFolders(Result<Vec<ratune_subsonic::MusicFolder>, String>),
    /// One directory listing from `getMusicDirectory`.
    MusicDirectory {
        id: String,
        result: Result<DirectoryListing, String>,
    },
    /// Audioscrobbler scrobble attempt (live or queue retry).
    ScrobbleResult {
        entry: crate::scrobble_queue::QueuedScrobble,
        artist: String,
        title: String,
        result: Result<(), String>,
        from_live: bool,
    },
    /// Favorite (star) toggle completed or failed.
    StarToggled {
        id: String,
        kind: FavoriteKind,
        was_starred: bool,
        error: Option<String>,
    },
    /// Song, album, or artist rating update completed or failed (`setRating`).
    RatingSet {
        id: String,
        kind: FavoriteKind,
        rating: u8,
        error: Option<String>,
    },
    /// Starred tracks to prefetch into the offline cache (`song_id`, `album_id`, `suffix`).
    PrefetchStarredCache(Vec<(String, String, Option<String>)>),
    /// Starred library from `getStarred2` for the favorites overlay.
    StarredFetched(Result<ratune_subsonic::Starred2, String>),
    /// Results from Subsonic `search3` (server search overlay).
    ServerSearchResults {
        query: String,
        result: Result<ratune_subsonic::SearchResult3, String>,
    },
    /// Background connectivity probe (`ping`); may repeat current state when `forced`.
    ConnectivityChanged {
        reachable: bool,
        forced: bool,
    },
    /// Initial startup `ping` succeeded (non-blocking startup path).
    StartupPingOk,
    /// Initial startup `ping` failed with Subsonic auth error. Quit after TUI teardown.
    StartupPingAuthFailed {
        detail: String,
    },
    /// Initial startup `ping` failed for non-auth reasons. Enter offline mode.
    StartupPingUnreachable {
        detail: String,
    },
    /// Overlay artist `userRating` values from a live `getArtists` onto Browse (index may omit them).
    BrowseArtistRatings(Vec<(String, u8)>),
    /// Overlay album (and artist) ratings from a live `getArtist` onto Browse columns.
    BrowseAlbumRatings {
        artist_id: String,
        artist_rating: Option<u8>,
        album_ratings: Vec<(String, u8)>,
    },
    /// Internet radio stations from `getInternetRadioStations`.
    RadioStations(Result<Vec<InternetRadioStation>, String>),
    /// Create / update / delete internet radio station finished.
    RadioMutation(Result<(), String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LyricsRequest {
    id: u64,
    song_id: String,
}

impl LyricsRequest {
    fn is_for_song(&self, song_id: &str) -> bool {
        self.song_id == song_id
    }

    fn matches_completion(&self, request_id: u64, song_id: &str) -> bool {
        self.id == request_id && self.song_id == song_id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FavoriteKind {
    Song,
    Album,
    Artist,
}

fn favorite_kind_to_star_item_type(kind: FavoriteKind) -> StarItemType {
    match kind {
        FavoriteKind::Song => StarItemType::Song,
        FavoriteKind::Album => StarItemType::Album,
        FavoriteKind::Artist => StarItemType::Artist,
    }
}

struct RatingTarget {
    id: String,
    kind: FavoriteKind,
}

struct FavoriteTarget {
    id: String,
    kind: FavoriteKind,
    was_starred: bool,
}

#[derive(Clone, Copy)]
enum AddAllMode {
    Append,
    ReplaceAlbum,
    ReplaceArtist,
    Prepend,
}

/// What a favorites-overlay queue action covers.
#[derive(Clone, Copy)]
enum FavoritesScope {
    /// The highlighted row in the items pane.
    Selected,
    /// Every item in the current section.
    All,
}

// ── PlaylistPicker ────────────────────────────────────────────────────────────

/// Floating picker shown when the user wants to add browser track(s) to a
/// playlist.  Populated lazily from `getPlaylists`.
#[derive(Debug)]
pub struct PlaylistPicker {
    pub playlists: Vec<ratune_subsonic::Playlist>,
    pub selected_index: usize,
    /// Song IDs to append (may be empty when `album_id` is set and tracks are
    /// still loading; resolved on confirm).
    pub song_ids: Vec<String>,
    /// When set and `song_ids` is empty at confirm time, fetch this album and
    /// append all of its tracks.
    pub album_id: Option<String>,
    /// `true` while a `getPlaylists` fetch is in flight.
    pub loading: bool,
    pub scroll: usize,
    /// Visible rows in the picker list (excluding borders); updated on render.
    pub viewport_rows: usize,
}

// ── App ───────────────────────────────────────────────────────────────────────

/// Who owns the rodio engine in this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlayerMode {
    /// TUI + player thread (no background daemon).
    Local,
    /// Headless playback process.
    Daemon,
    /// TUI attached to a daemon over a Unix socket.
    Client,
}

pub struct App {
    pub active_tab: Tab,
    pub browser_focus: BrowserColumn,
    pub library: LibraryState,
    pub radio: RadioState,
    /// Now Playing tab: which pane receives j/k and the active border while radio is on.
    pub np_pane_focus: NowPlayingPaneFocus,
    pub folders: FolderBrowseState,
    pub queue: QueueState,
    /// When true, bulk add/replace/prepend paths shuffle the incoming selection.
    /// Does not reorder the existing queue when toggled.
    pub shuffle_mode: bool,
    pub playback: PlaybackState,
    pub config: Config,
    /// Effective Browse tab layout: toggled at runtime when folder navigation is enabled.
    pub browser_browse_mode: BrowseMode,
    /// Sort order for flat Albums browse mode.
    pub album_list_sort: crate::library_index::AlbumListSort,
    pub subsonic: Arc<SubsonicClient>,
    /// Set at startup when the Subsonic `ping` fails for a non-auth reason (e.g. no network).
    pub server_reachable: bool,
    /// Rate-limit connectivity probes triggered by failed network work.
    last_connectivity_probe: Option<Instant>,
    /// Receives library data from background tokio tasks.
    pub library_rx: mpsc::Receiver<LibraryUpdate>,
    library_tx: mpsc::Sender<LibraryUpdate>,
    /// Send commands to the audio engine thread.
    pub player_tx: std_mpsc::Sender<PlayerCommand>,
    /// Receive events from the audio engine thread.
    pub player_rx: std_mpsc::Receiver<PlayerEvent>,
    /// Join handle for the audio engine thread; taken on shutdown.
    pub player_join: Option<std::thread::JoinHandle<()>>,
    pub(crate) player_mode: PlayerMode,
    #[cfg(unix)]
    pub(crate) daemon_ctrl: Option<crate::daemon::DaemonCtrl>,
    pub should_quit: bool,
    /// When quitting, also stop the playback daemon (`Action::QuitStop`).
    stop_daemon_on_quit: bool,
    pub search_mode: SearchMode,
    /// Active filter applied to one browser column after a search confirm.
    /// `None` = show all items; `Some(q)` = show only items whose name contains `q`.
    pub search_filter: Option<String>,
    /// Column that owns `search_filter` (filters apply only to that column).
    pub search_filter_column: Option<BrowserColumn>,
    /// Filter active before `/` opened search input; restored on Esc cancel.
    search_filter_before_edit: Option<(BrowserColumn, String)>,
    /// Whether the running terminal supports the Kitty graphics protocol.
    /// Set once by `main` before the TUI loop starts.
    pub kitty_supported: bool,
    /// Whether ratune is running inside a tmux session.
    /// Set once by `main` at startup via `$TMUX` env var.
    pub in_tmux: bool,
    /// Row offset caused by a top-positioned tmux status bar (0 or 1).
    /// Used to correct Unicode placeholder cursor positioning in tmux mode.
    pub tmux_status_offset: u16,
    /// Terminal cell pixel dimensions `(width_px, height_px)`.
    /// Queried once at startup; `None` if unavailable (fallback: 8×16).
    pub cell_px: Option<(u16, u16)>,
    /// OSC 4 / OSC 10 readback for smooth visualizer gradients with indexed or reset colours.
    pub visualizer_gradient_rgb_cache: Option<crate::ui::terminal_palette::GradientRgbCache>,
    /// Cached cover art: `(cover_art_id, raw_image_bytes)`.
    /// Updated whenever a new track starts with a different cover ID.
    pub art_cache: Option<(String, Vec<u8>)>,
    /// FNV digest of `art_cache` bytes. Stable across tracks that share the same image.
    pub art_cache_fingerprint: Option<u64>,
    /// Decoded `art_cache` image for the current fingerprint. Avoids JPEG decode on every resize.
    pub art_cache_decoded: Option<(u64, DynamicImage)>,
    /// Home tab album art cache: `album_id → raw image bytes`.
    pub home_art_cache: HashMap<String, Vec<u8>>,
    /// Album IDs for which a home art fetch is currently in flight.
    pub home_art_loading: HashSet<String>,
    /// Reused resize+zlib for Home strip Kitty thumbnails (avoids re-decoding on every redraw).
    pub home_strip_thumb_prepared: HashMap<String, crate::ui::kitty_art::StripThumbPrepared>,
    /// Resolved keybindings (parsed from config.toml [keybinds]).
    pub keybinds: Keybinds,
    /// Resolved theme colours (parsed from config.toml [theme]).
    pub theme: Theme,
    /// Monotonically increasing counter sent with every play command (`PlayUrl` / `PlayCached`).
    /// The engine uses it to discard stale downloads from rapid skips.
    play_gen: u64,
    /// When the current play was started from disk cache: song id + `play_gen` at issue time.
    /// Used to invalidate a corrupt cache file and re-stream once on decode failure.
    playback_from_cache: Option<(String, u64)>,
    /// Song id last gapless-enqueued from disk cache (invalidate on enqueue decode failure).
    gapless_cached_song_id: Option<String>,
    /// Recent `(stream_url, song_id, album_id)` sent to the player, newest last.
    /// Maps `PlayerEvent::TrackDownloaded` back to a song for the offline cache.
    streamed_songs: VecDeque<(String, String, String)>,

    // ── Library metadata index (Milestone 2) ───────────────────────────────────
    /// Cached tracks for fzf (text only; persisted under `~/.cache/ratune/` by default).
    pub library_index_tracks: Vec<ratune_subsonic::Song>,
    /// Song id → position in `library_index_tracks`.
    library_index_by_id: HashMap<String, usize>,
    /// Disc subtitles from the index, keyed by album id.
    library_index_disc_titles: HashMap<String, Vec<ratune_subsonic::DiscTitle>>,
    /// Unix seconds when the index was last fully refreshed, if known.
    pub library_index_refreshed_at: Option<u64>,
    /// `refreshed_at_unix` of the on-disk index that `library_index_tracks` matches.
    library_index_saved_at: Option<u64>,
    /// Full-library browse tree from the index. Used for online Browse (and offline when
    /// audio cache filtering is not needed). Positions refer to `library_index_tracks`.
    index_browse: Option<std::sync::Arc<crate::library_index::BrowseSnapshot>>,
    /// Cache-filtered browse hierarchy for offline artist/album/track columns when caching
    /// is enabled (only tracks with audio on disk). Positions refer to `library_index_tracks`.
    offline_browse: Option<std::sync::Arc<crate::library_index::BrowseSnapshot>>,
    /// In-flight online `getArtist` fetches; aborted when the user navigates away.
    browse_album_fetches: HashMap<String, tokio::task::AbortHandle>,
    /// In-flight online `getAlbum` fetches; aborted when the user navigates away.
    browse_track_fetches: HashMap<String, tokio::task::AbortHandle>,
    /// True until the initial non-blocking startup `ping` finishes.
    startup_ping_pending: bool,
    /// Set when startup auth fails; printed after the alternate screen is left.
    pub startup_auth_error: Option<String>,
    /// True while a background full-library fetch is running.
    pub library_index_refreshing: bool,
    /// When the current refresh started; drives status-bar animation until complete.
    pub library_index_refresh_started: Option<Instant>,
    /// True while a background full-library fetch is running for "append whole library"
    /// when the local index is disabled/empty.
    pub library_server_append_fetching: bool,
    /// When the current server fetch started; drives status-bar animation until complete.
    pub library_server_append_started: Option<Instant>,

    // ── Offline cache (Feature 5.3) ───────────────────────────────────────────
    /// Track file cache (LRU, persisted to `~/.cache/ratune/`).
    pub cache: crate::cache::TrackCache,
    /// On-disk lyrics cache (`~/.cache/ratune/lyrics/`).
    lyrics_disk_cache: crate::lyrics_cache::LyricsDiskCache,
    /// Monotonically increasing counter for background download tasks.
    /// Incremented on every `play_current()` call. Background tasks discard
    /// their result if the gen has advanced since they were spawned.
    prefetch_gen: Arc<AtomicU64>,

    // ── Help popup (Feature 5.2.1) ────────────────────────────────────────────
    /// Whether the keybind reference popup is open.
    pub help_visible: bool,
    /// Set to `true` when the `i` popup is closed while on the Home tab so the
    /// art strip can be re-rendered on the next frame (same pattern as tab-switch
    /// art restoration).
    pub home_art_needs_redraw: bool,
    /// Timestamp of the last tmux art-strip render; used to batch HomeArt
    /// arrivals so each individual fetch doesn't trigger a full re-transmit.
    pub home_art_last_tmux_render: Option<Instant>,
    /// Last inner rect of the Recently Played block (updated each Home render); drives strip scroll math.
    pub home_recent_albums_inner: Option<Rect>,
    /// After terminal resize, strip caches are cleared only once this instant is reached (debounce).
    pub home_strip_resize_settle: Option<Instant>,
    /// Fingerprint of strip layout; used to avoid re-encoding when resize settles with same thumb grid.
    pub home_strip_layout_key: Option<u64>,

    // ── Lyrics (Feature 5.2) ──────────────────────────────────────────────────
    /// Whether the lyrics overlay is currently visible (NowPlaying tab only).
    pub lyrics_visible: bool,
    /// Cached lyrics: `(song_id, lines)`. Empty `lines` = server has no lyrics.
    /// `None` = not yet fetched for the current song.
    pub lyrics_cache: Option<(String, Vec<LyricLine>)>,
    /// Scroll offset for unsynced lyrics (manual j/k scrolling).
    pub lyrics_scroll: usize,
    /// True while an async lyrics fetch is in flight.
    pub lyrics_loading: bool,
    /// Monotonic request generation plus song ID for the active lyrics fetch.
    lyrics_request_gen: u64,
    lyrics_request: Option<LyricsRequest>,

    // ── Visualizer (Phase 7) ──────────────────────────────────────────────────
    /// Shared ring buffer of the latest decoded f32 audio samples (max 4096).
    /// Written by the audio thread via SampleTap; read here to drive the FFT.
    pub sample_buffer: SampleBuffer,
    /// Smoothed, normalized frequency bands for the visualizer (0.0–1.0, len=32).
    pub spectrum_bands: Vec<f32>,
    /// Recent time-domain samples for waveform visualizer (roughly -1.0..1.0).
    pub waveform: Vec<f32>,
    /// Whether the spectrum visualizer overlay is currently visible.
    pub visualizer_visible: bool,
    /// FFT planner. Cached across frames for efficiency.
    pub fft_planner: rustfft::FftPlanner<f32>,
    /// Last time we updated spectrum/waveform (FPS throttling).
    pub visualizer_last_tick: Option<Instant>,

    // ── Home tab state (Phase 6.3) ───────────────────────────────────────────
    /// Cached display data for the Home tab; refreshed on tab entry.
    pub home: HomeState,
    /// When `Some(name)`, the Browser tab will pre-select the artist with this
    /// name on the next render pass, then clear the field.
    pub pending_artist_select: Option<String>,

    // ── Playlist overlay (Phase 8) ────────────────────────────────────────────
    pub playlist_overlay: PlaylistOverlay,
    pub favorites_overlay: FavoritesOverlay,
    pub server_search_overlay: ServerSearchOverlay,
    /// Last `getStarred2` payload; re-applied when browse caches load after startup.
    server_starred: Option<ratune_subsonic::Starred2>,
    /// Unix seconds when the on-disk favorites snapshot was last refreshed.
    favorites_snapshot_refreshed_at: Option<u64>,
    /// Floating picker for "add track to playlist" (None when not open).
    pub playlist_picker: Option<PlaylistPicker>,
    /// Transient status message shown in the status bar. Second element is when
    /// the message should be cleared (`Instant::now() >= deadline`).
    pub status_flash: Option<(String, Instant)>,

    /// Last measured height (inner rows) of the queue list; used when clamping scroll outside render.
    pub queue_viewport_rows: usize,
    /// Next queue paint should center [`QueueState::selection`] in the viewport.
    pub(crate) queue_recenter_selection: bool,
    /// Last measured inner height of each Browse column list (page up/down).
    pub browser_list_viewport_rows: usize,
    /// Saw a lone `g`; next `g` dispatches go-to-top (vim-style `gg`).
    pub pending_gg: bool,
    /// Confirmation prompt for expensive actions (e.g. full library index refresh).
    pub pending_global_confirm: Option<GlobalConfirm>,
    /// First visible line index inside the help popup (scroll).
    pub help_scroll: usize,
    /// Last list click for timed double-click detection.
    pub(crate) last_mouse_click: Option<(Instant, crate::mouse_click::MouseClickTarget)>,
    /// Debounced `getPlaylist` after scrolling the playlist list.
    playlist_tracks_fetch_deadline: Option<Instant>,

    // ── Play history (Phase 6.1) ──────────────────────────────────────────────
    /// Persistent play history (loaded on startup, saved on quit).
    pub history: crate::history::PlayHistory,
    /// Reset to `false` on every `TrackStarted`; set to `true` once the
    /// scrobble threshold (50% or 30 s, whichever is shorter) is crossed.
    pub play_recorded: bool,
    /// Unix seconds when the current track began playing (Audioscrobbler timestamp).
    track_started_at: Option<i64>,
    /// True once the current track has been submitted to Last.fm / Libre.fm.
    audioscrobbler_scrobbled: bool,
    /// Authenticated Audioscrobbler client when `[scrobble].enabled` is configured.
    scrobble_client: Option<ratune_scrobble::AudioscrobblerClient>,
    /// Failed scrobbles persisted for retry when offline.
    pub scrobble_queue: crate::scrobble_queue::ScrobbleQueue,
    scrobble_queue_path: std::path::PathBuf,
    /// Show a ✓ on the status bar until this instant after a successful scrobble.
    scrobble_ok_until: Option<Instant>,

    // ── Dynamic accent (Feature 5.1) ──────────────────────────────────────────
    /// Dominant colour extracted from the current track's album art.
    /// `None` = no art / no suitable colour found.
    pub dynamic_accent: Option<Color>,
    /// Currently displayed accent. Interpolates toward `dynamic_accent` over 400 ms.
    /// Initialised to `theme.accent`; updated each render tick.
    pub accent_current: Color,
    /// Accent value at the start of the current transition.
    accent_lerp_from: Color,
    /// Target accent for the current transition.
    accent_target: Color,
    /// When the current colour transition started. `None` = no active transition.
    pub accent_transition_start: Option<Instant>,

    /// Linux: MPRIS D-Bus session registration and shared playback snapshot.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub mpris: Option<crate::mpris::MprisLink>,

    /// Set after alternate screen when `album_art_backend = ratatui-image` and the probe succeeds.
    pub art_picker: Option<ratatui_image::picker::Picker>,
    /// Now Playing album art. Encode runs on `ratatui_resize` worker thread (`ThreadProtocol`).
    pub np_art_state: Option<ThreadProtocol>,
    /// Worker queue for `ResizeRequest` (Now Playing only; home strip stays on-thread for now).
    pub ratatui_resize_tx: Option<Sender<ResizeRequest>>,
    pub ratatui_resize_rx: Option<Receiver<Result<ResizeResponse, ratatui_image::errors::Errors>>>,
    /// `(bytes_digest, inner_w, inner_h)`. Rebuild when pixels or art `Rect` change.
    pub np_art_prep_key: Option<(u64, u16, u16)>,
    /// Home art strip: one protocol state per `album_id`.
    pub home_strip_art: HashMap<String, ratatui_image::protocol::StatefulProtocol>,
    /// Last thumbnail cell size per album. Rebuild strip slot when layout resizes.
    pub home_strip_last_cells: HashMap<String, (u16, u16)>,
    /// Decoded home strip covers. Avoids JPEG decode on every ratatui frame (Sixel path).
    pub home_strip_decoded: HashMap<String, DynamicImage>,
    /// Cached resize + zlib for Now Playing Kitty APC (built once per cover + placement).
    pub np_kitty_prepared: Option<crate::ui::kitty_art::NpKittyPrepared>,
}

impl App {
    /// Startup Subsonic `ping` succeeded. When false, skip remote work so failures are
    /// not logged to stderr and corrupt the alternate-screen TUI.
    fn remote_available(&self) -> bool {
        self.server_reachable
    }

    /// Server name for status-bar and warning text: the configured alias when set,
    /// otherwise the URL without its scheme. Keeps full URLs (and anything that
    /// could carry credentials) out of user-visible messages.
    pub fn server_label(&self) -> String {
        if let Some(alias) = self
            .config
            .server_alias
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return alias.to_string();
        }
        self.config
            .subsonic_url
            .trim_start_matches("http://")
            .trim_start_matches("https://")
            .trim_end_matches('/')
            .to_string()
    }

    pub fn new(config: Config) -> Result<Self> {
        #[cfg(unix)]
        {
            Self::new_with_mode(config, PlayerMode::Local, None)
        }
        #[cfg(not(unix))]
        {
            Self::new_with_mode(config, PlayerMode::Local)
        }
    }

    pub(crate) fn new_with_mode(
        config: Config,
        mode: PlayerMode,
        #[cfg(unix)] client: Option<crate::daemon::ClientIo>,
    ) -> Result<Self> {
        let subsonic = SubsonicClient::new(
            &config.subsonic_url,
            &config.subsonic_user,
            &config.subsonic_pass,
        )?
        .with_auth_mode(config.subsonic_auth);
        let (library_tx, library_rx) = mpsc::channel(64);
        #[cfg(unix)]
        let (player_tx, player_rx, player_join, sample_buffer, daemon_ctrl) = match client {
            Some(io) => {
                let (dummy_tx, _dummy_rx) = std_mpsc::channel();
                (dummy_tx, io.event_rx, None, io.sample_buffer, Some(io.ctrl))
            }
            None => {
                let (tx, rx, join, samples) = spawn_player();
                if mode != PlayerMode::Client {
                    let _ = tx.send(PlayerCommand::SetVolume(
                        config.default_volume as f32 / 100.0,
                    ));
                }
                (tx, rx, Some(join), samples, None)
            }
        };
        #[cfg(not(unix))]
        let (player_tx, player_rx, player_join, sample_buffer) = {
            let (tx, rx, join, samples) = spawn_player();
            let _ = tx.send(PlayerCommand::SetVolume(
                config.default_volume as f32 / 100.0,
            ));
            (tx, rx, Some(join), samples)
        };
        let keybinds = Keybinds::from_section(&config.keybinds);
        let theme = Theme::from_section(&config.theme);
        let static_accent = theme.accent;
        let lyrics_visible = config.lyrics_visible;
        let visualizer_visible = config.visualizer_visible;
        let track_cache =
            crate::cache::TrackCache::load(config.cache_enabled, config.cache_max_size_gb);
        let lyrics_disk_cache = crate::lyrics_cache::LyricsDiskCache::load();
        let (library_index_tracks, library_index_refreshed_at, library_index_disc_titles) =
            if mode == PlayerMode::Daemon {
                (Vec::new(), None, HashMap::new())
            } else {
                let index_path = config.resolved_library_index_path();
                match crate::library_index::load(&index_path) {
                    Some(f) => (f.tracks, Some(f.refreshed_at_unix), f.disc_titles),
                    None => (Vec::new(), None, HashMap::new()),
                }
            };
        let library_index_by_id = crate::library_index::index_by_id(&library_index_tracks);
        let browser_browse_mode = match config.browse_mode {
            BrowseMode::Genre => BrowseMode::Genre,
            BrowseMode::Albums => BrowseMode::Albums,
            BrowseMode::Files if config.browse_folder_navigation => BrowseMode::Files,
            BrowseMode::Files | BrowseMode::Artists => BrowseMode::Artists,
        };
        let use_flat_albums = browser_browse_mode == BrowseMode::Albums;
        let scrobble_client = config.audioscrobbler_client();
        let scrobble_queue_path = crate::scrobble_queue::scrobble_queue_path();
        let scrobble_queue = crate::scrobble_queue::ScrobbleQueue::load(&scrobble_queue_path)
            .unwrap_or_else(|e| {
                eprintln!("warn: could not load scrobble queue: {e:#}");
                crate::scrobble_queue::ScrobbleQueue::default()
            });
        let mut library = LibraryState::default();
        library.use_flat_albums = use_flat_albums;
        let mut app = Self {
            active_tab: Tab::Home,
            browser_focus: if use_flat_albums {
                BrowserColumn::Albums
            } else {
                BrowserColumn::Artists
            },
            library,
            radio: RadioState::default(),
            np_pane_focus: NowPlayingPaneFocus::Queue,
            folders: FolderBrowseState::default(),
            queue: QueueState {
                loop_enabled: config.queue_loop,
                consume: config.queue_consume,
                ..QueueState::default()
            },
            shuffle_mode: false,
            playback: PlaybackState::default(),
            subsonic: Arc::new(subsonic),
            server_reachable: true,
            last_connectivity_probe: None,
            library_rx,
            library_tx,
            player_tx,
            player_rx,
            player_join,
            player_mode: mode,
            #[cfg(unix)]
            daemon_ctrl,
            config,
            browser_browse_mode,
            album_list_sort: crate::library_index::AlbumListSort::Newest,
            should_quit: false,
            stop_daemon_on_quit: false,
            search_mode: SearchMode::default(),
            search_filter: None,
            search_filter_column: None,
            search_filter_before_edit: None,
            kitty_supported: false,
            in_tmux: false,
            tmux_status_offset: 0,
            cell_px: None,
            visualizer_gradient_rgb_cache: None,
            art_cache: None,
            art_cache_fingerprint: None,
            art_cache_decoded: None,
            home_art_cache: HashMap::new(),
            home_art_loading: HashSet::new(),
            home_strip_thumb_prepared: HashMap::new(),
            keybinds,
            theme,
            play_gen: 0,
            playback_from_cache: None,
            gapless_cached_song_id: None,
            streamed_songs: VecDeque::new(),
            library_index_tracks,
            library_index_by_id,
            library_index_disc_titles,
            library_index_refreshed_at,
            library_index_saved_at: library_index_refreshed_at,
            index_browse: None,
            offline_browse: None,
            browse_album_fetches: HashMap::new(),
            browse_track_fetches: HashMap::new(),
            startup_ping_pending: false,
            startup_auth_error: None,
            library_index_refreshing: false,
            library_index_refresh_started: None,
            library_server_append_fetching: false,
            library_server_append_started: None,
            cache: track_cache,
            lyrics_disk_cache,
            prefetch_gen: Arc::new(AtomicU64::new(0)),
            help_visible: false,
            home_art_needs_redraw: false,
            home_art_last_tmux_render: None,
            home_recent_albums_inner: None,
            home_strip_resize_settle: None,
            home_strip_layout_key: None,
            home: HomeState::default(),
            pending_artist_select: None,
            playlist_overlay: PlaylistOverlay::default(),
            favorites_overlay: FavoritesOverlay::default(),
            server_search_overlay: ServerSearchOverlay::default(),
            server_starred: None,
            favorites_snapshot_refreshed_at: None,
            playlist_picker: None,
            status_flash: None,
            queue_viewport_rows: 12,
            queue_recenter_selection: false,
            browser_list_viewport_rows: 12,
            pending_gg: false,
            pending_global_confirm: None,
            help_scroll: 0,
            last_mouse_click: None,
            playlist_tracks_fetch_deadline: None,
            history: crate::history::PlayHistory::default(),
            play_recorded: false,
            track_started_at: None,
            audioscrobbler_scrobbled: false,
            scrobble_client,
            scrobble_queue,
            scrobble_queue_path,
            scrobble_ok_until: None,
            lyrics_visible,
            lyrics_cache: None,
            lyrics_scroll: 0,
            lyrics_loading: false,
            lyrics_request_gen: 0,
            lyrics_request: None,
            sample_buffer,
            spectrum_bands: vec![0.0; 32],
            waveform: Vec::new(),
            visualizer_visible,
            fft_planner: rustfft::FftPlanner::new(),
            visualizer_last_tick: None,
            dynamic_accent: None,
            accent_current: static_accent,
            accent_lerp_from: static_accent,
            accent_target: static_accent,
            accent_transition_start: None,
            art_picker: None,
            np_art_state: None,
            ratatui_resize_tx: None,
            ratatui_resize_rx: None,
            np_art_prep_key: None,
            home_strip_art: HashMap::new(),
            home_strip_last_cells: HashMap::new(),
            home_strip_decoded: HashMap::new(),
            np_kitty_prepared: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            mpris: None,
        };
        app.load_persisted_favorites();
        if !app.config.radio_enabled {
            app.close_radio_picker();
            app.np_pane_focus = NowPlayingPaneFocus::Queue;
        }
        Ok(app)
    }

    pub(crate) fn is_player_client(&self) -> bool {
        self.player_mode == PlayerMode::Client
    }

    pub(crate) fn is_player_daemon(&self) -> bool {
        self.player_mode == PlayerMode::Daemon
    }

    /// Keep the daemon alive after the TUI exits: a track is loaded, and the
    /// user did not request a hard quit (`quit_stop` / Ctrl+q).
    pub(crate) fn keep_background_daemon(&self) -> bool {
        self.player_mode == PlayerMode::Client
            && self.playback.player_loaded
            && !self.stop_daemon_on_quit
    }

    pub(crate) fn send_player(&self, cmd: PlayerCommand) {
        #[cfg(unix)]
        if self.player_mode == PlayerMode::Client {
            if let Some(ctrl) = &self.daemon_ctrl {
                use crate::daemon::ClientMessage;
                let msg = match &cmd {
                    PlayerCommand::Pause => ClientMessage::Pause,
                    PlayerCommand::Resume => ClientMessage::Resume,
                    PlayerCommand::Stop => ClientMessage::Stop,
                    PlayerCommand::Seek(d) => ClientMessage::SeekMs(d.as_millis() as u64),
                    PlayerCommand::SetVolume(v) => {
                        ClientMessage::SetVolume((v.clamp(0.0, 1.0) * 100.0).round() as u8)
                    }
                    PlayerCommand::PlayUrl { .. } | PlayerCommand::PlayCached { .. } => {
                        let _ = ctrl.msg_tx.send(ClientMessage::SyncSession(
                            crate::daemon::SessionSnapshot::from_app(self),
                        ));
                        ClientMessage::PlayNow
                    }
                    PlayerCommand::PlayLiveStream { url, .. } => ClientMessage::PlayLive {
                        url: url.clone(),
                        song: self.playback.current_song.clone().unwrap_or_else(|| {
                            Self::song_from_radio_station(&InternetRadioStation {
                                id: String::new(),
                                name: "Radio".into(),
                                stream_url: url.clone(),
                                home_page_url: None,
                                cover_art: None,
                            })
                        }),
                    },
                    PlayerCommand::EnqueueNext { .. }
                    | PlayerCommand::EnqueueNextCached { .. }
                    | PlayerCommand::Quit => return,
                };
                let _ = ctrl.msg_tx.send(msg);
            }
            return;
        }
        let _ = self.player_tx.send(cmd);
    }

    /// Returns true when a snapshot was applied (a redraw is needed).
    #[cfg(unix)]
    pub(crate) fn drain_daemon_snapshots(&mut self) -> bool {
        let mut last = None;
        if let Some(ctrl) = &mut self.daemon_ctrl {
            while let Some(snap) = ctrl.try_recv_snapshot() {
                last = Some(snap);
            }
        }
        let Some(snap) = last else {
            return false;
        };
        self.apply_daemon_snapshot(snap, true);
        let fp = crate::daemon::SessionSnapshot::from_app(self).fingerprint();
        if let Some(ctrl) = &mut self.daemon_ctrl {
            ctrl.note_fingerprint(fp);
        }
        true
    }

    #[cfg(unix)]
    pub(crate) fn flush_daemon_session(&mut self) {
        let snap = crate::daemon::SessionSnapshot::from_app(self);
        if let Some(ctrl) = &mut self.daemon_ctrl {
            ctrl.flush_if_changed(snap);
        }
    }

    #[cfg(unix)]
    pub(crate) fn daemon_shutdown(&self) {
        if let Some(ctrl) = &self.daemon_ctrl {
            ctrl.send(crate::daemon::ClientMessage::Shutdown);
        }
    }

    /// Apply a session snapshot. `apply_progress` copies elapsed/total (TUI following the daemon).
    pub(crate) fn apply_daemon_snapshot(
        &mut self,
        snap: crate::daemon::SessionSnapshot,
        apply_progress: bool,
    ) {
        let prev_id = self.playback.current_song.as_ref().map(|s| s.id.clone());
        let following = self.queue.selection_follows_playhead();
        self.queue.songs = snap.songs;
        self.queue.cursor = snap.cursor;
        if following {
            self.queue.selection = self.queue.cursor;
        }
        self.queue.clamp_indices();
        if following {
            self.queue.selection = self.queue.cursor;
        }
        self.queue.loop_enabled = snap.loop_enabled;
        self.queue.consume = snap.consume;
        self.queue.shuffle_active = snap.shuffle_active;
        self.queue.pre_shuffle_order = snap.pre_shuffle_order;
        self.queue
            .scroll_clamp_selection_visible(self.queue_viewport_rows.max(1));
        self.config.default_volume = snap.volume.min(100);
        self.np_pane_focus = snap.np_pane_focus;
        self.playback.current_song = snap.current_song;
        self.playback.paused = snap.paused;
        self.playback.player_loaded = snap.player_loaded;
        if apply_progress {
            self.playback.elapsed = Duration::from_millis(snap.elapsed_ms);
            self.playback.total = snap.total_ms.map(Duration::from_millis);
        }
        if self.player_mode == PlayerMode::Client && apply_progress {
            let new_id = self.playback.current_song.as_ref().map(|s| s.id.as_str());
            if prev_id.as_deref() != new_id {
                self.playback.replay_gain_mode = snap.replay_gain_mode;
                self.playback.replay_gain = snap.replay_gain;
                self.client_on_song_changed();
            }
        }
    }

    fn client_on_song_changed(&mut self) {
        let Some(song) = self.playback.current_song.clone() else {
            self.apply_dynamic_accent(None);
            return;
        };
        if Self::is_radio_song(&song) {
            let station = match &self.radio.stations {
                LoadingState::Loaded(stations) => {
                    Self::radio_station_for_song(&song, stations).cloned()
                }
                _ => None,
            };
            if let Some(station) = station {
                let cache_key = station.art_cache_key();
                let needs_fetch = self
                    .art_cache
                    .as_ref()
                    .map(|(cached_id, _)| cached_id != &cache_key)
                    .unwrap_or(true);
                if needs_fetch {
                    self.apply_dynamic_accent(None);
                    self.fetch_radio_station_art(&station);
                } else if self.art_cache_decoded.is_some() {
                    let accent = self.accent_from_art_cache();
                    self.apply_dynamic_accent(accent);
                }
            }
            return;
        }
        let cover_id = song.cover_art.clone();
        if let Some(ref cid) = cover_id {
            let needs_fetch = self
                .art_cache
                .as_ref()
                .map(|(cached_id, _)| cached_id != cid)
                .unwrap_or(true);
            if needs_fetch {
                self.apply_dynamic_accent(None);
                self.fetch_cover_art(cid.clone());
            } else if self.art_cache.is_some() {
                let accent = self.accent_from_art_cache();
                self.apply_dynamic_accent(accent);
            }
        } else {
            self.apply_dynamic_accent(None);
        }
        if self.should_fetch_lyrics() {
            let cached_for_song = self
                .lyrics_cache
                .as_ref()
                .map(|(id, _)| id == &song.id)
                .unwrap_or(false);
            if !cached_for_song {
                self.fetch_lyrics(
                    song.id.clone(),
                    song.artist.clone().unwrap_or_default(),
                    song.title.clone(),
                    song.album.clone().unwrap_or_default(),
                );
            }
        }
    }

    pub(crate) fn play_current_from_daemon(&mut self) {
        self.play_current_local();
    }

    pub(crate) fn play_live_from_daemon(&mut self, url: String, song: ratune_subsonic::Song) {
        self.play_gen += 1;
        self.prefetch_gen.fetch_add(1, Ordering::Release);
        self.playback.current_song = Some(song);
        self.np_pane_focus = NowPlayingPaneFocus::Radio;
        self.playback.player_loaded = true;
        self.playback.paused = false;
        self.playback.elapsed = Duration::ZERO;
        self.playback.total = None;
        let gen = self.play_gen;
        let _ = self
            .player_tx
            .send(PlayerCommand::PlayLiveStream { url, gen });
    }

    /// Restore the on-disk favorites snapshot into browse caches (offline-capable).
    fn load_persisted_favorites(&mut self) {
        let path = crate::favorites_cache::default_path();
        let Some((starred, refreshed_at)) = crate::favorites_cache::load(&path) else {
            return;
        };
        self.favorites_snapshot_refreshed_at = Some(refreshed_at);
        self.server_starred = Some(starred.clone());
        self.sync_from_server_starred(&starred, false);
    }

    /// `album_art_backend = "kitty-apc"`: Kitty APC post-draw path is active.
    pub fn kitty_apc_graphics_ready(&self) -> bool {
        matches!(self.config.album_art_backend, AlbumArtBackend::KittyApc) && self.kitty_supported
    }

    /// `ratatui-image` picker initialized (terminal query succeeded).
    pub fn ratatui_art_ready(&self) -> bool {
        matches!(self.config.album_art_backend, AlbumArtBackend::RatatuiImage)
            && self.art_picker.is_some()
    }

    /// Picker chose Kitty graphics. Use the same post-draw APC path as `kitty_art`, not `StatefulImage`.
    ///
    /// ratatui-image's in-buffer Kitty backend can re-encode pathologically; our hand-rolled APC is
    /// battle-tested for this app.
    pub fn ratatui_uses_kitty_apc(&self) -> bool {
        self.ratatui_art_ready()
            && self
                .art_picker
                .as_ref()
                .is_some_and(|p| matches!(p.protocol_type(), ProtocolType::Kitty))
    }

    /// Any path that draws album art via Kitty APC **after** `terminal.draw` (`kitty-apc` or ratatui-image on Kitty).
    pub fn kitty_apc_overlay_active(&self) -> bool {
        self.kitty_apc_graphics_ready() || self.ratatui_uses_kitty_apc()
    }

    /// `Resize` mode for `ratatui-image` [`StatefulImage`] (Sixel / halfblocks / iTerm2, not Kitty APC).
    ///
    /// [`Resize::Fit`] caps the raster to the **source** pixel size, then pads the cell area with the
    /// background colour. Common Sixel symptom: empty bands on the bottom/right. [`Resize::Scale`]
    /// upscales after our `art_prepare` budget so the image fills the allocated cells (still
    /// letterboxed if aspect ratios differ, but much less dead space).
    pub fn ratatui_stateful_resize(&self) -> Resize {
        Resize::Scale(Some(FilterType::Triangle))
    }

    /// Home strip: bitmap is exact super-res cell size after crop (`prepare_art_image_for_strip`).
    pub fn ratatui_stateful_resize_strip(&self) -> Resize {
        Resize::Scale(Some(FilterType::Triangle))
    }

    /// Visible album slots in the Recently Played strip (fixed-size thumbs, 1–2 rows).
    pub fn home_album_strip_visible_count(&self) -> usize {
        use crate::ui::kitty_art::art_strip_layout;
        const FALLBACK: usize = 12;
        self.home_recent_albums_inner
            .map(|inner| {
                art_strip_layout(inner.width, inner.height)
                    .total_visible
                    .max(1)
            })
            .unwrap_or(FALLBACK)
    }

    /// Home strip should use graphics (either backend), and the help overlay is closed.
    pub fn home_strip_graphics_wanted(&self, help_visible: bool) -> bool {
        self.config.home_recent_albums_show_art
            && !help_visible
            && (self.kitty_apc_graphics_ready() || self.ratatui_art_ready())
    }

    /// Decode the current cover once and cache in `art_cache_decoded`.
    pub fn ensure_art_cache_decoded(&mut self) -> bool {
        if !self.np_art_cache_matches() {
            return false;
        }
        let Some(fp) = self.art_cache_fingerprint else {
            return false;
        };
        if self
            .art_cache_decoded
            .as_ref()
            .is_some_and(|(cached_fp, _)| *cached_fp == fp)
        {
            return true;
        }
        let Some((_, bytes)) = self.art_cache.as_ref() else {
            self.art_cache_decoded = None;
            return false;
        };
        match image::load_from_memory(bytes) {
            Ok(img) => {
                self.art_cache_decoded = Some((fp, img));
                true
            }
            Err(_) => {
                self.art_cache_decoded = None;
                false
            }
        }
    }

    /// Build or reuse Kitty APC zlib/base64 for the current cover at `placement`.
    pub fn ensure_np_kitty_prepared(
        &mut self,
        placement: Rect,
        font: (u16, u16),
    ) -> Option<&crate::ui::kitty_art::NpKittyPrepared> {
        let fp = self.art_cache_fingerprint?;
        if !self.ensure_art_cache_decoded() {
            self.np_kitty_prepared = None;
            return None;
        }
        if self
            .np_kitty_prepared
            .as_ref()
            .is_some_and(|p| p.matches(fp, placement))
        {
            return self.np_kitty_prepared.as_ref();
        }
        let img = &self.art_cache_decoded.as_ref()?.1;
        let prepared = crate::ui::kitty_art::NpKittyPrepared::build(img, fp, placement, font)?;
        self.np_kitty_prepared = Some(prepared);
        self.np_kitty_prepared.as_ref()
    }

    /// Accent from cached cover pixels when available, else decode from bytes.
    fn accent_from_art_cache(&self) -> Option<Color> {
        if !self.np_art_cache_matches() {
            return None;
        }
        if let Some((_, img)) = self.art_cache_decoded.as_ref() {
            return extract_accent_from_image(img);
        }
        let (_, bytes) = self.art_cache.as_ref()?;
        extract_accent(bytes)
    }

    /// Cover art id for the track shown in now playing (`Song::cover_art`).
    #[must_use]
    pub fn expected_cover_art_id(&self) -> Option<&str> {
        self.playback.current_song.as_ref()?.cover_art.as_deref()
    }

    /// True when `art_cache` belongs to the current now-playing track (not a stale queue fetch).
    #[must_use]
    pub fn np_art_cache_matches(&self) -> bool {
        matches!(
            (self.expected_cover_art_id(), self.art_cache.as_ref()),
            (Some(expected), Some((cached, _))) if expected == cached.as_str()
        )
    }

    /// Drop now-playing cover bytes and ratatui/kitty prep state (e.g. switching to radio).
    pub fn clear_now_playing_art_cache(&mut self) {
        self.art_cache = None;
        self.art_cache_fingerprint = None;
        self.art_cache_decoded = None;
        self.clear_np_ratatui_art_state();
    }

    /// Drop all `ratatui-image` protocol state (tab switch, help overlay, fzf suspend, …).
    pub fn clear_ratatui_art_state(&mut self) {
        self.np_art_state = None;
        self.np_art_prep_key = None;
        self.np_kitty_prepared = None;
        self.home_strip_art.clear();
        self.home_strip_last_cells.clear();
        self.home_strip_decoded.clear();
        self.home_strip_layout_key = None;
        self.home_strip_resize_settle = None;
    }

    /// Now Playing ratatui art only (terminal resize before debounced strip invalidation).
    pub fn clear_np_ratatui_art_state(&mut self) {
        self.np_art_state = None;
        self.np_art_prep_key = None;
        self.np_kitty_prepared = None;
    }

    pub fn schedule_home_strip_resize_invalidate(&mut self) {
        self.home_strip_resize_settle = Some(Instant::now() + Duration::from_millis(200));
    }

    /// Call after `terminal.draw` when Home may be visible. Debounces strip re-encode on resize.
    /// Returns true when the strip state was cleared (a redraw is needed).
    pub fn apply_home_strip_resize_settle(&mut self) -> bool {
        if !take_expired(&mut self.home_strip_resize_settle, Instant::now()) {
            return false;
        }
        if self.active_tab != Tab::Home {
            return false;
        }
        let Some(inner) = self.home_recent_albums_inner else {
            return false;
        };
        use crate::ui::kitty_art::{art_strip_layout, strip_layout_key};
        let layout = art_strip_layout(inner.width, inner.height);
        let key = strip_layout_key(inner, &layout);
        if self.home_strip_layout_key == Some(key) {
            return false;
        }
        let prev = self.home_strip_layout_key;
        self.home_strip_layout_key = Some(key);
        let need_clear = prev.map_or(
            !self.home_strip_art.is_empty() || !self.home_strip_thumb_prepared.is_empty(),
            |old| old != key,
        );
        if !need_clear {
            return false;
        }
        self.home_strip_art.clear();
        self.home_strip_last_cells.clear();
        self.home_strip_decoded.clear();
        self.home_strip_thumb_prepared.clear();
        if self.kitty_apc_overlay_active() {
            let _ = crate::ui::kitty_art::clear_art_strip(self.in_tmux);
        }
        self.home_art_needs_redraw = true;
        true
    }

    /// Match Kitty APC clears on tab navigation: NP overlay always; Home strip when leaving Home.
    ///
    /// For **non-Kitty** `ratatui-image` (Sixel, etc.) we **do not** drop `StatefulProtocol` /
    /// `ThreadProtocol` here: clearing forces a full re-encode on every tab visit and is very slow
    /// in Foot. The next frame’s ratatui draw covers those cells; if a terminal leaves stray
    /// graphics, resize/fzf/focus still clear state.
    fn clear_art_on_tab_switch(&mut self) {
        if self.kitty_apc_overlay_active() {
            let _ = crate::ui::kitty_art::clear_image(self.in_tmux);
            if self.active_tab == Tab::Home {
                let _ = crate::ui::kitty_art::clear_art_strip(self.in_tmux);
            }
        }
    }

    // ── Accent colour helpers ─────────────────────────────────────────────────

    /// The accent colour to use at render time.
    /// Returns `accent_current` (the OKLab-interpolated value) when dynamic
    /// mode is on, otherwise the static configured accent.
    pub fn accent(&self) -> Color {
        // Pass `accent_current` as the dynamic value. `effective_accent`
        // uses it when `theme.dynamic` is true, else falls back to static accent.
        self.theme.effective_accent(if self.theme.dynamic {
            Some(self.accent_current)
        } else {
            None
        })
    }

    /// Read from the sample buffer and compute FFT bands if the visualizer is on.
    /// Call once per render tick before `terminal.draw()`.
    pub fn tick_visualizer(&mut self) {
        if !self.visualizer_visible {
            return;
        }
        // FPS throttling: reuse last computed values if we're drawing faster than desired.
        let fps = self.config.visualizer_fps.max(1) as f32;
        let min_dt = Duration::from_secs_f32(1.0 / fps);
        if let Some(last) = self.visualizer_last_tick {
            if last.elapsed() < min_dt {
                return;
            }
        }
        self.visualizer_last_tick = Some(Instant::now());

        let samples = match self.sample_buffer.lock() {
            Ok(g) => g.clone(),
            Err(_) => return,
        };
        let vtype = self.config.visualizer_type.trim().to_lowercase();
        let gain_db = self.config.visualizer_gain_db;
        match vtype.as_str() {
            "wave" => {
                // Take a recent slice (renderer bins/averages per column).
                let take = samples.len().clamp(16, 2048);
                let start = samples.len().saturating_sub(take);
                let amp = 10.0f32.powf(gain_db / 20.0);
                self.waveform = samples
                    .iter()
                    .skip(start)
                    .map(|&s| (s * amp).clamp(-1.0, 1.0))
                    .collect();
            }
            _ => {
                let new_bands = crate::visualizer::compute_bands(
                    &samples,
                    &mut self.fft_planner,
                    &self.spectrum_bands,
                    32,
                    Some(self.config.visualizer_fft_size),
                    gain_db,
                );
                self.spectrum_bands = new_bands;
            }
        }
    }

    /// Returns true while a colour transition is in progress.
    pub fn accent_transition_active(&self) -> bool {
        self.accent_transition_start.is_some()
    }

    /// Call once per render tick to advance the colour interpolation.
    pub fn tick_accent_transition(&mut self) {
        if let Some(start) = self.accent_transition_start {
            let t = start.elapsed().as_secs_f32() / 0.4;
            if t >= 1.0 {
                self.accent_current = self.accent_target;
                self.accent_transition_start = None;
            } else {
                self.accent_current = lerp_color(self.accent_lerp_from, self.accent_target, t);
            }
        }
    }

    /// Set the dynamic accent, kicking off a transition if dynamic mode is on.
    fn apply_dynamic_accent(&mut self, color: Option<Color>) {
        self.dynamic_accent = color;
        if self.theme.dynamic {
            let target = color.unwrap_or(self.theme.accent);
            if target != self.accent_target {
                self.accent_lerp_from = self.accent_current;
                self.accent_target = target;
                self.accent_transition_start = Some(Instant::now());
            }
        }
    }

    // ── Home tab data refresh ─────────────────────────────────────────────────

    /// Populate `self.home` from play history.  Called on every entry to the
    /// Home tab (GoToHome, SwitchTab landing, SwitchTabReverse landing).
    pub fn refresh_home_data(&mut self) {
        let old_album_ids: Vec<String> = self
            .home
            .recent_albums
            .iter()
            .map(|a| a.album_id.clone())
            .collect();

        // Recent albums: up to 20 unique albums for the art strip.
        self.home.recent_albums = self
            .history
            .recent_albums(20)
            .into_iter()
            .map(|(album_id, album_name, artist_name)| RecentAlbum {
                album_id,
                album_name,
                artist_name,
            })
            .collect();

        let new_album_ids: Vec<String> = self
            .home
            .recent_albums
            .iter()
            .map(|a| a.album_id.clone())
            .collect();

        let album_strip_unchanged = old_album_ids == new_album_ids;
        if album_strip_unchanged {
            // Same albums in the same order. Keep scroll/selection and the Kitty
            // strip CPU cache (`home_strip_thumb_prepared`). Tab switches still clear
            // terminal placements, but redraw reuses zlib without re-decoding covers.
            let max_idx = self.home.recent_albums.len().saturating_sub(1);
            self.home.album_scroll_offset = self.home.album_scroll_offset.min(max_idx);
            self.home.album_selected_index = self.home.album_selected_index.min(max_idx);
        } else {
            self.home.album_scroll_offset = 0;
            self.home.album_selected_index = 0;
        }

        // Drop prepared thumbs for albums no longer in the strip (never blanket-clear:
        // that forced a full decode pipeline on every Home visit).
        let keep_ids: HashSet<String> = self
            .home
            .recent_albums
            .iter()
            .map(|a| a.album_id.clone())
            .collect();
        self.home_strip_thumb_prepared
            .retain(|id, _| keep_ids.contains(id));
        self.home_art_cache.retain(|id, _| keep_ids.contains(id));

        // Recent tracks: last 15 from history (most recent first).
        let total = self.history.records.len();
        let start = total.saturating_sub(15);
        self.home.recent_tracks = self.history.records[start..]
            .iter()
            .cloned()
            .rev()
            .collect();

        // Top 15 artists by play count.
        self.home.top_artists = self.history.top_artists(15);

        // Rediscover: build library artist pairs from loaded state.
        let library_artist_pairs: Vec<(String, String)> =
            if let LoadingState::Loaded(artists) = &self.library.artists {
                artists
                    .iter()
                    .map(|a| (a.id.clone(), a.name.clone()))
                    .collect()
            } else {
                Vec::new()
            };
        self.home.rediscover = self.history.rediscover_artists(15, &library_artist_pairs);

        if !album_strip_unchanged {
            self.home.selected_index = 0;
            self.home.active_section = self.home_sections()[0];
        } else {
            // Lists from history may have changed length while section stayed the same.
            match self.home.active_section {
                HomeSection::RecentTracks => {
                    if self.home.recent_tracks.is_empty() {
                        self.home.selected_index = 0;
                    } else {
                        let m = self.home.recent_tracks.len() - 1;
                        self.home.selected_index = self.home.selected_index.min(m);
                    }
                }
                HomeSection::Rediscover => {
                    if self.home.rediscover.is_empty() {
                        self.home.selected_index = 0;
                    } else {
                        let m = self.home.rediscover.len() - 1;
                        self.home.selected_index = self.home.selected_index.min(m);
                    }
                }
                HomeSection::TopArtists => {
                    if self.home.top_artists.is_empty() {
                        self.home.selected_index = 0;
                    } else {
                        let m = self.home.top_artists.len() - 1;
                        self.home.selected_index = self.home.selected_index.min(m);
                    }
                }
                HomeSection::RecentAlbums
                | HomeSection::RecentlyAdded
                | HomeSection::RecentlyReleased => {}
            }
        }

        // Keep the active section within the configured panels.
        let sections = self.home_sections();
        if !sections.contains(&self.home.active_section) {
            self.home.active_section = sections[0];
            self.home.selected_index = 0;
        }

        // Kick off art fetches for any album not yet cached.
        self.spawn_pending_home_art_fetches();
        // Server album lists load on connect. Retry here only when one is still empty.
        if self.home_server_lists_missing() {
            self.spawn_home_album_list_fetches();
        }
    }

    /// True when a configured server-list panel has no albums yet.
    fn home_server_lists_missing(&self) -> bool {
        self.config.home_panels.iter().any(|p| match p {
            crate::config::HomePanel::RecentlyAdded => self.home.recently_added.is_empty(),
            crate::config::HomePanel::RecentlyReleased => self.home.recently_released.is_empty(),
            _ => false,
        })
    }

    /// Sections corresponding to the configured Home panels, in display order.
    pub fn home_sections(&self) -> [HomeSection; 3] {
        self.config
            .home_panels
            .map(crate::ui::home_tab::home_panel_to_section)
    }

    /// The section before/after the active one, cycling through configured panels.
    pub fn home_section_step(&self, forward: bool) -> HomeSection {
        let sections = self.home_sections();
        let cur = sections
            .iter()
            .position(|s| *s == self.home.active_section)
            .unwrap_or(0);
        let n = sections.len();
        let idx = if forward {
            (cur + 1) % n
        } else {
            (cur + n - 1) % n
        };
        sections[idx]
    }

    /// Album id under the cursor in whichever album-list Home section is active.
    fn home_selected_album_id(&self) -> Option<String> {
        match self.home.active_section {
            HomeSection::RecentAlbums => self
                .home
                .recent_albums
                .get(self.home.album_selected_index)
                .map(|a| a.album_id.clone()),
            HomeSection::RecentlyAdded => self
                .home
                .recently_added
                .get(self.home.selected_index)
                .map(|a| a.album_id.clone()),
            HomeSection::RecentlyReleased => self
                .home
                .recently_released
                .get(self.home.selected_index)
                .map(|a| a.album_id.clone()),
            _ => None,
        }
    }

    /// Stop playback, clear the queue, and fetch+play `album_id`.
    fn play_album_replacing_queue(&mut self, album_id: String) {
        self.queue.songs.clear();
        self.queue.zero_position();
        self.queue.clear_shuffle_state();
        self.send_player(PlayerCommand::Stop);
        self.playback.current_song = None;
        self.playback.elapsed = std::time::Duration::ZERO;
        self.playback.paused = false;
        self.playback.player_loaded = false;
        self.fetch_and_replace_queue_with_album(album_id);
    }

    /// Fetch `getAlbumList2` lists for the Recently Added / Recently Released panels.
    fn spawn_home_album_list_fetches(&mut self) {
        if self.is_player_daemon() || !self.remote_available() {
            return;
        }
        // `newest` is already server-ordered by date added. `byYear` is only
        // year-granular; we re-sort that page by releaseDate, so a larger
        // candidate set is needed when many albums share a year.
        const NEWEST_LIST_SIZE: u32 = 50;
        const BY_YEAR_LIST_SIZE: u32 = 200;
        for panel in self.config.home_panels {
            let released = match panel {
                crate::config::HomePanel::RecentlyAdded => false,
                crate::config::HomePanel::RecentlyReleased => true,
                _ => continue,
            };
            let client = self.subsonic.clone();
            let tx = self.library_tx.clone();
            tokio::spawn(async move {
                let res = if released {
                    // Reversed byYear range = newest year first (Subsonic API).
                    client
                        .get_album_list2("byYear", BY_YEAR_LIST_SIZE, 0, Some(3000), Some(1))
                        .await
                } else {
                    client
                        .get_album_list2("newest", NEWEST_LIST_SIZE, 0, None, None)
                        .await
                };
                match res {
                    Ok(albums) => {
                        let _ = tx
                            .send(LibraryUpdate::HomeAlbumList { released, albums })
                            .await;
                    }
                    // Keep the old list. Do not print: reqwest error text holds the auth token.
                    Err(_) => {}
                }
            });
        }
    }

    /// Spawn home art fetch tasks for albums not yet cached or loading,
    /// up to a maximum of concurrent in-flight fetches (see `MAX_CONCURRENT` below).
    fn spawn_pending_home_art_fetches(&mut self) {
        if !self.remote_available() {
            return;
        }
        const MAX_CONCURRENT: usize = 8;
        let album_ids: Vec<String> = self
            .home
            .recent_albums
            .iter()
            .map(|a| a.album_id.clone())
            .collect();
        let max_px = self.config.home_cover_fetch_max_px;
        for album_id in album_ids {
            if self.home_art_loading.len() >= MAX_CONCURRENT {
                break;
            }
            if self.home_art_cache.contains_key(&album_id) {
                continue;
            }
            if self.home_art_loading.contains(&album_id) {
                continue;
            }
            self.home_art_loading.insert(album_id.clone());
            let client = self.subsonic.clone();
            let tx = self.library_tx.clone();
            tokio::spawn(async move {
                let res = if max_px > 0 {
                    client.get_cover_art_sized(&album_id, max_px).await
                } else {
                    client.get_cover_art(&album_id).await
                };
                match res {
                    Ok(bytes) => {
                        let _ = tx.send(LibraryUpdate::HomeArt { album_id, bytes }).await;
                    }
                    Err(_e) => {
                        let _ = tx
                            .send(LibraryUpdate::HomeArtFetchFailed { album_id })
                            .await;
                    }
                }
            });
        }
    }

    // ── Background fetch helpers ──────────────────────────────────────────────

    fn browse_files(&self) -> bool {
        self.browser_browse_mode == BrowseMode::Files
    }

    fn browse_albums(&self) -> bool {
        self.browser_browse_mode == BrowseMode::Albums
    }

    /// Spawn a task to fetch top-level music folders (file browse mode).
    pub fn fetch_music_folders(&self) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let result = client.get_music_folders().await.map_err(|e| e.to_string());
            let _ = tx.send(LibraryUpdate::MusicFolders(result)).await;
        });
    }

    /// Spawn [`SubsonicClient::browse_folder_listing`] (indexes for library roots, directory API below).
    pub fn fetch_music_directory(&self, id: String) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let result = client
                .browse_folder_listing(&id)
                .await
                .map(|dir| DirectoryListing {
                    name: dir.name,
                    directories: dir
                        .directories
                        .into_iter()
                        .map(|c| (c.id, c.title))
                        .collect(),
                    tracks: dir.songs,
                })
                .map_err(|e| e.to_string());
            let _ = tx.send(LibraryUpdate::MusicDirectory { id, result }).await;
        });
    }

    /// Subsonic cache id for the folder shown in the preview pane from the current left-column selection.
    pub fn folder_preview_source_id(&self) -> Option<String> {
        if !self.browse_files() {
            return None;
        }
        if self.folders.path.is_empty() {
            let roots = match &self.folders.roots {
                LoadingState::Loaded(r) => r,
                _ => return None,
            };
            if roots.is_empty() {
                return None;
            }
            let indices: Vec<usize> =
                if let Some(q) = self.browser_column_filter(BrowserColumn::Artists) {
                    roots
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.name.to_lowercase().contains(q))
                        .map(|(i, _)| i)
                        .collect()
                } else {
                    (0..roots.len()).collect()
                };
            if indices.is_empty() {
                return None;
            }
            let pos = self
                .folders
                .selected_dir
                .unwrap_or(0)
                .min(indices.len() - 1);
            let slot = indices[pos];
            Some(ratune_subsonic::music_library_root_cache_key(
                &roots[slot].id,
            ))
        } else {
            let sel = self.folders.selected_dir.unwrap_or(0);
            if sel == 0 {
                // `..` is highlighted: preview **this** folder (tracks / dirs here), not the parent.
                return self.folders.current_dir_id().map(|id| id.to_string());
            }
            let listing = match self.folders.current_listing()? {
                LoadingState::Loaded(l) => l,
                _ => return None,
            };
            let dir_indices: Vec<usize> =
                if let Some(q) = self.browser_column_filter(BrowserColumn::Artists) {
                    listing
                        .directories
                        .iter()
                        .enumerate()
                        .filter(|(_, (_, name))| name.to_lowercase().contains(q))
                        .map(|(i, _)| i)
                        .collect()
                } else {
                    (0..listing.directories.len()).collect()
                };
            let dir_pos = sel.saturating_sub(1);
            if dir_pos >= dir_indices.len() {
                return None;
            }
            let orig_i = dir_indices[dir_pos];
            Some(listing.directories[orig_i].0.clone())
        }
    }

    pub fn sync_folder_preview_from_left(&mut self) {
        if !self.browse_files() {
            return;
        }
        let Some(pid) = self.folder_preview_source_id() else {
            self.folders.preview_dir_id = None;
            self.folders.preview_selected_row = 0;
            self.folders.tracks_scroll = 0;
            return;
        };
        if self.folders.preview_dir_id.as_deref() != Some(pid.as_str()) {
            self.folders.preview_dir_id = Some(pid.clone());
            self.folders.preview_selected_row = 0;
            self.folders.tracks_scroll = 0;
        }
        if !self.folders.listings.contains_key(&pid) {
            self.folders
                .listings
                .insert(pid.clone(), LoadingState::Loading);
            self.fetch_music_directory(pid);
        }
    }

    fn folder_display_name_for_cache_id(&self, cache_id: &str) -> Option<String> {
        if let Some(fid) = ratune_subsonic::parse_music_library_root_folder_id(cache_id) {
            if let LoadingState::Loaded(roots) = &self.folders.roots {
                if let Some(r) = roots.iter().find(|r| r.id == fid) {
                    return Some(r.name.clone());
                }
            }
        }
        if let Some(LoadingState::Loaded(li)) = self.folders.listings.get(cache_id) {
            let n = li.name.trim();
            if !n.is_empty() {
                return Some(n.to_string());
            }
        }
        None
    }

    fn ensure_left_at_preview_folder(&mut self, preview_key: &str) {
        let max_ops = self.folders.path.len().saturating_add(8).max(16);
        for _ in 0..max_ops {
            let cur = self.folders.current_dir_id().map(|s| s.to_string());
            if cur.as_deref() == Some(preview_key) {
                return;
            }
            match cur {
                None => {
                    let name = self
                        .folder_display_name_for_cache_id(preview_key)
                        .unwrap_or_else(|| "Library".into());
                    self.folder_enter(preview_key.to_string(), name);
                    return;
                }
                Some(cur_id) => {
                    if self.folders.path.len() >= 2 {
                        let parent_id = self.folders.path[self.folders.path.len() - 2].0.clone();
                        if parent_id == preview_key {
                            self.folder_go_up();
                            continue;
                        }
                    }
                    match self.folders.listings.get(&cur_id) {
                        Some(LoadingState::Loaded(listing)) => {
                            if let Some((_, name)) =
                                listing.directories.iter().find(|(id, _)| id == preview_key)
                            {
                                self.folder_enter(preview_key.to_string(), name.clone());
                                continue;
                            }
                        }
                        Some(LoadingState::Loading) => return,
                        Some(LoadingState::NotLoaded) | None => {
                            self.folders
                                .listings
                                .insert(cur_id.clone(), LoadingState::Loading);
                            self.fetch_music_directory(cur_id.clone());
                            return;
                        }
                        Some(LoadingState::Error(_)) => {}
                    }
                    if self.folders.path.len() > 1 {
                        self.folder_go_up();
                        continue;
                    }
                    let name = self
                        .folder_display_name_for_cache_id(preview_key)
                        .unwrap_or_else(|| "...".into());
                    self.folder_enter(preview_key.to_string(), name);
                    return;
                }
            }
        }
    }

    fn folder_enter_preview_child(&mut self, child_id: String, child_name: String) {
        let Some(ref preview_key) = self.folders.preview_dir_id.clone() else {
            return;
        };
        let pk = preview_key.clone();
        self.ensure_left_at_preview_folder(&pk);
        self.folder_enter(child_id, child_name);
    }

    /// Activate the highlighted preview row (enter subdirectory or enqueue track).
    pub fn folder_activate_preview_selection(&mut self) {
        let Some(ref preview_key) = self.folders.preview_dir_id.clone() else {
            return;
        };
        let listing = match self.folders.listings.get(preview_key) {
            Some(LoadingState::Loaded(l)) => l,
            _ => return,
        };
        let rows = folder_preview_rows(listing, self.browser_column_filter(BrowserColumn::Tracks));
        if rows.is_empty() {
            return;
        }
        let row_ix = self
            .folders
            .preview_selected_row
            .min(rows.len().saturating_sub(1));
        match rows[row_ix] {
            FolderPreviewRow::Dir(i) => {
                let (id, name) = listing.directories[i].clone();
                self.folder_enter_preview_child(id, name);
                if self.active_tab == Tab::Browser && self.browse_files() {
                    self.browser_focus = BrowserColumn::Artists;
                }
            }
            FolderPreviewRow::Track(i) => {
                let song = listing.tracks[i].clone();
                let was_empty = self.queue.songs.is_empty();
                self.enqueue_one(song);
                self.play_if_queue_was_empty(was_empty);
            }
        }
    }

    /// Tracks from the folder preview pane for queue bulk-add (`A` / Ctrl+r).
    fn folder_preview_songs_for_queue(&mut self) -> Option<Vec<ratune_subsonic::Song>> {
        self.sync_folder_preview_from_left();
        let id = match self.folders.preview_dir_id.clone() {
            Some(id) => id,
            None => {
                self.flash_status("Select a folder to preview");
                return None;
            }
        };
        let listing = match self.folders.listings.get(&id) {
            Some(LoadingState::Loaded(l)) => l,
            Some(LoadingState::Loading) => {
                self.flash_status_secs("Folder still loading…", 3);
                return None;
            }
            _ => {
                self.flash_status("No tracks in this folder");
                return None;
            }
        };
        let filter = self.browser_column_filter(BrowserColumn::Tracks);
        let mut songs: Vec<ratune_subsonic::Song> = if filter.is_some() {
            folder_preview_rows(listing, filter)
                .into_iter()
                .filter_map(|row| match row {
                    FolderPreviewRow::Track(i) => listing.tracks.get(i).cloned(),
                    FolderPreviewRow::Dir(_) => None,
                })
                .collect()
        } else {
            listing.tracks.clone()
        };
        if songs.is_empty() {
            self.flash_status(if filter.is_some() {
                "No matching tracks"
            } else {
                "No tracks in this folder"
            });
            return None;
        }
        songs.sort_by_key(|s| (s.disc_number.unwrap_or(1), s.track.unwrap_or(0)));
        Some(songs)
    }

    fn flash_queue_replaced(&mut self, added: usize) {
        if added == 1 {
            self.flash_status_secs("Replaced queue with 1 track", 3);
        } else {
            self.flash_status_secs(format!("Replaced queue with {added} tracks"), 3);
        }
    }

    /// Open the **music folder row** using its API `id` (scoped via `getIndexes?musicFolderId=`).
    pub fn folder_enter_music_library_root(
        &mut self,
        music_folder_id: String,
        display_name: String,
    ) {
        let cache_id = ratune_subsonic::music_library_root_cache_key(&music_folder_id);
        self.folder_enter(cache_id, display_name);
    }

    pub fn folder_enter(&mut self, id: String, name: String) {
        self.folders.path.push((id.clone(), name));
        self.folders.dirs_scroll = 0;
        self.folders.tracks_scroll = 0;

        let mut need_fetch = false;
        match self.folders.listings.get(&id) {
            Some(LoadingState::Loaded(listing)) => {
                self.folders.folder_default_row_pending = false;
                let row = folder_left_default_row(
                    listing,
                    self.browser_column_filter(BrowserColumn::Artists),
                );
                self.folders.selected_dir = Some(row);
            }
            Some(LoadingState::Loading) => {
                self.folders.folder_default_row_pending = true;
                self.folders.selected_dir = Some(0);
            }
            Some(LoadingState::NotLoaded) | None => {
                self.folders.folder_default_row_pending = true;
                self.folders.selected_dir = Some(0);
                need_fetch = true;
            }
            Some(LoadingState::Error(_)) => {
                self.folders.folder_default_row_pending = true;
                self.folders.selected_dir = Some(0);
                need_fetch = true;
            }
        }
        if need_fetch {
            self.folders
                .listings
                .insert(id.clone(), LoadingState::Loading);
            self.fetch_music_directory(id);
        }
        self.sync_folder_preview_from_left();
    }

    pub fn folder_go_up(&mut self) {
        if !self.folders.path.pop().is_some() {
            return;
        }
        self.folders.dirs_scroll = 0;
        self.folders.tracks_scroll = 0;

        if self.folders.path.is_empty() {
            self.folders.folder_default_row_pending = false;
            self.sync_folder_preview_from_left();
            return;
        }

        let Some(cur) = self.folders.current_dir_id().map(|s| s.to_string()) else {
            self.folders.folder_default_row_pending = false;
            self.sync_folder_preview_from_left();
            return;
        };

        let mut need_fetch = false;
        match self.folders.listings.get(&cur) {
            Some(LoadingState::Loaded(listing)) => {
                self.folders.folder_default_row_pending = false;
                let row = folder_left_default_row(
                    listing,
                    self.browser_column_filter(BrowserColumn::Artists),
                );
                self.folders.selected_dir = Some(row);
            }
            Some(LoadingState::Loading) => {
                self.folders.folder_default_row_pending = true;
                self.folders.selected_dir = Some(0);
            }
            Some(LoadingState::NotLoaded) | None => {
                self.folders.folder_default_row_pending = true;
                self.folders.selected_dir = Some(0);
                need_fetch = true;
            }
            Some(LoadingState::Error(_)) => {
                self.folders.folder_default_row_pending = true;
                self.folders.selected_dir = Some(0);
                need_fetch = true;
            }
        }
        if need_fetch {
            self.folders
                .listings
                .insert(cur.clone(), LoadingState::Loading);
            self.fetch_music_directory(cur);
        }
        self.sync_folder_preview_from_left();
    }

    /// Enter the highlighted row in the folders column (root, parent, or subfolder).
    pub fn folder_activate_selected_dir(&mut self) {
        if self.folders.path.is_empty() {
            let roots = match &self.folders.roots {
                LoadingState::Loaded(r) => r,
                _ => return,
            };
            let indices: Vec<usize> =
                if let Some(q) = self.browser_column_filter(BrowserColumn::Artists) {
                    roots
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.name.to_lowercase().contains(q))
                        .map(|(i, _)| i)
                        .collect()
                } else {
                    (0..roots.len()).collect()
                };
            if indices.is_empty() {
                return;
            }
            let pos = self
                .folders
                .selected_dir
                .unwrap_or(0)
                .min(indices.len() - 1);
            let slot = indices[pos];
            let root = &roots[slot];
            self.folder_enter_music_library_root(root.id.clone(), root.name.clone());
            return;
        }

        let listing = match self.folders.current_listing() {
            Some(LoadingState::Loaded(l)) => l,
            _ => return,
        };
        let sel = self.folders.selected_dir.unwrap_or(0);
        if sel == 0 {
            self.folder_go_up();
            return;
        }
        let dir_indices: Vec<usize> =
            if let Some(q) = self.browser_column_filter(BrowserColumn::Artists) {
                listing
                    .directories
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, name))| name.to_lowercase().contains(q))
                    .map(|(i, _)| i)
                    .collect()
            } else {
                (0..listing.directories.len()).collect()
            };
        let dir_pos = sel.saturating_sub(1);
        if dir_pos >= dir_indices.len() {
            return;
        }
        let (id, name) = listing.directories[dir_indices[dir_pos]].clone();
        self.folder_enter(id, name);
    }

    /// Background Subsonic reachability probe for online ↔ offline transitions mid-session.
    pub fn spawn_connectivity_check(&self, forced: bool) {
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        let was_reachable = self.server_reachable;
        tokio::spawn(async move {
            let reachable = client.is_network_reachable().await;
            if forced || reachable != was_reachable {
                let _ = tx
                    .send(LibraryUpdate::ConnectivityChanged { reachable, forced })
                    .await;
            }
        });
    }

    fn maybe_probe_connectivity(&mut self) {
        if !self.server_reachable {
            return;
        }
        const MIN_INTERVAL: Duration = Duration::from_secs(10);
        if self
            .last_connectivity_probe
            .is_some_and(|t| t.elapsed() < MIN_INTERVAL)
        {
            return;
        }
        self.last_connectivity_probe = Some(Instant::now());
        self.spawn_connectivity_check(false);
    }

    fn apply_connectivity_changed(&mut self, reachable: bool, forced: bool) {
        if self.server_reachable == reachable {
            if forced {
                self.flash_status_secs(
                    if reachable {
                        "Server reachable"
                    } else {
                        "Server unreachable — offline mode"
                    },
                    4,
                );
            }
            return;
        }
        self.server_reachable = reachable;
        if reachable {
            self.flash_status_secs("Server reachable — back online", 5);
            self.on_went_online();
        } else {
            self.flash_status_secs("Server unreachable — offline mode", 8);
            self.on_went_offline();
        }
    }

    fn on_went_offline(&mut self) {
        self.home_art_loading.clear();
        self.abort_all_browse_fetches();
        if self.is_player_daemon() {
            return;
        }
        self.prepare_offline_browse();
        if self.browser_browse_mode == BrowseMode::Files {
            self.folders.roots = LoadingState::Error(
                "Folder browse requires server — switch to artists (config or toggle)".into(),
            );
        } else if self.browser_browse_mode == BrowseMode::Albums {
            self.library.tracks.clear();
            self.fetch_flat_albums();
        } else {
            self.library.albums.clear();
            self.library.tracks.clear();
            self.fetch_artists();
        }
    }

    fn on_went_online(&mut self) {
        if self.config.scrobble_enabled {
            self.spawn_scrobble_queue_flush();
        }
        if self.config.radio_enabled {
            self.fetch_radio_stations();
        }
        if self.is_player_daemon() {
            return;
        }
        self.offline_browse = None;
        self.prepare_index_browse();
        if self.browser_browse_mode == BrowseMode::Files {
            if matches!(
                self.folders.roots,
                LoadingState::NotLoaded | LoadingState::Error(_)
            ) {
                self.fetch_music_folders();
            }
        } else if self.browser_browse_mode == BrowseMode::Albums {
            self.library.tracks.clear();
            self.fetch_flat_albums();
        } else {
            self.library.albums.clear();
            self.library.tracks.clear();
            self.fetch_artists();
        }
        self.spawn_library_index_refresh(false);
        self.fetch_starred();
        self.spawn_home_album_list_fetches();
    }

    /// Non-blocking startup Subsonic `ping`. Reachability / auth are applied via
    /// [`LibraryUpdate`] once the TUI is already up.
    ///
    /// Uses the short connectivity probe first so offline / no-route startups fail in
    /// a few seconds instead of waiting on the pooled client's 30s request timeout.
    /// A full `ping` still runs when the server answers, so auth failures are detected.
    pub fn spawn_startup_ping(&mut self) {
        self.startup_ping_pending = true;
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let update = if !client.is_network_reachable().await {
                LibraryUpdate::StartupPingUnreachable {
                    detail: "no response".into(),
                }
            } else {
                match client.ping().await {
                    Ok(()) => LibraryUpdate::StartupPingOk,
                    Err(e) if is_auth_failure(e.as_ref()) => LibraryUpdate::StartupPingAuthFailed {
                        // Auth errors are Subsonic status payloads. Safe to show.
                        detail: format!("{e:#}"),
                    },
                    Err(_) => LibraryUpdate::StartupPingUnreachable {
                        // reqwest error text embeds the request URL (auth token query).
                        detail: "network error".into(),
                    },
                }
            };
            let _ = tx.send(update).await;
        });
    }

    fn after_startup_ping_ok(&mut self) {
        self.startup_ping_pending = false;
        self.server_reachable = true;
        if self.config.scrobble_enabled && !self.scrobble_queue.is_empty() {
            eprintln!(
                "scrobble: retrying {} queued scrobble(s)…",
                self.scrobble_queue.len()
            );
        }
        if self.config.scrobble_enabled {
            self.spawn_scrobble_queue_flush();
        }
        if self.config.radio_enabled {
            self.fetch_radio_stations();
        }
        if self.is_player_daemon() {
            return;
        }
        if self.browser_browse_mode == BrowseMode::Files {
            if matches!(
                self.folders.roots,
                LoadingState::NotLoaded | LoadingState::Error(_) | LoadingState::Loading
            ) {
                self.fetch_music_folders();
            }
        } else {
            match &self.library.artists {
                LoadingState::Loaded(artists)
                    if artists
                        .iter()
                        .any(|a| a.user_rating.filter(|r| (1..=5).contains(r)).is_none()) =>
                {
                    self.refresh_browse_loading_after_online();
                    self.spawn_browse_artist_ratings_overlay();
                }
                LoadingState::Loaded(_) => {
                    self.refresh_browse_loading_after_online();
                }
                _ => {
                    self.fetch_artists();
                }
            }
        }
        self.spawn_library_index_refresh(false);
        self.fetch_starred();
        self.spawn_home_album_list_fetches();
    }

    /// Re-kick albums/tracks left in `Loading` while startup ping was pending.
    fn refresh_browse_loading_after_online(&mut self) {
        let Some(artist) = self.library.current_artist() else {
            return;
        };
        let artist_id = artist.id.clone();
        let albums_need = match self.library.albums.get(&artist_id) {
            None | Some(LoadingState::Loading) | Some(LoadingState::Error(_)) => true,
            Some(LoadingState::Loaded(_)) | Some(LoadingState::NotLoaded) => false,
        };
        if albums_need {
            self.library
                .albums
                .insert(artist_id.clone(), LoadingState::Loading);
            self.fetch_albums(artist_id);
            return;
        }
        let Some(album) = self.library.current_album() else {
            return;
        };
        let album_id = album.id.clone();
        let tracks_need = match self.library.tracks.get(&album_id) {
            None | Some(LoadingState::Loading) | Some(LoadingState::Error(_)) => true,
            Some(LoadingState::Loaded(_)) | Some(LoadingState::NotLoaded) => false,
        };
        if tracks_need {
            self.library
                .tracks
                .insert(album_id.clone(), LoadingState::Loading);
            self.fetch_tracks(album_id);
        }
    }

    /// Build (or rebuild) the full-library browse tree from the on-disk index.
    pub fn prepare_index_browse(&mut self) {
        if self.library_index_tracks.is_empty() {
            self.index_browse = None;
            return;
        }
        self.index_browse = Some(std::sync::Arc::new(
            crate::library_index::build_browse_snapshot(&self.library_index_tracks),
        ));
    }

    fn ensure_index_browse(
        &mut self,
    ) -> Option<std::sync::Arc<crate::library_index::BrowseSnapshot>> {
        if self.index_browse.is_none() && !self.library_index_tracks.is_empty() {
            self.prepare_index_browse();
        }
        self.index_browse.clone()
    }

    /// Build (or rebuild) the in-memory browse tree from the on-disk library index.
    /// When offline and caching is enabled, only tracks with audio on disk are included.
    pub fn prepare_offline_browse(&mut self) {
        if self.library_index_tracks.is_empty() {
            self.offline_browse = None;
            return;
        }
        let cache = &self.cache;
        let snapshot =
            crate::library_index::build_browse_snapshot_filtered(&self.library_index_tracks, |s| {
                !cache.enabled || cache.get_const(&s.id)
            });
        self.offline_browse = if snapshot.is_empty() {
            None
        } else {
            Some(std::sync::Arc::new(snapshot))
        };
    }

    fn offline_browse_empty_message(&self) -> &'static str {
        if self.cache.enabled && !self.library_index_tracks.is_empty() {
            "No cached tracks — play online to download audio"
        } else {
            "No library index — connect once while [library] enabled"
        }
    }

    fn ensure_offline_browse(
        &mut self,
    ) -> Option<std::sync::Arc<crate::library_index::BrowseSnapshot>> {
        if self.offline_browse.is_none() && !self.library_index_tracks.is_empty() {
            self.prepare_offline_browse();
        }
        self.offline_browse.clone()
    }

    /// Preferred browse snapshot: offline cache-filtered when offline; otherwise full index.
    fn browse_snapshot(&mut self) -> Option<std::sync::Arc<crate::library_index::BrowseSnapshot>> {
        if !self.remote_available() {
            return self.ensure_offline_browse();
        }
        if self.config.library_index_enabled {
            self.ensure_index_browse()
        } else {
            None
        }
    }

    fn abort_stale_album_fetches(&mut self, keep: Option<&str>) {
        let stale: Vec<String> = self
            .browse_album_fetches
            .keys()
            .filter(|id| Some(id.as_str()) != keep)
            .cloned()
            .collect();
        for id in stale {
            if let Some(handle) = self.browse_album_fetches.remove(&id) {
                handle.abort();
            }
            if matches!(self.library.albums.get(&id), Some(LoadingState::Loading)) {
                self.library.albums.remove(&id);
            }
        }
    }

    fn abort_stale_track_fetches(&mut self, keep: Option<&str>) {
        let stale: Vec<String> = self
            .browse_track_fetches
            .keys()
            .filter(|id| Some(id.as_str()) != keep)
            .cloned()
            .collect();
        for id in stale {
            if let Some(handle) = self.browse_track_fetches.remove(&id) {
                handle.abort();
            }
            if matches!(self.library.tracks.get(&id), Some(LoadingState::Loading)) {
                self.library.tracks.remove(&id);
            }
        }
    }

    fn abort_all_browse_fetches(&mut self) {
        self.abort_stale_album_fetches(None);
        self.abort_stale_track_fetches(None);
    }

    /// Spawn a task to fetch the artist list.
    pub fn fetch_artists(&mut self) {
        if self.is_player_daemon() {
            return;
        }
        if let Some(snapshot) = self.browse_snapshot() {
            let artists = snapshot.artists.clone();
            let needs_rating_overlay = self.remote_available()
                && !self.startup_ping_pending
                && artists
                    .iter()
                    .any(|a| a.user_rating.filter(|r| (1..=5).contains(r)).is_none());
            let flash = if !self.remote_available() && self.cache.enabled {
                let cached_n = self
                    .cache
                    .filter_cached_tracks(&self.library_index_tracks)
                    .len();
                Some(format!("Browse: {cached_n} cached track(s)"))
            } else {
                None
            };
            self.apply_library_update(LibraryUpdate::Artists(Ok(artists)));
            if needs_rating_overlay {
                self.spawn_browse_artist_ratings_overlay();
            }
            if let Some(msg) = flash {
                self.flash_status_secs(msg, 5);
            }
            return;
        }
        if !self.remote_available() {
            self.library.artists = LoadingState::Error(self.offline_browse_empty_message().into());
            return;
        }
        if self.startup_ping_pending {
            if !matches!(self.library.artists, LoadingState::Loaded(_)) {
                self.library.artists = LoadingState::Loading;
            }
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let result = ratune_subsonic::fetch_library(&client)
                .await
                .map(|lib| lib.artists)
                .map_err(|e| e.to_string());
            let _ = tx.send(LibraryUpdate::Artists(result)).await;
        });
    }

    /// One cheap `getArtists` to fill Browse artist ratings when the local index lacks them.
    fn spawn_browse_artist_ratings_overlay(&self) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let Ok(lib) = ratune_subsonic::fetch_library(&client).await else {
                return;
            };
            let ratings: Vec<(String, u8)> = lib
                .artists
                .into_iter()
                .filter_map(|a| {
                    a.user_rating
                        .filter(|r| (1..=5).contains(r))
                        .map(|r| (a.id, r))
                })
                .collect();
            if ratings.is_empty() {
                return;
            }
            let _ = tx.send(LibraryUpdate::BrowseArtistRatings(ratings)).await;
        });
    }

    /// One `getArtist` to fill album (and artist) ratings for a Browse artist from the index.
    fn spawn_browse_album_ratings_overlay(&self, artist_id: String) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let Ok(artist) = client.get_artist(&artist_id).await else {
                return;
            };
            let artist_rating = artist.user_rating.filter(|r| (1..=5).contains(r));
            let album_ratings: Vec<(String, u8)> = artist
                .album
                .into_iter()
                .filter_map(|a| {
                    a.user_rating
                        .filter(|r| (1..=5).contains(r))
                        .map(|r| (a.id, r))
                })
                .collect();
            if artist_rating.is_none() && album_ratings.is_empty() {
                return;
            }
            let _ = tx
                .send(LibraryUpdate::BrowseAlbumRatings {
                    artist_id,
                    artist_rating,
                    album_ratings,
                })
                .await;
        });
    }

    /// Walk the full library (`getArtists` + `getAlbum` per album) and refresh the
    /// on-disk metadata index used by the fzf picker.
    pub fn spawn_library_index_refresh(&mut self, force: bool) {
        if self.is_player_daemon() {
            return;
        }
        if !self.remote_available() {
            if force {
                self.flash_status_secs("Server unreachable — offline mode", 5);
            }
            return;
        }
        if !self.config.library_index_enabled {
            if force {
                self.flash_status("Library index is disabled in config");
            }
            return;
        }
        if self.library_index_refreshing {
            self.flash_status_secs("Library index refresh already in progress", 8);
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if !force && !self.library_index_tracks.is_empty() {
            if let Some(refreshed) = self.library_index_refreshed_at {
                let stale = self.config.library_index_max_age_secs == 0
                    || now.saturating_sub(refreshed) > self.config.library_index_max_age_secs;
                if !stale {
                    return;
                }
            }
        }
        self.library_index_refreshing = true;
        self.library_index_refresh_started = Some(Instant::now());
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        let index_path = self.config.resolved_library_index_path();
        let nav_skip = self.config.library_navidrome_skip_unchanged_scan;
        let album_p = self.config.library_fetch_album_parallelism;
        let artist_p = self.config.library_fetch_artist_parallelism;
        let saved_at = self.library_index_saved_at;
        tokio::spawn(async move {
            let result: Result<LibraryIndexRefreshed, String> = async {
                if nav_skip && !force {
                    if let Some(head) = crate::library_index::load_header(&index_path) {
                        if let Some(tok) = head.navidrome_last_scan {
                            if let Ok(status) = client.get_scan_status().await {
                                if !status.scanning
                                    && status.last_scan.as_deref() == Some(tok.as_str())
                                {
                                    let now = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_secs())
                                        .unwrap_or(0);
                                    // The UI already holds this exact file: only bump its timestamp.
                                    if saved_at == Some(head.refreshed_at_unix) {
                                        let path = index_path.clone();
                                        let scan_save = tok.clone();
                                        let res = tokio::task::spawn_blocking(move || {
                                            crate::library_index::save_refreshed_at(
                                                &path,
                                                now,
                                                Some(&scan_save),
                                            )
                                        })
                                        .await
                                        .map_err(|e| e.to_string())?;
                                        match res {
                                            Ok(()) => {
                                                return Ok(LibraryIndexRefreshed {
                                                    index: None,
                                                    forced: false,
                                                    warning_count: 0,
                                                    saved_at: Some(now),
                                                });
                                            }
                                            Err(e) => log_library_index_save_error(&e),
                                        }
                                    }
                                    if let Some(file) = crate::library_index::load(&index_path) {
                                        let path = index_path;
                                        let tracks = file.tracks;
                                        let disc_titles = file.disc_titles;
                                        let save_out = tokio::task::spawn_blocking(move || {
                                            let res = crate::library_index::save(
                                                &path,
                                                &tracks,
                                                now,
                                                Some(&tok),
                                                &disc_titles,
                                            );
                                            let snapshot = std::sync::Arc::new(
                                                crate::library_index::build_browse_snapshot(
                                                    &tracks,
                                                ),
                                            );
                                            (res, tracks, snapshot, disc_titles)
                                        })
                                        .await
                                        .map_err(|e| e.to_string())?;
                                        let (res, tracks, snapshot, disc_titles) = save_out;
                                        if let Err(e) = &res {
                                            log_library_index_save_error(e);
                                        }
                                        return Ok(LibraryIndexRefreshed {
                                            index: Some(RefreshedLibraryIndex {
                                                tracks,
                                                snapshot,
                                                disc_titles,
                                            }),
                                            forced: false,
                                            warning_count: 0,
                                            saved_at: res.is_ok().then_some(now),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }

                let opts = ratune_subsonic::FetchLibraryOptions {
                    album_parallelism: album_p,
                    artist_parallelism: artist_p,
                };
                let fetched = ratune_subsonic::fetch_all_library_songs_with_options(&client, opts)
                    .await
                    .map_err(|e| e.to_string())?;
                let warning_count = fetched.warnings.len();
                if !fetched.warnings.is_empty() {
                    let log_path = crate::library_index::default_refresh_log_path()
                        .unwrap_or_else(|| index_path.with_file_name("library_index_refresh.log"));
                    let warnings = fetched.warnings;
                    let _ = tokio::task::spawn_blocking(move || {
                        crate::library_index::write_refresh_log(&log_path, &warnings)
                    })
                    .await;
                }
                let tracks = fetched.songs;
                let disc_titles = fetched.disc_titles;
                let scan_tok = if nav_skip {
                    client
                        .get_scan_status()
                        .await
                        .ok()
                        .and_then(|s| s.last_scan)
                } else {
                    None
                };

                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let path = index_path;
                let save_out = tokio::task::spawn_blocking(move || {
                    let res = crate::library_index::save(
                        &path,
                        &tracks,
                        now,
                        scan_tok.as_deref(),
                        &disc_titles,
                    );
                    let snapshot =
                        std::sync::Arc::new(crate::library_index::build_browse_snapshot(&tracks));
                    (res, tracks, snapshot, disc_titles)
                })
                .await
                .map_err(|e| e.to_string())?;
                let (res, tracks, snapshot, disc_titles) = save_out;
                if let Err(e) = &res {
                    log_library_index_save_error(e);
                }
                Ok(LibraryIndexRefreshed {
                    index: Some(RefreshedLibraryIndex {
                        tracks,
                        snapshot,
                        disc_titles,
                    }),
                    forced: force,
                    warning_count,
                    saved_at: res.is_ok().then_some(now),
                })
            }
            .await;
            let _ = tx
                .send(LibraryUpdate::LibraryIndexRefreshComplete { result })
                .await;
        });
    }

    /// Fetch the full library from the server (without requiring the on-disk index)
    /// and append it to the queue.
    pub fn spawn_library_server_append_queue(&mut self) {
        if !self.remote_available() {
            self.flash_status_secs("Server unreachable — offline mode", 5);
            return;
        }
        if self.library_server_append_fetching {
            self.flash_status_secs("Library fetch already in progress", 8);
            return;
        }
        self.library_server_append_fetching = true;
        self.library_server_append_started = Some(Instant::now());

        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        let album_p = self.config.library_fetch_album_parallelism;
        let artist_p = self.config.library_fetch_artist_parallelism;
        tokio::spawn(async move {
            let opts = ratune_subsonic::FetchLibraryOptions {
                album_parallelism: album_p,
                artist_parallelism: artist_p,
            };
            let result = ratune_subsonic::fetch_all_library_songs_with_options(&client, opts)
                .await
                .map(|r| r.songs)
                .map_err(|e| e.to_string());
            let _ = tx
                .send(LibraryUpdate::LibraryServerAppendQueueComplete { result })
                .await;
        });
    }

    pub fn flash_status(&mut self, msg: impl Into<String>) {
        self.flash_status_secs(msg, 3);
    }

    pub fn flash_status_secs(&mut self, msg: impl Into<String>, secs: u64) {
        self.status_flash = Some((msg.into(), Instant::now() + Duration::from_secs(secs)));
    }

    /// Apply fzf picker selection: append to the queue, or replace the queue when
    /// `replace` is true (clears queue and stops playback first).
    pub fn apply_library_index_picks(&mut self, ids: &[String], replace: bool) -> usize {
        if ids.is_empty() {
            return 0;
        }
        let not_found = if ids.len() == 1 {
            "Selected track not found in index"
        } else {
            "Selected tracks not found in index"
        };
        self.enqueue_library_picks(replace, not_found, |app| {
            ids.iter()
                .filter_map(|id| {
                    app.library_index_by_id
                        .get(id.as_str())
                        .and_then(|&i| app.library_index_tracks.get(i))
                        .cloned()
                })
                .collect()
        })
    }

    /// Browse snapshot the album picker lists: cache-filtered when `cached_only`.
    /// Positions refer to `library_index_tracks`.
    pub(crate) fn fzf_album_snapshot(
        &mut self,
        cached_only: bool,
    ) -> Option<std::sync::Arc<crate::library_index::BrowseSnapshot>> {
        if cached_only {
            self.ensure_offline_browse()
        } else {
            self.ensure_index_browse()
        }
    }

    /// Queue every track of the picked albums (picker order; disc/track order within each).
    pub fn apply_library_index_album_picks(
        &mut self,
        snapshot: &crate::library_index::BrowseSnapshot,
        album_ids: &[String],
        replace: bool,
    ) -> usize {
        if album_ids.is_empty() {
            return 0;
        }
        let not_found = if album_ids.len() == 1 {
            "Selected album not found in index"
        } else {
            "Selected albums not found in index"
        };
        self.enqueue_library_picks(replace, not_found, |app| {
            album_ids
                .iter()
                .flat_map(|id| snapshot.album_tracks(&app.library_index_tracks, id))
                .collect()
        })
    }

    fn enqueue_library_picks(
        &mut self,
        replace: bool,
        not_found: &str,
        collect: impl FnOnce(&Self) -> Vec<ratune_subsonic::Song>,
    ) -> usize {
        if replace {
            self.queue.songs.clear();
            self.queue.zero_position();
            self.queue.clear_shuffle_state();
            self.send_player(PlayerCommand::Stop);
            self.playback.current_song = None;
            self.playback.elapsed = std::time::Duration::ZERO;
            self.playback.paused = false;
            self.playback.player_loaded = false;
        }
        let was_empty = self.queue.songs.is_empty();
        let collected = collect(self);
        if collected.is_empty() {
            self.flash_status(not_found);
            return 0;
        }
        let result = if replace {
            self.enqueue_replace(collected)
        } else {
            self.enqueue_append(collected)
        };
        self.play_if_queue_was_empty(was_empty);
        result.added
    }

    /// Spawn a task to fetch albums for the given artist.
    pub fn fetch_albums(&mut self, artist_id: String) {
        self.abort_stale_album_fetches(Some(&artist_id));

        if let Some(snapshot) = self.browse_snapshot() {
            let albums = snapshot
                .albums_by_artist
                .get(&artist_id)
                .cloned()
                .unwrap_or_default();
            let needs_rating_overlay = self.remote_available()
                && !self.startup_ping_pending
                && albums
                    .iter()
                    .any(|a| a.user_rating.filter(|r| (1..=5).contains(r)).is_none());
            self.apply_library_update(LibraryUpdate::Albums {
                artist_id: artist_id.clone(),
                result: Ok(albums),
            });
            if needs_rating_overlay {
                self.spawn_browse_album_ratings_overlay(artist_id);
            }
            return;
        }
        if !self.remote_available() {
            self.apply_library_update(LibraryUpdate::Albums {
                artist_id,
                result: Ok(Vec::new()),
            });
            return;
        }
        if self.startup_ping_pending {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        let fetch_id = artist_id.clone();
        let handle = tokio::spawn(async move {
            let result = client
                .get_artist(&artist_id)
                .await
                .map(|a| a.album)
                .map_err(|e| e.to_string());
            let _ = tx.send(LibraryUpdate::Albums { artist_id, result }).await;
        });
        self.browse_album_fetches
            .insert(fetch_id, handle.abort_handle());
    }

    /// Load the flat album list for Albums browse mode (index-first, API fallback).
    pub fn fetch_flat_albums(&mut self) {
        self.library.use_flat_albums = true;
        self.library.flat_albums = LoadingState::Loading;

        if let Some(snapshot) = self.browse_snapshot() {
            let mut albums = snapshot.flat_albums.clone();
            // Apply current starred marks before starred-only sort.
            if let Some(starred) = &self.server_starred {
                let starred_ids: HashSet<&str> =
                    starred.album.iter().map(|a| a.id.as_str()).collect();
                for a in &mut albums {
                    if starred_ids.contains(a.id.as_str()) && a.starred.is_none() {
                        a.starred = Some(String::new());
                    }
                }
            }
            if crate::library_index::index_supports_album_sort(&albums, self.album_list_sort) {
                crate::library_index::sort_flat_albums(&mut albums, self.album_list_sort);
                self.apply_library_update(LibraryUpdate::FlatAlbums(Ok(albums)));
                return;
            }
            // Stale index without created/playCount: newest/frequent would look alphabetical.
            // Fall through to getAlbumList2 when online.
            if !self.remote_available() || self.startup_ping_pending {
                crate::library_index::sort_flat_albums(&mut albums, self.album_list_sort);
                self.apply_library_update(LibraryUpdate::FlatAlbums(Ok(albums)));
                if matches!(
                    self.album_list_sort,
                    crate::library_index::AlbumListSort::Newest
                        | crate::library_index::AlbumListSort::Frequent
                ) {
                    self.flash_status_secs(
                        "Albums: refresh library index (Ctrl+g) for newest/frequent dates",
                        6,
                    );
                }
                return;
            }
            self.flash_status_secs(
                "Albums: fetching newest from server (Ctrl+g refreshes local dates)",
                5,
            );
        } else if !self.remote_available() {
            self.apply_library_update(LibraryUpdate::FlatAlbums(Ok(Vec::new())));
            return;
        } else if self.startup_ping_pending {
            return;
        }

        self.spawn_flat_albums_api_fetch();
    }

    fn spawn_flat_albums_api_fetch(&mut self) {
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        let list_type = self.album_list_sort.api_type().to_string();
        tokio::spawn(async move {
            // Page through up to a few thousand albums for no-index / metadata fallback.
            let mut all = Vec::new();
            let page_size = 500u32;
            let mut offset = 0u32;
            let result = loop {
                match client
                    .get_album_list2(&list_type, page_size, offset, None, None)
                    .await
                {
                    Ok(page) => {
                        let n = page.len() as u32;
                        all.extend(page);
                        if n < page_size || offset + n >= 5000 {
                            break Ok(all);
                        }
                        offset += n;
                    }
                    Err(e) => break Err(e.to_string()),
                }
            };
            let _ = tx.send(LibraryUpdate::FlatAlbums(result)).await;
        });
    }

    /// Cycle flat album sort and reload the list.
    pub fn cycle_album_list_sort(&mut self) {
        if self.browser_browse_mode != BrowseMode::Albums {
            return;
        }
        self.album_list_sort = self.album_list_sort.next();
        self.library.selected_album = Some(0);
        self.library.albums_scroll = 0;
        self.library.selected_track = None;
        self.clear_browser_search();
        self.fetch_flat_albums();
        self.flash_status(format!("Albums sort: {}", self.album_list_sort.label()));
    }

    /// Enter Albums browse mode (flat list).
    pub fn enter_albums_browse_mode(&mut self) {
        self.browser_browse_mode = BrowseMode::Albums;
        self.library.use_flat_albums = true;
        self.browser_focus = BrowserColumn::Albums;
        self.library.selected_album = Some(0);
        self.library.albums_scroll = 0;
        self.library.selected_track = None;
        self.clear_browser_search();
        self.fetch_flat_albums();
    }

    /// Enter Artists browse mode (artist → album → track).
    pub fn enter_artists_browse_mode(&mut self) {
        self.browser_browse_mode = BrowseMode::Artists;
        self.library.use_flat_albums = false;
        self.browser_focus = BrowserColumn::Artists;
        self.clear_browser_search();
        if matches!(
            &self.library.artists,
            LoadingState::NotLoaded | LoadingState::Error(_)
        ) {
            self.fetch_artists();
        }
    }

    /// Spawn a task to fetch the track list for the given album.
    pub fn fetch_tracks(&mut self, album_id: String) {
        self.abort_stale_track_fetches(Some(&album_id));

        if let Some(snapshot) = self.browse_snapshot() {
            let songs = snapshot.album_tracks(&self.library_index_tracks, &album_id);
            let disc_titles = self
                .library_index_disc_titles
                .get(&album_id)
                .cloned()
                .unwrap_or_default();
            self.apply_library_update(LibraryUpdate::Tracks {
                album_id,
                result: Ok(songs),
                disc_titles,
            });
            return;
        }
        if !self.remote_available() {
            self.apply_library_update(LibraryUpdate::Tracks {
                album_id,
                result: Ok(Vec::new()),
                disc_titles: Vec::new(),
            });
            return;
        }
        if self.startup_ping_pending {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        let fetch_id = album_id.clone();
        let handle = tokio::spawn(async move {
            let (result, disc_titles) = match client.get_album(&album_id).await {
                Ok(a) => (Ok(a.song), a.disc_titles),
                Err(e) => (Err(e.to_string()), Vec::new()),
            };
            let _ = tx
                .send(LibraryUpdate::Tracks {
                    album_id,
                    result,
                    disc_titles,
                })
                .await;
        });
        self.browse_track_fetches
            .insert(fetch_id, handle.abort_handle());
    }

    /// Spawn a task to fetch raw cover art bytes for the given cover art ID.
    pub fn fetch_cover_art(&self, cover_id: String) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            match client.get_cover_art(&cover_id).await {
                Ok(bytes) => {
                    let _ = tx.send(LibraryUpdate::CoverArt { cover_id, bytes }).await;
                }
                Err(_e) => {}
            }
        });
    }

    /// Station logo via Navidrome `getCoverArt` when uploaded, else homepage icons.
    pub fn fetch_radio_station_art(&self, station: &InternetRadioStation) {
        let cache_key = station.art_cache_key();
        let uploaded_id = station.uploaded_cover_art_id().map(str::to_string);
        let icon_urls = station.station_icon_urls();
        crate::debug::log(format!(
            "radio art fetch: station={:?} cache_key={cache_key} homepage={:?} icons={icon_urls:?} uploaded={uploaded_id:?}",
            station.name,
            station.home_page_url,
        ));
        if !self.remote_available() {
            crate::debug::log("radio art fetch: skipped (offline / remote unavailable)");
            return;
        }
        let needs_fetch = self
            .art_cache
            .as_ref()
            .map(|(cached_id, _)| cached_id != &cache_key)
            .unwrap_or(true)
            || self
                .art_cache
                .as_ref()
                .is_some_and(|(cached_id, _)| cached_id == &cache_key)
                && self.art_cache_decoded.is_none();
        if !needs_fetch {
            crate::debug::log("radio art fetch: skipped (cache hit)");
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        let fetch_icons = self.config.radio_fetch_station_icons;
        tokio::spawn(async move {
            let flash = |msg: String| async {
                crate::debug::log(&msg);
                if crate::debug::enabled() {
                    let _ = tx.send(LibraryUpdate::StatusFlash { msg, secs: 6 }).await;
                }
            };
            if let Some(ref id) = uploaded_id {
                match client.get_cover_art(id).await {
                    Ok(bytes)
                        if !bytes.is_empty()
                            && crate::ui::art_prepare::art_bytes_decode(&bytes).is_some() =>
                    {
                        crate::debug::log(format!(
                            "radio art: using uploaded cover {id} ({} bytes)",
                            bytes.len()
                        ));
                        let _ = tx
                            .send(LibraryUpdate::CoverArt {
                                cover_id: cache_key,
                                bytes,
                            })
                            .await;
                        return;
                    }
                    Ok(bytes) => {
                        flash(format!(
                            "radio art: uploaded cover {id} not decodable ({} bytes)",
                            bytes.len()
                        ))
                        .await;
                    }
                    Err(e) => {
                        flash(format!("radio art: getCoverArt({id}) failed: {e}")).await;
                    }
                }
            }
            if icon_urls.is_empty() {
                flash("radio art: no homepage or stream URL for station icon".into()).await;
                return;
            }
            if !fetch_icons {
                flash("radio art: station icons disabled in config".into()).await;
                return;
            }
            let mut best: Option<(String, Vec<u8>, u32)> = None;
            for url in icon_urls {
                match client.fetch_external_bytes(&url).await {
                    Ok(bytes) if !bytes.is_empty() => {
                        if let Some(img) = crate::ui::art_prepare::art_bytes_decode(&bytes) {
                            let area = img.width().saturating_mul(img.height());
                            if best
                                .as_ref()
                                .map(|(_, _, best_area)| area > *best_area)
                                .unwrap_or(true)
                            {
                                best = Some((url, bytes, area));
                            }
                        } else {
                            crate::debug::log(format!(
                                "radio art: {url} not decodable ({} bytes)",
                                bytes.len()
                            ));
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        crate::debug::log(format!("radio art: {url} failed: {e}"));
                    }
                }
            }
            if let Some((url, bytes, area)) = best {
                crate::debug::log(format!(
                    "radio art: using {url} ({} bytes, ~{}px)",
                    bytes.len(),
                    area.isqrt()
                ));
                let _ = tx
                    .send(LibraryUpdate::CoverArt {
                        cover_id: cache_key,
                        bytes,
                    })
                    .await;
            } else {
                flash("radio art: no decodable station icon from homepage".into()).await;
            }
        });
    }

    fn radio_station_for_song<'a>(
        song: &ratune_subsonic::Song,
        stations: &'a [InternetRadioStation],
    ) -> Option<&'a InternetRadioStation> {
        if !Self::is_radio_song(song) {
            return None;
        }
        let station_id = song.id.strip_prefix(RADIO_SONG_ID_PREFIX)?;
        stations.iter().find(|s| s.id == station_id)
    }

    /// Spawn a task to fetch lyrics from the configured provider chain.
    ///
    /// No network request is made when lyrics are disabled or the pane is hidden.
    /// Positive on-disk cache hits across the provider chain are preferred before
    /// any network attempt. Errors and empty results advance to the next provider.
    pub fn fetch_lyrics(&mut self, song_id: String, artist: String, title: String, album: String) {
        if !self.config.lyrics_enabled || !self.lyrics_visible {
            return;
        }

        if self
            .lyrics_cache
            .as_ref()
            .map(|(id, _)| id == &song_id)
            .unwrap_or(false)
        {
            return;
        }

        if self
            .lyrics_request
            .as_ref()
            .is_some_and(|request| request.is_for_song(&song_id))
        {
            return;
        }

        self.lyrics_request_gen = self.lyrics_request_gen.wrapping_add(1);
        let request_id = self.lyrics_request_gen;
        self.lyrics_request = Some(LyricsRequest {
            id: request_id,
            song_id: song_id.clone(),
        });
        self.lyrics_loading = true;
        self.lyrics_scroll = 0;
        let sources = self.config.lyrics_sources.clone();
        let lrclib_url = self.config.lyrics_lrclib_url.clone();
        let duration_secs = self
            .queue
            .songs
            .iter()
            .find(|song| song.id == song_id)
            .and_then(|song| song.duration);
        let cache_enabled = self.config.lyrics_cache_enabled;
        let network_available = self.remote_available();
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        let disk_cache = self.lyrics_disk_cache.clone();
        tokio::spawn(async move {
            let lines = crate::lyrics::fetch_lyrics(
                &sources,
                &lrclib_url,
                &client,
                &disk_cache,
                cache_enabled,
                network_available,
                crate::lyrics::LyricsTrack {
                    song_id: &song_id,
                    artist: &artist,
                    title: &title,
                    album: &album,
                    duration_secs,
                },
            )
            .await;
            let _ = tx
                .send(LibraryUpdate::Lyrics {
                    request_id,
                    song_id,
                    lines,
                })
                .await;
        });
    }

    fn should_fetch_lyrics(&self) -> bool {
        self.config.lyrics_enabled && self.lyrics_visible
    }

    /// Return `true` when lyrics are plain-text (no timestamps) and should scroll
    /// with j/k. Empty lines count as *not* unsynced so j/k still moves the queue
    /// when the lyrics pane is open but has nothing to scroll.
    pub fn lyrics_are_unsynced(&self) -> bool {
        self.lyrics_cache
            .as_ref()
            .map(|(_, lines)| !lines.is_empty() && lines.iter().all(|l| l.time.is_none()))
            .unwrap_or(false)
    }

    /// Spawn a task to fetch all tracks for an album, then replace the queue and start playing.
    pub fn fetch_and_replace_queue_with_album(&self, album_id: String) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            match client.get_album(&album_id).await {
                Ok(album) => {
                    let mut songs = album.song;
                    songs.sort_by_key(|s| (s.disc_number.unwrap_or(1), s.track.unwrap_or(0)));
                    let _ = tx
                        .send(LibraryUpdate::AllTracksForArtist {
                            songs,
                            start_playing: true,
                            insert: QueueInsert::Replace,
                        })
                        .await;
                }
                Err(e) => eprintln!("fetch_and_replace_queue_with_album({album_id}): {e}"),
            }
        });
    }

    /// Spawn a task to fetch all tracks for an album and append them to the queue.
    pub fn fetch_and_append_album_to_queue(&self, album_id: String) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            match client.get_album(&album_id).await {
                Ok(album) => {
                    let mut songs = album.song;
                    songs.sort_by_key(|s| (s.disc_number.unwrap_or(1), s.track.unwrap_or(0)));
                    let _ = tx
                        .send(LibraryUpdate::AllTracksForArtist {
                            songs,
                            start_playing: false,
                            insert: QueueInsert::Append,
                        })
                        .await;
                }
                Err(e) => eprintln!("fetch_and_append_album_to_queue({album_id}): {e}"),
            }
        });
    }

    /// Spawn one task that fetches several albums in order and delivers all of their
    /// tracks as a single `AllTracksForArtist` update. `replace` also starts playback.
    pub fn fetch_albums_into_queue(&self, album_ids: Vec<String>, replace: bool) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let mut songs = Vec::new();
            for album_id in &album_ids {
                match client.get_album(album_id).await {
                    Ok(album) => {
                        let mut s = album.song;
                        s.sort_by_key(|t| (t.disc_number.unwrap_or(1), t.track.unwrap_or(0)));
                        songs.extend(s);
                    }
                    Err(e) => eprintln!("fetch_albums_into_queue({album_id}): {e}"),
                }
            }
            if songs.is_empty() {
                return;
            }
            let _ = tx
                .send(LibraryUpdate::AllTracksForArtist {
                    songs,
                    start_playing: replace,
                    insert: if replace {
                        QueueInsert::Replace
                    } else {
                        QueueInsert::Append
                    },
                })
                .await;
        });
    }

    /// Spawn a task that fetches every album + every track for the given artist,
    /// then delivers them as a flat sorted `AllTracksForArtist` update.
    pub fn fetch_all_tracks_for_artist(
        &self,
        artist_id: String,
        start_playing: bool,
        insert: QueueInsert,
    ) {
        self.fetch_all_tracks_for_artists(vec![artist_id], start_playing, insert);
    }

    /// Like [`Self::fetch_all_tracks_for_artist`] for several artists, delivered as one update.
    pub fn fetch_all_tracks_for_artists(
        &self,
        artist_ids: Vec<String>,
        start_playing: bool,
        insert: QueueInsert,
    ) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let mut songs = Vec::new();
            for artist_id in &artist_ids {
                let mut artist = match client.get_artist(artist_id).await {
                    Ok(a) => a,
                    Err(e) => {
                        eprintln!("fetch_all_tracks_for_artist({artist_id}): {e}");
                        continue;
                    }
                };
                artist.album.sort_by(|a, b| match (a.year, b.year) {
                    (Some(ya), Some(yb)) => ya.cmp(&yb).then_with(|| a.name.cmp(&b.name)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => a.name.cmp(&b.name),
                });
                for album in &artist.album {
                    match client.get_album(&album.id).await {
                        Ok(a) => {
                            let mut s = a.song;
                            s.sort_by_key(|t| (t.disc_number.unwrap_or(1), t.track.unwrap_or(0)));
                            songs.extend(s);
                        }
                        Err(e) => eprintln!("get_album({}): {e}", album.id),
                    }
                }
            }
            if songs.is_empty() {
                return;
            }
            let _ = tx
                .send(LibraryUpdate::AllTracksForArtist {
                    songs,
                    start_playing,
                    insert,
                })
                .await;
        });
    }

    // ── Library update ingestion ──────────────────────────────────────────────

    pub fn apply_library_update(&mut self, update: LibraryUpdate) {
        match update {
            LibraryUpdate::Artists(result) => {
                let mut prefetch_albums: Option<String> = None;
                self.library.artists = match result {
                    Ok(artists) => {
                        if !artists.is_empty() {
                            if self.library.selected_artist.is_none() {
                                self.library.selected_artist = Some(0);
                            }
                            let idx = self.library.selected_artist.unwrap().min(artists.len() - 1);
                            self.library.selected_artist = Some(idx);
                            let artist_id = artists[idx].id.clone();
                            if !self.library.albums.contains_key(&artist_id) {
                                self.library
                                    .albums
                                    .insert(artist_id.clone(), LoadingState::Loading);
                                prefetch_albums = Some(artist_id);
                            }
                        }
                        LoadingState::Loaded(artists)
                    }
                    Err(e) => LoadingState::Error(e),
                };
                if let Some(artist_id) = prefetch_albums {
                    self.fetch_albums(artist_id);
                }
                self.merge_server_starred();
            }
            LibraryUpdate::Albums { artist_id, result } => {
                self.browse_album_fetches.remove(&artist_id);

                // Is this update for the currently-selected artist?
                let is_selected_artist = self
                    .library
                    .selected_artist
                    .and_then(|idx| {
                        if let LoadingState::Loaded(artists) = &self.library.artists {
                            artists.get(idx).map(|a| a.id == artist_id)
                        } else {
                            None
                        }
                    })
                    .unwrap_or(false);

                let mut prefetch_tracks: Option<String> = None;
                let mut state = match result {
                    Ok(albums) if !albums.is_empty() => {
                        if is_selected_artist {
                            if self.library.selected_album.is_none() {
                                self.library.selected_album = Some(0);
                            }
                            let idx = self.library.selected_album.unwrap().min(albums.len() - 1);
                            self.library.selected_album = Some(idx);
                            let album_id = albums[idx].id.clone();
                            if !self.library.tracks.contains_key(&album_id) {
                                self.library
                                    .tracks
                                    .insert(album_id.clone(), LoadingState::Loading);
                                prefetch_tracks = Some(album_id);
                            }
                        }
                        // Non-selected artists: cache albums only. Do not cascade track fetches.
                        LoadingState::Loaded(albums)
                    }
                    Ok(albums) => LoadingState::Loaded(albums),
                    Err(e) => LoadingState::Error(e),
                };
                if let LoadingState::Loaded(list) = &mut state {
                    mark_starred_albums(self.server_starred.as_ref(), list);
                }
                self.library.albums.insert(artist_id, state);
                if let Some(album_id) = prefetch_tracks {
                    self.fetch_tracks(album_id);
                }
            }
            LibraryUpdate::FlatAlbums(result) => {
                let mut prefetch_tracks: Option<String> = None;
                let state = match result {
                    Ok(albums) if !albums.is_empty() => {
                        if self.library.selected_album.is_none() {
                            self.library.selected_album = Some(0);
                        }
                        let idx = self.library.selected_album.unwrap().min(albums.len() - 1);
                        self.library.selected_album = Some(idx);
                        let album_id = albums[idx].id.clone();
                        if !self.library.tracks.contains_key(&album_id) {
                            self.library
                                .tracks
                                .insert(album_id.clone(), LoadingState::Loading);
                            prefetch_tracks = Some(album_id);
                        }
                        LoadingState::Loaded(albums)
                    }
                    Ok(albums) => LoadingState::Loaded(albums),
                    Err(e) => LoadingState::Error(e),
                };
                self.library.flat_albums = state;
                self.library.use_flat_albums = true;
                if let Some(album_id) = prefetch_tracks {
                    self.fetch_tracks(album_id);
                }
                self.merge_server_starred();
            }
            LibraryUpdate::Tracks {
                album_id,
                result,
                disc_titles,
            } => {
                self.browse_track_fetches.remove(&album_id);
                if disc_titles.is_empty() {
                    self.library.disc_titles.remove(&album_id);
                } else {
                    self.library
                        .disc_titles
                        .insert(album_id.clone(), disc_titles);
                }

                // Is this update for the currently-selected album?
                let is_current_album = self
                    .library
                    .current_album()
                    .map(|a| a.id == album_id)
                    .unwrap_or(false);
                let loaded = match result {
                    Ok(mut songs) => {
                        mark_starred_songs(self.server_starred.as_ref(), &mut songs);
                        if is_current_album && !songs.is_empty() {
                            // Clamp restored index (or default to 0) to actual song count.
                            if self.library.selected_track.is_none() {
                                self.library.selected_track = Some(0);
                            }
                            let idx = self.library.selected_track.unwrap().min(songs.len() - 1);
                            self.library.selected_track = Some(idx);
                        } else if self.library.selected_track.is_none() {
                            self.library.selected_track = Some(0);
                        }
                        LoadingState::Loaded(songs)
                    }
                    Err(e) => LoadingState::Error(e),
                };
                self.library.tracks.insert(album_id, loaded);
            }
            LibraryUpdate::AllTracksForArtist {
                mut songs,
                start_playing,
                insert,
            } => {
                let was_empty = self.queue.songs.is_empty();
                songs.sort_by_key(|s| {
                    (
                        s.year.unwrap_or(0),
                        s.album_id.clone().unwrap_or_default(),
                        s.disc_number.unwrap_or(1),
                        s.track.unwrap_or(0),
                    )
                });
                match insert {
                    QueueInsert::Append => {
                        self.enqueue_append(songs);
                    }
                    QueueInsert::Prepend => {
                        self.enqueue_prepend(songs);
                    }
                    QueueInsert::Replace => {
                        self.enqueue_replace(songs);
                    }
                }
                if start_playing {
                    self.play_if_queue_was_empty(was_empty);
                }
            }
            LibraryUpdate::CoverArt { cover_id, bytes } => {
                let expected = self
                    .playback
                    .current_song
                    .as_ref()
                    .and_then(|s| s.cover_art.as_deref());
                if expected != Some(cover_id.as_str()) {
                    crate::debug::log(format!(
                        "cover art discarded: got {cover_id}, expected {expected:?} (current={:?})",
                        self.playback.current_song.as_ref().map(|s| s.id.as_str())
                    ));
                    return;
                }
                crate::debug::log(format!(
                    "cover art applied: {cover_id} ({} bytes)",
                    bytes.len()
                ));
                let fp = crate::ui::art_prepare::art_bytes_fingerprint(&bytes);
                let decoded = crate::ui::art_prepare::art_bytes_decode(&bytes);
                let accent = decoded
                    .as_ref()
                    .and_then(extract_accent_from_image)
                    .or_else(|| extract_accent(&bytes));
                self.art_cache = Some((cover_id, bytes));
                self.art_cache_fingerprint = Some(fp);
                self.art_cache_decoded = decoded.map(|img| (fp, img));
                self.np_kitty_prepared = None;
                self.apply_dynamic_accent(accent);
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                self.mpris_emit_props();
            }
            LibraryUpdate::StatusFlash { msg, secs } => {
                self.flash_status_secs(msg, secs);
            }
            LibraryUpdate::Lyrics {
                request_id,
                song_id,
                lines,
            } => {
                let is_active = self
                    .lyrics_request
                    .as_ref()
                    .is_some_and(|request| request.matches_completion(request_id, &song_id));
                if is_active {
                    self.lyrics_request = None;
                    self.lyrics_loading = false;
                    let is_current_song = self
                        .playback
                        .current_song
                        .as_ref()
                        .is_some_and(|song| song.id == song_id);
                    if is_current_song {
                        self.lyrics_cache = Some((song_id, lines));
                        self.lyrics_scroll = 0;
                    }
                }
            }
            LibraryUpdate::CacheTrack {
                song_id,
                album_id,
                bytes,
            } => {
                let _ = self.cache.put(&song_id, &album_id, &bytes);
            }
            LibraryUpdate::HomeArt { album_id, bytes } => {
                self.home_art_loading.remove(&album_id);
                self.home_strip_thumb_prepared.remove(&album_id);
                self.home_strip_art.remove(&album_id);
                self.home_strip_last_cells.remove(&album_id);
                self.home_strip_decoded.remove(&album_id);
                self.home_art_cache.insert(album_id, bytes);
                // A fetch slot opened up. Check if more albums need fetching.
                self.spawn_pending_home_art_fetches();
                if self.active_tab == Tab::Home {
                    if self.in_tmux {
                        // tmux: full strip re-transmit blinks; batch until idle or 500 ms fallback.
                        let elapsed = self
                            .home_art_last_tmux_render
                            .map(|t| t.elapsed().as_millis())
                            .unwrap_or(u128::MAX);
                        if self.home_art_loading.is_empty() || elapsed >= 500 {
                            self.home_art_needs_redraw = true;
                        }
                    } else {
                        // Outside tmux: redraw each arrival. Decode/zlib is cached in
                        // `home_strip_thumb_prepared` so this is mostly base64 + Kitty I/O.
                        self.home_art_needs_redraw = true;
                    }
                }
            }
            LibraryUpdate::HomeArtFetchFailed { album_id } => {
                self.home_art_loading.remove(&album_id);
                self.spawn_pending_home_art_fetches();
                self.maybe_probe_connectivity();
            }
            LibraryUpdate::HomeAlbumList { released, albums } => {
                let mut albums = albums;
                if released {
                    // byYear only orders by year; refine with OpenSubsonic releaseDate.
                    // Newest first. Only reorders the fetched page.
                    albums.sort_by_key(|a| std::cmp::Reverse(release_sort_key(a)));
                }
                let list: Vec<HomeServerAlbum> = albums
                    .iter()
                    .map(|a| HomeServerAlbum {
                        album_id: a.id.clone(),
                        album_name: a.name.clone(),
                        artist_name: a
                            .artist
                            .clone()
                            .unwrap_or_else(|| "Unknown Artist".to_string()),
                        year: a
                            .release_date
                            .and_then(|d| d.year)
                            .filter(|&y| y > 0)
                            .map(|y| y as u32)
                            .or(a.year),
                    })
                    .collect();
                let section = if released {
                    HomeSection::RecentlyReleased
                } else {
                    HomeSection::RecentlyAdded
                };
                let len = list.len();
                if released {
                    self.home.recently_released = list;
                } else {
                    self.home.recently_added = list;
                }
                if self.home.active_section == section {
                    self.home.selected_index = self.home.selected_index.min(len.saturating_sub(1));
                }
            }
            LibraryUpdate::Playlists(playlists) => {
                self.playlist_overlay.playlists = crate::state::LoadingState::Loaded(playlists);
                self.playlist_overlay.selected_playlist_index = 0;
                self.sync_playlist_tracks_for_selection();
            }
            LibraryUpdate::PlaylistTracks { playlist_id, songs } => {
                // Ignore stale results if the user navigated to a different playlist
                // while this fetch was in flight.
                if self.playlist_overlay.loaded_playlist_id.as_deref() == Some(&playlist_id) {
                    self.playlist_overlay
                        .tracks_cache
                        .insert(playlist_id.clone(), songs.clone());
                    self.playlist_overlay.tracks = LoadingState::Loaded(songs);
                    self.playlist_overlay.selected_track_index = 0;
                    self.playlist_overlay.tracks_scroll = 0;
                }
            }
            LibraryUpdate::PlaylistTracksError { playlist_id, error } => {
                if self.playlist_overlay.loaded_playlist_id.as_deref() == Some(&playlist_id) {
                    self.playlist_overlay.loaded_playlist_id = None;
                    self.playlist_overlay.tracks = LoadingState::Error(error.clone());
                    crate::debug::log(format!("get_playlist({playlist_id}) failed — {error}"));
                    self.flash_status_secs("Could not load playlist tracks", 4);
                }
            }
            LibraryUpdate::PlaylistCreated(p) => {
                // Append new playlist and select it.
                match &mut self.playlist_overlay.playlists {
                    LoadingState::Loaded(ref mut list) => {
                        self.playlist_overlay.selected_playlist_index = list.len();
                        list.push(p);
                    }
                    _ => {
                        self.playlist_overlay.playlists = LoadingState::Loaded(vec![p]);
                        self.playlist_overlay.selected_playlist_index = 0;
                    }
                }
                self.sync_playlist_tracks_for_selection();
            }
            LibraryUpdate::PlaylistDeleted(id) => {
                if let LoadingState::Loaded(ref mut list) = self.playlist_overlay.playlists {
                    list.retain(|p| p.id != id);
                    let max = list.len().saturating_sub(1);
                    self.playlist_overlay.selected_playlist_index =
                        self.playlist_overlay.selected_playlist_index.min(max);
                }
                if self.playlist_overlay.loaded_playlist_id.as_deref() == Some(&id) {
                    self.playlist_overlay.tracks = LoadingState::NotLoaded;
                    self.playlist_overlay.loaded_playlist_id = None;
                }
                self.sync_playlist_tracks_for_selection();
            }
            LibraryUpdate::PlaylistRenamed { id, new_name } => {
                if let LoadingState::Loaded(ref mut list) = self.playlist_overlay.playlists {
                    if let Some(p) = list.iter_mut().find(|p| p.id == id) {
                        p.name = new_name;
                    }
                }
            }
            LibraryUpdate::PlaylistTrackAdded { playlist_name, .. } => {
                self.status_flash = Some((
                    format!("Added to {}", playlist_name),
                    Instant::now() + Duration::from_secs(2),
                ));
            }
            LibraryUpdate::PlaylistTrackRemoved {
                _playlist_id: _,
                index,
            } => {
                if let LoadingState::Loaded(ref mut songs) = self.playlist_overlay.tracks {
                    if index < songs.len() {
                        songs.remove(index);
                    }
                    let max = songs.len().saturating_sub(1);
                    self.playlist_overlay.selected_track_index =
                        self.playlist_overlay.selected_track_index.min(max);
                }
            }
            LibraryUpdate::PlaylistsForPicker(playlists) => {
                self.playlist_overlay.playlists = LoadingState::Loaded(playlists.clone());
                if let Some(ref mut picker) = self.playlist_picker {
                    picker.playlists = playlists;
                    picker.loading = false;
                }
            }
            LibraryUpdate::MusicFolders(result) => {
                self.folders.roots = match result {
                    Ok(roots) => {
                        if self.folders.selected_dir.is_none() && !roots.is_empty() {
                            self.folders.selected_dir = Some(0);
                        }
                        if roots.len() == 1 && self.folders.path.is_empty() {
                            let id = roots[0].id.clone();
                            let name = roots[0].name.clone();
                            self.folder_enter_music_library_root(id, name);
                        }
                        LoadingState::Loaded(roots)
                    }
                    Err(e) => LoadingState::Error(e),
                };
                if self.browse_files() {
                    self.sync_folder_preview_from_left();
                }
            }
            LibraryUpdate::MusicDirectory { id, result } => {
                let loaded = match result {
                    Ok(listing) => LoadingState::Loaded(listing),
                    Err(e) => LoadingState::Error(e),
                };
                self.folders.listings.insert(id.clone(), loaded);

                match self.folders.listings.get(&id) {
                    Some(LoadingState::Loaded(listing)) => {
                        if self.browse_files() && self.folders.current_dir_id() == Some(id.as_str())
                        {
                            if self.folders.folder_default_row_pending {
                                let row = folder_left_default_row(
                                    listing,
                                    self.browser_column_filter(BrowserColumn::Artists),
                                );
                                self.folders.selected_dir = Some(row);
                                self.folders.folder_default_row_pending = false;
                            } else if self.folders.selected_dir.is_none() {
                                let row = folder_left_default_row(
                                    listing,
                                    self.browser_column_filter(BrowserColumn::Artists),
                                );
                                self.folders.selected_dir = Some(row);
                            }
                        }
                    }
                    Some(LoadingState::Error(_)) => {
                        if self.browse_files() && self.folders.current_dir_id() == Some(id.as_str())
                        {
                            self.folders.folder_default_row_pending = false;
                        }
                    }
                    _ => {}
                }

                if self.browse_files() {
                    self.sync_folder_preview_from_left();
                }

                if let Some(LoadingState::Loaded(listing)) = self.folders.listings.get(&id) {
                    if self.browse_files()
                        && self.folders.preview_dir_id.as_deref() == Some(id.as_str())
                    {
                        let rows = folder_preview_rows(
                            listing,
                            self.browser_column_filter(BrowserColumn::Tracks),
                        );
                        let max_r = rows.len().saturating_sub(1);
                        self.folders.preview_selected_row =
                            self.folders.preview_selected_row.min(max_r);
                    }
                }
            }
            LibraryUpdate::LibraryIndexRefreshComplete { result } => {
                self.library_index_refreshing = false;
                self.library_index_refresh_started = None;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                match result {
                    Ok(LibraryIndexRefreshed {
                        index,
                        forced,
                        warning_count,
                        saved_at,
                    }) => {
                        // Disk save already ran off the UI thread in the refresh task.
                        self.library_index_refreshed_at = Some(now);
                        if let Some(index) = index {
                            self.library_index_saved_at = saved_at;
                            self.library_index_tracks = index.tracks;
                            self.library_index_disc_titles = index.disc_titles;
                            self.library_index_by_id =
                                crate::library_index::index_by_id(&self.library_index_tracks);
                            self.index_browse = Some(index.snapshot);
                            // Snapshot positions refer to the old track list.
                            self.offline_browse = None;
                        } else if saved_at.is_some() {
                            self.library_index_saved_at = saved_at;
                        }
                        release_freed_heap();
                        if !self.server_reachable {
                            self.prepare_offline_browse();
                            if self.browser_browse_mode == BrowseMode::Albums {
                                self.library.tracks.clear();
                                self.fetch_flat_albums();
                            } else if self.browser_browse_mode != BrowseMode::Files {
                                self.library.albums.clear();
                                self.library.tracks.clear();
                                self.fetch_artists();
                            }
                        } else if self.browser_browse_mode == BrowseMode::Albums {
                            self.abort_all_browse_fetches();
                            self.library.tracks.clear();
                            self.fetch_flat_albums();
                        } else if self.browser_browse_mode != BrowseMode::Files {
                            // Rebuild Browse columns from the new index (instant, no network).
                            self.abort_all_browse_fetches();
                            self.library.albums.clear();
                            self.library.tracks.clear();
                            self.fetch_artists();
                        }
                        self.merge_server_starred();
                        let msg =
                            if warning_count > 0 {
                                format!(
                                "Library index {} ({warning_count} fetch warnings — see cache log)",
                                if forced { "refresh complete" } else { "updated" }
                            )
                            } else if forced {
                                "Library index refresh complete".into()
                            } else {
                                "Library index updated".into()
                            };
                        self.status_flash = Some((
                            msg,
                            Instant::now()
                                + Duration::from_secs(if warning_count > 0 { 5 } else { 2 }),
                        ));
                        if forced && self.config.library_notify_on_forced_index_refresh {
                            crate::desktop_notify::spawn_forced_library_index_complete();
                        }
                    }
                    Err(e) => {
                        self.status_flash = Some((
                            format!("Library index refresh failed: {e}"),
                            Instant::now() + Duration::from_secs(5),
                        ));
                    }
                }
            }
            LibraryUpdate::LibraryServerAppendQueueComplete { result } => {
                self.library_server_append_fetching = false;
                self.library_server_append_started = None;
                match result {
                    Ok(tracks) => {
                        let n = tracks.len();
                        if n == 0 {
                            self.flash_status_secs("No tracks found in library", 5);
                            return;
                        }
                        let was_empty = self.queue.songs.is_empty();
                        self.enqueue_append(tracks);
                        self.play_if_queue_was_empty(was_empty);
                    }
                    Err(e) => {
                        self.flash_status_secs(format!("Library fetch failed: {e}"), 6);
                    }
                }
            }
            LibraryUpdate::ScrobbleResult {
                entry,
                artist,
                title,
                result,
                from_live,
            } => self.handle_scrobble_result(entry, artist, title, result, from_live),
            LibraryUpdate::StarToggled {
                id,
                kind,
                was_starred,
                error,
            } => {
                if let Some(e) = error {
                    self.flash_status_secs(format!("Favorite failed: {e}"), 5);
                } else {
                    let new_starred = if was_starred {
                        None
                    } else {
                        Some(String::new())
                    };
                    self.set_item_starred(kind, &id, new_starred);
                    self.flash_status(if was_starred {
                        "Removed from favorites"
                    } else {
                        "Added to favorites"
                    });
                    if !was_starred
                        && kind == FavoriteKind::Song
                        && self.config.cache_enabled
                        && self.config.cache_starred
                    {
                        let album_id = self
                            .library_index_by_id
                            .get(&id)
                            .and_then(|&i| self.library_index_tracks.get(i))
                            .and_then(|s| s.album_id.clone())
                            .or_else(|| {
                                self.queue
                                    .songs
                                    .iter()
                                    .find(|s| s.id == id)
                                    .and_then(|s| s.album_id.clone())
                            });
                        if let Some(album_id) = album_id.filter(|a| !a.is_empty()) {
                            if !self.cache.get_const(&id) {
                                let suffix = self.suffix_for_song_id(&id);
                                self.spawn_cache_download(&id, &album_id, suffix.as_deref());
                            }
                        }
                    } else if !was_starred
                        && kind == FavoriteKind::Album
                        && self.config.cache_enabled
                        && self.config.cache_starred_albums
                    {
                        self.spawn_prefetch_album_cache(&id);
                    }
                    self.fetch_starred();
                }
            }
            LibraryUpdate::RatingSet {
                id,
                kind,
                rating,
                error,
            } => {
                if let Some(e) = error {
                    self.flash_status_secs(format!("Rating failed: {e}"), 5);
                } else {
                    let stored = if rating == 0 { None } else { Some(rating) };
                    self.set_item_rating(kind, &id, stored);
                    self.flash_status(if rating == 0 {
                        "Rating cleared"
                    } else {
                        "Rating updated"
                    });
                    if kind == FavoriteKind::Song {
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        self.mpris_emit_props();
                    }
                }
            }
            LibraryUpdate::PrefetchStarredCache(tracks) => {
                let uncached: Vec<_> = tracks
                    .into_iter()
                    .filter(|(sid, _, _)| !self.cache.get_const(sid))
                    .collect();
                if !uncached.is_empty() {
                    self.spawn_prefetch_starred_downloads(uncached);
                }
            }
            LibraryUpdate::StarredFetched(result) => {
                self.favorites_overlay.loading = false;
                match result {
                    Ok(starred) => {
                        self.favorites_overlay.error = None;
                        self.favorites_overlay.offline_snapshot = false;
                        self.apply_server_starred(starred);
                        self.maybe_prefetch_starred_cache();
                    }
                    Err(e) => {
                        if self.favorites_overlay.visible {
                            if self.open_offline_favorites_snapshot() {
                                self.favorites_overlay.error = None;
                            } else {
                                self.favorites_overlay.error = Some(e);
                            }
                        }
                    }
                }
            }
            LibraryUpdate::ServerSearchResults { query, result } => {
                // `last_query` is set when a search is submitted; ignore superseded responses.
                if self.server_search_overlay.last_query.as_ref() != Some(&query) {
                    return;
                }
                self.apply_server_search_results(query, result);
            }
            LibraryUpdate::ConnectivityChanged { reachable, forced } => {
                self.apply_connectivity_changed(reachable, forced);
            }
            LibraryUpdate::StartupPingOk => {
                self.after_startup_ping_ok();
            }
            LibraryUpdate::StartupPingAuthFailed { detail } => {
                self.startup_ping_pending = false;
                self.startup_auth_error = Some(detail);
                self.should_quit = true;
            }
            LibraryUpdate::StartupPingUnreachable { detail } => {
                self.startup_ping_pending = false;
                // Same path as a mid-session connectivity drop; stderr would corrupt
                // the alternate screen, so the reason goes to the status bar.
                self.apply_connectivity_changed(false, false);
                let label = self.server_label();
                self.flash_status_secs(
                    format!("Could not reach {label} ({detail}) — offline mode"),
                    8,
                );
            }
            LibraryUpdate::BrowseArtistRatings(ratings) => {
                if let LoadingState::Loaded(artists) = &mut self.library.artists {
                    for (id, rating) in ratings {
                        if let Some(artist) = artists.iter_mut().find(|a| a.id == id) {
                            artist.user_rating = Some(rating);
                        }
                    }
                }
            }
            LibraryUpdate::BrowseAlbumRatings {
                artist_id,
                artist_rating,
                album_ratings,
            } => {
                if let Some(rating) = artist_rating {
                    if let LoadingState::Loaded(artists) = &mut self.library.artists {
                        if let Some(artist) = artists.iter_mut().find(|a| a.id == artist_id) {
                            artist.user_rating = Some(rating);
                        }
                    }
                }
                if let Some(LoadingState::Loaded(albums)) = self.library.albums.get_mut(&artist_id)
                {
                    for (id, rating) in album_ratings {
                        if let Some(album) = albums.iter_mut().find(|a| a.id == id) {
                            album.user_rating = Some(rating);
                        }
                    }
                }
            }
            LibraryUpdate::RadioStations(result) => match result {
                Ok(stations) => {
                    self.radio.stations = LoadingState::Loaded(stations);
                    if let LoadingState::Loaded(list) = &self.radio.stations {
                        if self.radio.selected >= list.len() {
                            self.radio.selected = list.len().saturating_sub(1);
                        }
                        if self.radio_now_playing_active() {
                            self.sync_radio_selection_from_playback();
                        }
                    }
                }
                Err(e) => {
                    self.radio.stations = LoadingState::Error(e);
                }
            },
            LibraryUpdate::RadioMutation(result) => {
                self.radio.input_mode = RadioInputMode::Normal;
                match result {
                    Ok(()) => {
                        self.flash_status("Radio stations updated");
                        self.fetch_radio_stations();
                    }
                    Err(e) => self.flash_status_secs(format!("Radio: {e}"), 5),
                }
            }
        }
    }

    // ── Player event ingestion ────────────────────────────────────────────────

    fn scrobble_track_started(&mut self, song: &ratune_subsonic::Song) {
        if Self::is_radio_song(song) {
            return;
        }
        self.play_recorded = false;
        self.audioscrobbler_scrobbled = false;
        self.track_started_at = Some(ratune_scrobble::TrackInfo::now_secs());
        if self.remote_available() {
            if self.config.scrobble_to_server {
                crate::scrobble::spawn_subsonic_now_playing(self.subsonic.clone(), song.id.clone());
            }
            if let Some(client) = self.scrobble_client.clone() {
                crate::scrobble::spawn_now_playing(client, crate::scrobble::track_from_song(song));
            }
        }
    }

    fn try_record_listen(&mut self, elapsed: Duration, total: Option<Duration>) {
        let Some(song) = self.playback.current_song.clone() else {
            return;
        };
        if Self::is_radio_song(&song) {
            return;
        }

        if !self.play_recorded {
            let threshold =
                ratune_scrobble::play_threshold(total, self.config.scrobble_local_threshold);
            if elapsed >= threshold {
                let record = PlayRecord {
                    song_id: song.id.clone(),
                    album_id: song.album_id.clone().unwrap_or_default(),
                    artist_id: song.artist_id.clone().unwrap_or_default(),
                    artist_name: song.artist.clone().unwrap_or_default(),
                    album_name: song.album.clone().unwrap_or_default(),
                    track_name: song.title.clone(),
                    played_at: PlayRecord::now_secs(),
                    duration_secs: song.duration.map(|d| d as u64).unwrap_or(0),
                };
                self.history.record_play(record);
                if self.player_mode == PlayerMode::Daemon {
                    let _ = self.history.save(&crate::history::history_path());
                }
                if self.remote_available() && self.config.scrobble_to_server {
                    crate::scrobble::spawn_subsonic_scrobble(
                        self.subsonic.clone(),
                        song.id.clone(),
                    );
                }
                self.play_recorded = true;
            }
        }

        if !self.audioscrobbler_scrobbled
            && self.remote_available()
            && self.scrobble_client.is_some()
            && ratune_scrobble::audioscrobbler_eligible(
                total,
                self.config.scrobble_audioscrobbler_rules,
            )
        {
            let threshold = ratune_scrobble::play_threshold(
                total,
                self.config.scrobble_audioscrobbler_rules.listen,
            );
            if elapsed >= threshold {
                if let Some(client) = self.scrobble_client.clone() {
                    let track = crate::scrobble::track_from_song(&song);
                    let ts = self
                        .track_started_at
                        .unwrap_or_else(ratune_scrobble::TrackInfo::now_secs);
                    crate::scrobble::spawn_audioscrobbler_scrobble(
                        client,
                        track,
                        ts,
                        self.library_tx.clone(),
                        true,
                    );
                }
                self.audioscrobbler_scrobbled = true;
            }
        }
    }

    pub fn spawn_scrobble_queue_flush(&mut self) {
        if !self.remote_available() {
            return;
        }
        if self.scrobble_client.is_none() || self.scrobble_queue.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.scrobble_queue.entries);
        self.persist_scrobble_queue();
        if let Some(client) = self.scrobble_client.clone() {
            crate::scrobble::spawn_flush_scrobble_queue(client, entries, self.library_tx.clone());
        }
    }

    pub fn persist_scrobble_queue(&self) {
        if let Err(e) = self.scrobble_queue.save(&self.scrobble_queue_path) {
            eprintln!("warn: could not save scrobble queue: {e:#}");
        }
    }

    fn handle_scrobble_result(
        &mut self,
        entry: crate::scrobble_queue::QueuedScrobble,
        artist: String,
        title: String,
        result: Result<(), String>,
        from_live: bool,
    ) {
        match result {
            Ok(()) => {
                self.scrobble_queue.entries.retain(|e| e != &entry);
                self.persist_scrobble_queue();
                self.scrobble_ok_until = Some(Instant::now() + Duration::from_secs(10));
                let msg = if from_live {
                    format!("Scrobbled: {artist} — {title}")
                } else {
                    format!("Scrobble sent: {artist} — {title}")
                };
                self.flash_status_secs(msg, 4);
                if !self.scrobble_queue.is_empty() {
                    self.spawn_scrobble_queue_flush();
                }
            }
            Err(e) => {
                if from_live {
                    self.scrobble_queue.push(entry);
                    self.persist_scrobble_queue();
                    let pending = self.scrobble_queue.len();
                    self.flash_status_secs(format!("Scrobble queued ({pending} pending): {e}"), 6);
                } else {
                    self.scrobble_queue.push(entry);
                    self.persist_scrobble_queue();
                }
            }
        }
    }

    pub fn get_replay_gain_mode(&self) -> SongReplayGainMode {
        self.playback.replay_gain_mode
    }

    pub fn get_replay_gain(&self) -> Option<f32> {
        self.playback.replay_gain
    }

    // use self.playback instead? maybe self gets overwritten?
    pub fn update_replay_gain_mode(
        &mut self,
        album_id: Option<&String>,
        prev_album_id: Option<&String>,
        next_album_id: Option<&String>,
    ) -> SongReplayGainMode {
        self.playback.replay_gain_mode = match self.config.replay_gain {
            SongReplayGainMode::Auto => {
                if album_id.is_some_and(|album_id| {
                    prev_album_id.is_some_and(|a| a == album_id)
                        || next_album_id.is_some_and(|a| a == album_id)
                }) {
                    SongReplayGainMode::Album
                } else {
                    SongReplayGainMode::Track
                }
            }
            m => m,
        };
        self.playback.replay_gain_mode
    }

    pub fn handle_player_event(&mut self, event: PlayerEvent) {
        let client = self.player_mode == PlayerMode::Client;
        let daemon = self.player_mode == PlayerMode::Daemon;
        let progress_only = matches!(&event, PlayerEvent::Progress { .. });
        match event {
            PlayerEvent::TrackStarted => {
                self.playback.paused = false;
                if let Some(song) = self.playback.current_song.clone() {
                    if Self::is_radio_song(&song) {
                        self.playback.player_loaded = true;
                        if !daemon {
                            let station = match &self.radio.stations {
                                LoadingState::Loaded(stations) => {
                                    Self::radio_station_for_song(&song, stations).cloned()
                                }
                                _ => None,
                            };
                            if let Some(station) = station {
                                let cache_key = station.art_cache_key();
                                let needs_fetch = self
                                    .art_cache
                                    .as_ref()
                                    .map(|(cached_id, _)| cached_id != &cache_key)
                                    .unwrap_or(true)
                                    || self
                                        .art_cache
                                        .as_ref()
                                        .is_some_and(|(cached_id, _)| cached_id == &cache_key)
                                        && self.art_cache_decoded.is_none();
                                if needs_fetch {
                                    self.apply_dynamic_accent(None);
                                    self.fetch_radio_station_art(&station);
                                } else if self.art_cache_decoded.is_some() {
                                    let accent = self.accent_from_art_cache();
                                    self.apply_dynamic_accent(accent);
                                }
                            }
                        }
                        return;
                    }
                }
                if let Some(song) = self.queue.current().cloned() {
                    if !daemon {
                        // Fetch cover art when the track has one and it differs from cache.
                        let cover_id = song.cover_art.clone();
                        if let Some(ref cid) = cover_id {
                            let needs_fetch = self
                                .art_cache
                                .as_ref()
                                .map(|(cached_id, _)| cached_id != cid)
                                .unwrap_or(true);
                            if needs_fetch {
                                self.apply_dynamic_accent(None);
                                self.fetch_cover_art(cid.clone());
                            } else if self.art_cache.is_some() {
                                let accent = self.accent_from_art_cache();
                                self.apply_dynamic_accent(accent);
                            }
                        } else {
                            self.apply_dynamic_accent(None);
                        }
                        if self.should_fetch_lyrics() {
                            let cached_for_song = self
                                .lyrics_cache
                                .as_ref()
                                .map(|(id, _)| id == &song.id)
                                .unwrap_or(false);
                            if !cached_for_song {
                                self.fetch_lyrics(
                                    song.id.clone(),
                                    song.artist.clone().unwrap_or_default(),
                                    song.title.clone(),
                                    song.album.clone().unwrap_or_default(),
                                );
                            }
                        }
                    }
                    if !client {
                        // A streamed track is cached from the player's own download
                        // (`TrackDownloaded`), which then prefetches what comes next.
                        if self.cache.get_const(&song.id) {
                            self.prefetch_upcoming();
                        }
                        self.scrobble_track_started(&song);
                    }
                    self.playback.current_song = Some(song);
                }
            }
            PlayerEvent::Progress { elapsed, total } => {
                self.playback.elapsed = elapsed;
                self.playback.total = total;
                if !client {
                    self.try_record_listen(elapsed, total);
                }
            }
            PlayerEvent::AboutToFinish => {
                if client {
                    // Daemon owns gapless enqueue.
                } else if let Some(next) = self.queue.peek_next().cloned() {
                    let duration = next
                        .duration
                        .map(|s| std::time::Duration::from_secs(u64::from(s)));
                    self.playback.replay_gain = next.replay_gain.amplification_db(
                        self.update_replay_gain_mode(
                            next.album_id.as_ref(),
                            self.playback
                                .current_song
                                .as_ref()
                                .and_then(|s| s.album_id.clone())
                                .as_ref(),
                            self.queue
                                .songs
                                .get(self.queue.cursor + 2)
                                .and_then(|s| s.album_id.clone())
                                .as_ref(),
                        ),
                    );
                    match self.resolve_playback(&next) {
                        ResolvedPlayback::Cached(path) => {
                            self.gapless_cached_song_id = Some(next.id.clone());
                            self.send_player(PlayerCommand::EnqueueNextCached {
                                path,
                                duration,
                                replay_gain: self.get_replay_gain(),
                            });
                        }
                        ResolvedPlayback::Url(url) => {
                            self.gapless_cached_song_id = None;
                            self.send_player(PlayerCommand::EnqueueNext {
                                url,
                                duration,
                                replay_gain: self.get_replay_gain(),
                            });
                        }
                        ResolvedPlayback::UnavailableOffline => {
                            self.gapless_cached_song_id = None;
                        }
                    }
                }
            }
            PlayerEvent::TrackAdvanced => {
                if client {
                    // Queue cursor comes from the daemon snapshot.
                } else {
                    self.advance_queue(self.queue.consume);
                    self.playback.paused = false;
                    self.playback.elapsed = std::time::Duration::ZERO;
                    if let Some(song) = self.queue.current().cloned() {
                        if !daemon {
                            let cover_id = song.cover_art.clone();
                            if let Some(ref cid) = cover_id {
                                let needs_fetch = self
                                    .art_cache
                                    .as_ref()
                                    .map(|(cached_id, _)| cached_id != cid)
                                    .unwrap_or(true);
                                if needs_fetch {
                                    self.apply_dynamic_accent(None);
                                    self.fetch_cover_art(cid.clone());
                                } else if self.art_cache.is_some() {
                                    let accent = self.accent_from_art_cache();
                                    self.apply_dynamic_accent(accent);
                                }
                            } else {
                                self.apply_dynamic_accent(None);
                            }
                            if self.should_fetch_lyrics() {
                                let cached_for_song = self
                                    .lyrics_cache
                                    .as_ref()
                                    .map(|(id, _)| id == &song.id)
                                    .unwrap_or(false);
                                if !cached_for_song {
                                    self.fetch_lyrics(
                                        song.id.clone(),
                                        song.artist.clone().unwrap_or_default(),
                                        song.title.clone(),
                                        song.album.clone().unwrap_or_default(),
                                    );
                                }
                            }
                        }
                        if self.cache.get_const(&song.id) {
                            self.prefetch_upcoming();
                        }
                        self.scrobble_track_started(&song);
                        self.playback.current_song = Some(song);
                    }
                }
            }
            PlayerEvent::TrackDownloaded(track) => self.cache_streamed_track(&track),
            PlayerEvent::IcyMetadata { stream_title, gen } => {
                if gen == self.play_gen {
                    self.apply_icy_metadata(&stream_title);
                }
            }
            PlayerEvent::TrackEnded => {
                if client {
                    // Queue advance is applied from the daemon snapshot.
                } else if self
                    .playback
                    .current_song
                    .as_ref()
                    .is_some_and(Self::is_radio_song)
                {
                    self.playback.current_song = None;
                    self.playback.player_loaded = false;
                    self.playback.elapsed = Duration::ZERO;
                    self.playback.total = None;
                    return;
                } else if self.advance_queue(self.queue.consume) {
                    self.play_current();
                } else if self.queue.songs.is_empty() {
                    self.handle_clear_queue();
                } else {
                    self.playback.current_song = None;
                    self.playback.elapsed = std::time::Duration::ZERO;
                }
            }
            PlayerEvent::SeekUnavailable => {
                self.flash_status("Can't seek there yet — track still downloading");
            }
            PlayerEvent::OutputLost(_) => {
                self.flash_status_secs("Audio output lost — reconnecting…", 12);
            }
            PlayerEvent::OutputUnavailable(_) => {
                if self.playback.player_loaded {
                    self.playback.paused = true;
                }
                self.flash_status_secs("No audio output — paused. Resume to try again", 12);
            }
            PlayerEvent::OutputRestored => self.flash_status("Audio output restored"),
            PlayerEvent::Error(e) => {
                // Corrupt / unreadable cache: drop the bad file and re-stream once when online.
                // Skip when this TUI is a daemon client (the daemon owns playback recovery).
                if !client && self.try_recover_corrupt_cache(&e) {
                    return;
                }
                // Never eprintln here. Stderr draws over the alternate-screen TUI.
                self.playback.player_loaded = false;
                self.status_flash = Some((
                    humanize_playback_error(&e),
                    Instant::now() + Duration::from_secs(12),
                ));
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if self.mpris.is_some() {
                if progress_only {
                    self.mpris_touch_snapshot_only();
                    // Spec: `Position` must not emit PropertiesChanged on tick. Many shells
                    // and widgets never poll `Get(Position)` and only resync on `Seeked` or
                    // `PlaybackStatus`. Emit `Seeked` on each progress update (~500 ms) so
                    // the displayed time advances while playing.
                    if let Some(link) = &self.mpris {
                        link.notify_seeked(self.playback.elapsed);
                    }
                } else {
                    self.mpris_emit_props();
                }
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn mpris_touch_snapshot_only(&mut self) {
        if let Some(link) = &self.mpris {
            crate::mpris::write_snapshot(self, &link.snapshot);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn mpris_emit_props(&mut self) {
        if let Some(link) = &self.mpris {
            crate::mpris::write_snapshot(self, &link.snapshot);
            link.notify_refresh();
        }
    }

    /// Push current playback state to MPRIS (call after registering the link).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn mpris_sync_now(&mut self) {
        self.mpris_emit_props();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn mpris_emit_seek(&mut self, pos: std::time::Duration) {
        if let Some(link) = &self.mpris {
            crate::mpris::write_snapshot(self, &link.snapshot);
            link.notify_seeked(pos);
            link.notify_refresh();
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn mpris_after_action(&mut self, action: &Action) {
        use crate::action::Action::*;
        // Search dispatches per keystroke. Skip D-Bus work for those.
        if matches!(
            action,
            SearchStart
                | SearchInput(_)
                | SearchBackspace
                | SearchConfirm
                | SearchCancel
                | HelpScrollUp
                | HelpScrollDown
        ) {
            return;
        }
        let Some(link) = &self.mpris else {
            return;
        };
        crate::mpris::write_snapshot(self, &link.snapshot);
        match action {
            SeekForward | SeekBackward | SeekTo(_) => {
                link.notify_seeked(self.playback.elapsed);
                link.notify_refresh();
            }
            _ => {
                link.notify_refresh();
            }
        }
    }

    /// Show playback as stopped after sending [`PlayerCommand::Stop`]. A library track
    /// stays selected so Play can restart it. A radio station is cleared, because a
    /// station that isn't loaded is shown as buffering.
    #[cfg(unix)]
    pub(crate) fn mark_stopped(&mut self) {
        self.playback.player_loaded = false;
        self.playback.elapsed = Duration::ZERO;
        self.playback.paused = true;
        if self.radio_now_playing_active() {
            self.playback.current_song = None;
            self.playback.total = None;
        }
    }

    /// Handle OS media remote control (Linux MPRIS / macOS Now Playing).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn handle_mpris_control(&mut self, c: crate::mpris::MprisControl) {
        use crate::mpris::MprisControl::*;
        match c {
            PlayPause => {
                self.dispatch(Action::PlayPause);
                return;
            }
            Next => {
                self.dispatch(Action::NextTrack);
                return;
            }
            Previous => {
                self.dispatch(Action::PrevTrack);
                return;
            }
            Pause => {
                if self.playback.player_loaded && !self.playback.paused {
                    self.playback.paused = true;
                    self.send_player(PlayerCommand::Pause);
                }
            }
            Play => {
                if !self.playback.player_loaded && self.queue.current().is_some() {
                    self.play_current();
                } else if self.playback.paused {
                    self.playback.paused = false;
                    self.send_player(PlayerCommand::Resume);
                }
            }
            Stop => {
                self.send_player(PlayerCommand::Stop);
                self.mark_stopped();
            }
            SeekDelta(dt_micros) => {
                let cur = self.playback.elapsed.as_micros() as i128;
                let target = cur + i128::from(dt_micros);
                let clamped_low = target.max(0);
                let max_micros = self
                    .playback
                    .total
                    .map(|t| t.as_micros() as i128)
                    .unwrap_or(clamped_low);
                let final_micros = clamped_low.min(max_micros).max(0);
                let new_pos = std::time::Duration::from_micros(final_micros as u64);
                self.send_player(PlayerCommand::Seek(new_pos));
                self.playback.elapsed = new_pos;
                self.mpris_emit_seek(new_pos);
                return;
            }
            SetPosition {
                track_path,
                position_micros,
            } => {
                let Some(song) = self.playback.current_song.as_ref() else {
                    return;
                };
                if !track_path.is_empty() {
                    let expected = crate::mpris::dbus_track_path_for_song_id(&song.id);
                    if track_path != expected {
                        return;
                    }
                }
                let mut new_pos = std::time::Duration::from_micros(position_micros.max(0) as u64);
                if let Some(total) = self.playback.total {
                    new_pos = new_pos.min(total);
                }
                self.send_player(PlayerCommand::Seek(new_pos));
                self.playback.elapsed = new_pos;
                self.mpris_emit_seek(new_pos);
                return;
            }
            SetVolume(v) => {
                let pct = (v.clamp(0.0, 1.0) * 100.0).round() as u8;
                self.config.default_volume = pct;
                self.send_player(PlayerCommand::SetVolume(
                    self.config.default_volume as f32 / 100.0,
                ));
            }
            Quit => {
                self.dispatch(Action::Quit);
                return;
            }
        }
        self.mpris_emit_props();
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn handle_mpris_control(&mut self, _c: crate::mpris::MprisControl) {}

    /// Send a PlayUrl command for the song the queue cursor points at.
    fn play_current(&mut self) {
        if self.player_mode == PlayerMode::Client {
            if let Some(song) = self.queue.current().cloned() {
                self.np_pane_focus = NowPlayingPaneFocus::Queue;
                self.playback.replay_gain = song.replay_gain.amplification_db(
                    self.update_replay_gain_mode(
                        song.album_id.as_ref(),
                        self.queue
                            .peek_prev()
                            .as_ref()
                            .and_then(|s| s.album_id.clone())
                            .as_ref(),
                        self.queue
                            .peek_next()
                            .as_ref()
                            .and_then(|s| s.album_id.clone())
                            .as_ref(),
                    ),
                );
                self.playback.current_song = Some(song);
                self.playback.player_loaded = true;
                #[cfg(unix)]
                if let Some(ctrl) = &self.daemon_ctrl {
                    ctrl.send(crate::daemon::ClientMessage::SyncSession(
                        crate::daemon::SessionSnapshot::from_app(self),
                    ));
                    ctrl.send(crate::daemon::ClientMessage::PlayNow);
                }
            }
            return;
        }
        self.play_current_local();
    }

    fn play_current_local(&mut self) {
        if let Some(song) = self.queue.current().cloned() {
            self.np_pane_focus = NowPlayingPaneFocus::Queue;
            self.play_gen += 1;
            // Advance the prefetch gen so stale background downloads are discarded.
            self.prefetch_gen.fetch_add(1, Ordering::Release);
            let duration = song
                .duration
                .map(|s| std::time::Duration::from_secs(u64::from(s)));
            let song_id = song.id.clone();
            let resolved = self.resolve_playback(&song);
            self.playback.replay_gain = song.replay_gain.amplification_db(
                self.update_replay_gain_mode(
                    song.album_id.as_ref(),
                    self.queue
                        .peek_prev()
                        .and_then(|s| s.album_id.clone())
                        .as_ref(),
                    self.queue
                        .peek_next()
                        .and_then(|s| s.album_id.clone())
                        .as_ref(),
                ),
            );
            self.playback.current_song = Some(song);
            self.playback.player_loaded = true;
            let gen = self.play_gen;
            match resolved {
                ResolvedPlayback::Cached(path) => {
                    self.playback_from_cache = Some((song_id, gen));
                    self.send_player(PlayerCommand::PlayCached {
                        path,
                        duration,
                        gen,
                        replay_gain: self.get_replay_gain(),
                    });
                }
                ResolvedPlayback::Url(url) => {
                    self.playback_from_cache = None;
                    let _ = self.player_tx.send(PlayerCommand::PlayUrl {
                        url,
                        duration,
                        gen,
                        replay_gain: self.get_replay_gain(),
                    });
                }
                ResolvedPlayback::UnavailableOffline => {
                    self.playback_from_cache = None;
                    self.playback.player_loaded = false;
                    self.flash_status_secs("Track is not available in the offline cache", 6);
                }
            }
        }
    }

    /// After a cached play/enqueue decode failure: delete the bad file and fall back to streaming.
    ///
    /// Offline: keep the file (may still be useful later) and only flash a status notice.
    /// Returns `true` when the error was handled (caller should not show the raw failure).
    fn try_recover_corrupt_cache(&mut self, err: &str) -> bool {
        if err.starts_with("enqueue error:") {
            let Some(song_id) = self.gapless_cached_song_id.take() else {
                return false;
            };
            if !self.cache.get_const(&song_id) {
                return false;
            }
            let Some(next) = self.queue.peek_next().cloned() else {
                return false;
            };
            if next.id != song_id {
                return false;
            }
            if !self.remote_available() {
                self.flash_status_secs("Next track: cached file unreadable (offline)", 8);
                return true;
            }
            self.cache.remove(&song_id);
            let duration = next
                .duration
                .map(|s| std::time::Duration::from_secs(u64::from(s)));
            let url = self.song_stream_url(
                &next.id,
                &next.album_id.clone().unwrap_or_default(),
                next.suffix.as_deref(),
            );
            self.playback.replay_gain = next.replay_gain.amplification_db(
                self.update_replay_gain_mode(
                    next.album_id.as_ref(),
                    self.queue
                        .current()
                        .and_then(|s| s.album_id.clone())
                        .as_ref(),
                    self.queue
                        .songs
                        .get(self.queue.cursor + 2)
                        .and_then(|s| s.album_id.clone())
                        .as_ref(),
                ),
            );
            self.send_player(PlayerCommand::EnqueueNext {
                url,
                duration,
                replay_gain: self.get_replay_gain(),
            });
            self.flash_status_secs("Next track: bad cache — re-streaming", 5);
            return true;
        }

        let Some((song_id, gen)) = self.playback_from_cache.take() else {
            return false;
        };
        // Stale error from a previous play after the user already skipped.
        if gen != self.play_gen {
            return false;
        }
        if !self.cache.get_const(&song_id) {
            return false;
        }

        let current_matches = self
            .playback
            .current_song
            .as_ref()
            .is_some_and(|s| s.id == song_id);
        if !current_matches {
            return false;
        }

        if !self.remote_available() {
            // Keep the on-disk file offline — user may come back online and we can
            // invalidate+re-stream then, or the file may still be usable later.
            self.playback.player_loaded = false;
            self.flash_status_secs("Cached track unreadable (offline)", 8);
            return true;
        }

        self.cache.remove(&song_id);
        self.play_gen += 1;
        let duration = self
            .playback
            .current_song
            .as_ref()
            .and_then(|s| s.duration)
            .map(|s| std::time::Duration::from_secs(u64::from(s)));
        let album_id = self
            .playback
            .current_song
            .as_ref()
            .and_then(|s| s.album_id.clone())
            .unwrap_or_default();
        let suffix = self
            .playback
            .current_song
            .as_ref()
            .and_then(|s| s.suffix.clone());
        let url = self.song_stream_url(&song_id, &album_id, suffix.as_deref());
        let gen = self.play_gen;
        let replay_gain_mode = self.update_replay_gain_mode(
            Some(&album_id),
            self.queue
                .peek_prev()
                .and_then(|s| s.album_id.clone())
                .as_ref(),
            self.queue
                .peek_next()
                .and_then(|s| s.album_id.clone())
                .as_ref(),
        );
        self.playback.replay_gain = self
            .playback
            .current_song
            .as_ref()
            .and_then(|s| s.replay_gain.amplification_db(replay_gain_mode));
        self.playback.player_loaded = true;
        self.playback_from_cache = None;
        let _ = self.player_tx.send(PlayerCommand::PlayUrl {
            url,
            duration,
            gen,
            replay_gain: self.get_replay_gain(),
        });
        self.flash_status_secs("Cached track unreadable — re-streaming", 5);
        true
    }

    /// Resolve a Subsonic stream URL or a finished on-disk cache file for `song`.
    fn resolve_playback(&mut self, song: &ratune_subsonic::Song) -> ResolvedPlayback {
        if self.config.cache_enabled {
            if let Some(path) = self.cache.get(&song.id) {
                self.cache.touch(&song.id);
                return ResolvedPlayback::Cached(path);
            }
        }
        if !self.remote_available() {
            return ResolvedPlayback::UnavailableOffline;
        }
        let album_id = song.album_id.clone().unwrap_or_default();
        ResolvedPlayback::Url(self.song_stream_url(&song.id, &album_id, song.suffix.as_deref()))
    }

    /// Suffix for `song_id` from the queue, the current track, the library index, or starred songs.
    fn suffix_for_song_id(&self, song_id: &str) -> Option<String> {
        let nonempty =
            |suffix: &Option<String>| suffix.as_ref().filter(|s| !s.trim().is_empty()).cloned();
        self.playback
            .current_song
            .as_ref()
            .filter(|s| s.id == song_id)
            .and_then(|s| nonempty(&s.suffix))
            .or_else(|| {
                self.queue
                    .songs
                    .iter()
                    .find(|s| s.id == song_id)
                    .and_then(|s| nonempty(&s.suffix))
            })
            .or_else(|| {
                self.library_index_by_id
                    .get(song_id)
                    .and_then(|&i| self.library_index_tracks.get(i))
                    .and_then(|s| nonempty(&s.suffix))
            })
            .or_else(|| {
                self.server_starred
                    .as_ref()?
                    .songs()
                    .iter()
                    .find(|s| s.id == song_id)
                    .and_then(|s| nonempty(&s.suffix))
            })
    }

    /// Stream URL for the player; remembered so the finished download can be cached.
    fn song_stream_url(&mut self, song_id: &str, album_id: &str, suffix: Option<&str>) -> String {
        const REMEMBERED: usize = 8;
        let looked_up;
        let suffix = if suffix.is_some_and(|s| !s.trim().is_empty()) {
            suffix
        } else {
            looked_up = self.suffix_for_song_id(song_id);
            looked_up.as_deref()
        };
        let format = self.config.transcode_format(suffix).map(str::to_owned);
        let url = self
            .subsonic
            .stream_url(song_id, self.config.max_bit_rate, format.as_deref());
        if self.streamed_songs.len() >= REMEMBERED {
            self.streamed_songs.pop_front();
        }
        self.streamed_songs
            .push_back((url.clone(), song_id.to_string(), album_id.to_string()));
        url
    }

    /// Cache a track the player finished streaming, instead of downloading it again.
    fn cache_streamed_track(&mut self, track: &ratune_player::DownloadedTrack) {
        let Some(idx) = self
            .streamed_songs
            .iter()
            .position(|(u, _, _)| *u == track.url)
        else {
            return;
        };
        let Some((_, song_id, album_id)) = self.streamed_songs.remove(idx) else {
            return;
        };
        if !self.caching_tracks() {
            return;
        }
        if !self.cache.get_const(&song_id) {
            let _ = self.cache.put(&song_id, &album_id, &track.bytes());
        }
        let is_current = self
            .playback
            .current_song
            .as_ref()
            .is_some_and(|s| s.id == song_id);
        if is_current {
            self.prefetch_upcoming();
        }
    }

    /// Enabled in config and the cache directory is usable.
    fn caching_tracks(&self) -> bool {
        self.config.cache_enabled && self.cache.enabled
    }

    /// Cache the next two queued tracks in the background.
    ///
    /// Called once the current track is on disk, so these downloads don't compete
    /// with its stream for bandwidth.
    fn prefetch_upcoming(&mut self) {
        if !self.caching_tracks() {
            return;
        }
        let cursor = self.queue.cursor;
        let upcoming: Vec<(String, String, Option<String>)> = (1..=2usize)
            .filter_map(|offset| self.queue.songs.get(cursor + offset))
            .filter(|s| !self.cache.get_const(&s.id))
            .map(|s| {
                (
                    s.id.clone(),
                    s.album_id.clone().unwrap_or_default(),
                    s.suffix.clone(),
                )
            })
            .collect();
        for (song_id, album_id, suffix) in upcoming {
            self.spawn_cache_download(&song_id, &album_id, suffix.as_deref());
        }
    }

    #[must_use]
    pub fn is_radio_song(song: &ratune_subsonic::Song) -> bool {
        Self::is_radio_song_id(&song.id)
    }

    #[must_use]
    fn is_radio_song_id(song_id: &str) -> bool {
        song_id.starts_with(RADIO_SONG_ID_PREFIX)
    }

    fn song_from_radio_station(station: &InternetRadioStation) -> ratune_subsonic::Song {
        ratune_subsonic::Song {
            id: format!("{RADIO_SONG_ID_PREFIX}{}", station.id),
            title: station.name.clone(),
            artist: Some("Radio".into()),
            album: station.display_subtitle(),
            cover_art: Some(station.art_cache_key()),
            album_id: None,
            artist_id: None,
            album_artist: None,
            album_artist_id: None,
            album_artists: Vec::new(),
            album_user_rating: None,
            artist_user_rating: None,
            album_created: None,
            album_play_count: None,
            track: None,
            disc_number: None,
            year: None,
            genre: None,
            duration: None,
            bit_rate: None,
            content_type: None,
            suffix: None,
            size: None,
            path: None,
            starred: None,
            user_rating: None,
            replay_gain: SongReplayGainInfo {
                track_gain: None,
                album_gain: None,
                track_peak: None,
                album_peak: None,
            },
        }
    }

    fn apply_icy_metadata(&mut self, stream_title: &str) {
        let stream_title = ratune_subsonic::sanitize_terminal_text(stream_title.to_owned());
        let stream_title = stream_title.trim();
        if stream_title.is_empty() {
            return;
        }

        let Some(song) = self
            .playback
            .current_song
            .as_mut()
            .filter(|song| Self::is_radio_song(song))
        else {
            return;
        };
        let station = match &self.radio.stations {
            LoadingState::Loaded(stations) => Self::radio_station_for_song(song, stations),
            _ => None,
        };
        let station_name = match station {
            Some(station) => station.name.clone(),
            None if song.artist.as_deref() == Some("Radio") => song.title.clone(),
            None => song.album.clone().unwrap_or_else(|| "Radio".to_owned()),
        };
        if let Some((artist, title)) = split_icy_stream_title(stream_title) {
            song.artist = Some(artist.to_owned());
            song.title = title.to_owned();
        } else {
            song.artist = Some(station_name.clone());
            song.title = stream_title.to_owned();
        }
        song.album = Some(station_name);
    }

    /// Fetch internet radio stations for the picker and Now Playing radio pane.
    pub fn fetch_radio_stations(&mut self) {
        if !self.config.radio_enabled {
            return;
        }
        if !self.remote_available() {
            self.radio.stations = LoadingState::Error("Offline — radio unavailable".into());
            return;
        }
        self.radio.stations = LoadingState::Loading;
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let result = client
                .get_internet_radio_stations()
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(LibraryUpdate::RadioStations(result)).await;
        });
    }

    fn on_tab_entered(&mut self) {
        if self.active_tab == Tab::Home {
            self.refresh_home_data();
            self.home_art_needs_redraw = true;
        }
    }

    pub fn close_radio_picker(&mut self) {
        self.radio.picker_visible = false;
        self.radio.input_mode = RadioInputMode::Normal;
    }

    pub fn open_radio_picker(&mut self) {
        if !self.config.radio_enabled {
            return;
        }
        self.radio.picker_visible = true;
        if matches!(
            &self.radio.stations,
            LoadingState::NotLoaded | LoadingState::Error(_)
        ) {
            self.fetch_radio_stations();
        }
        self.sync_radio_selection_from_playback();
    }

    fn toggle_radio_picker(&mut self) {
        if !self.config.radio_enabled {
            return;
        }
        if self.radio.picker_visible && self.radio.input_mode.is_normal() {
            self.close_radio_picker();
        } else if !self.radio.picker_visible {
            self.open_radio_picker();
        }
    }

    fn play_radio_from_picker(&mut self) {
        self.play_selected_radio_station();
        self.close_radio_picker();
        self.clear_art_on_tab_switch();
        self.active_tab = Tab::NowPlaying;
        self.clear_browser_search();
    }

    #[must_use]
    pub fn radio_buffering(&self) -> bool {
        self.playback
            .current_song
            .as_ref()
            .is_some_and(Self::is_radio_song)
            && !self.playback.player_loaded
    }

    fn play_radio_station(&mut self, station: &InternetRadioStation) {
        if !self.config.radio_enabled {
            return;
        }
        self.play_gen += 1;
        self.prefetch_gen.fetch_add(1, Ordering::Release);
        let song = Self::song_from_radio_station(station);
        // Set now-playing metadata before spawning art fetch. Otherwise a fast favicon
        // response can arrive before `current_song` is set and be discarded as stale.
        self.playback.current_song = Some(song);
        self.np_pane_focus = NowPlayingPaneFocus::Radio;
        self.sync_radio_selection_from_playback();
        self.clear_now_playing_art_cache();
        self.apply_dynamic_accent(None);
        self.fetch_radio_station_art(station);
        self.playback.player_loaded = false;
        self.playback.paused = false;
        self.playback.elapsed = Duration::ZERO;
        self.playback.total = None;
        let url = station.stream_url.trim().to_string();
        if url.is_empty() {
            self.flash_status_secs("Radio: stream URL is empty", 5);
            return;
        }
        let gen = self.play_gen;
        self.send_player(PlayerCommand::PlayLiveStream { url, gen });
    }

    fn play_selected_radio_station(&mut self) {
        let station = match &self.radio.stations {
            LoadingState::Loaded(stations) => stations.get(self.radio.selected).cloned(),
            _ => None,
        };
        if let Some(station) = station {
            self.play_radio_station(&station);
        }
    }

    /// Mouse click on a visible row in the radio picker list.
    pub fn click_radio_row(&mut self, visible_row: usize) {
        let len = match &self.radio.stations {
            LoadingState::Loaded(stations) => stations.len(),
            _ => return,
        };
        let idx = self.radio.scroll + visible_row;
        if idx < len {
            self.radio.selected = idx;
            self.play_radio_from_picker();
        }
    }

    /// Mouse click on a playlist row in the playlist overlay left column.
    pub fn click_playlist_overlay_list(&mut self, index: usize) {
        if let LoadingState::Loaded(ref playlists) = self.playlist_overlay.playlists {
            if index < playlists.len() {
                self.playlist_overlay.focus = PlaylistFocus::List;
                self.playlist_overlay.selected_playlist_index = index;
                self.playlist_overlay.selected_track_index = 0;
                self.schedule_playlist_tracks_for_selection();
            }
        }
    }

    pub fn double_click_playlist_overlay_list(&mut self, index: usize) {
        self.click_playlist_overlay_list(index);
        self.sync_playlist_tracks_for_selection();
        self.handle_playlist_action(Action::PlaylistAppendAll);
    }

    /// Mouse click on a track row in the playlist overlay right column.
    pub fn click_playlist_overlay_track(&mut self, index: usize) {
        if let LoadingState::Loaded(ref songs) = self.playlist_overlay.tracks {
            if index < songs.len() {
                self.playlist_overlay.focus = PlaylistFocus::Tracks;
                self.playlist_overlay.selected_track_index = index;
            }
        }
    }

    pub fn double_click_playlist_overlay_track(&mut self, index: usize) {
        self.click_playlist_overlay_track(index);
        self.handle_playlist_action(Action::PlaylistAppendTrack);
    }

    /// Mouse click on a category row in the favorites overlay.
    pub fn click_favorites_category(&mut self, index: usize) {
        if index < FavoritesCategory::ALL.len() {
            self.favorites_overlay.focus = FavoritesFocus::Categories;
            self.favorites_overlay.selected_category_index = index;
            self.favorites_overlay.selected_item_index = 0;
            self.favorites_overlay.sync_category_from_index();
        }
    }

    pub fn double_click_favorites_category(&mut self, index: usize) {
        self.click_favorites_category(index);
        self.favorites_queue_action(false, FavoritesScope::All);
    }

    /// Mouse click on an item row in the favorites overlay.
    pub fn click_favorites_item(&mut self, index: usize) {
        let count = self.favorites_overlay.item_count();
        if index < count {
            self.favorites_overlay.focus = FavoritesFocus::Items;
            self.favorites_overlay.selected_item_index = index;
        }
    }

    pub fn double_click_favorites_item(&mut self, index: usize) {
        self.click_favorites_item(index);
        self.favorites_queue_action(false, FavoritesScope::Selected);
    }

    /// Mouse click on a category row in the server search overlay.
    pub fn click_server_search_category(&mut self, index: usize) {
        if index < FavoritesCategory::ALL.len() {
            self.server_search_overlay.focus = ServerSearchFocus::Categories;
            self.server_search_overlay.selected_category_index = index;
            self.server_search_overlay.selected_item_index = 0;
            self.server_search_overlay.sync_category_from_index();
        }
    }

    pub fn double_click_server_search_category(&mut self, index: usize) {
        self.click_server_search_category(index);
        self.server_search_queue_action(false);
    }

    /// Mouse click on an item row in the server search overlay.
    pub fn click_server_search_item(&mut self, index: usize) {
        let count = self.server_search_overlay.item_count();
        if index < count {
            self.server_search_overlay.focus = ServerSearchFocus::Items;
            self.server_search_overlay.selected_item_index = index;
        }
    }

    pub fn double_click_server_search_item(&mut self, index: usize) {
        self.click_server_search_item(index);
        self.server_search_queue_action(false);
    }

    /// Mouse click on a row in the add-to-playlist picker popup.
    pub fn click_playlist_picker_row(&mut self, index: usize) {
        if let Some(ref mut picker) = self.playlist_picker {
            if index < picker.playlists.len() {
                picker.selected_index = index;
            }
        }
    }

    /// Select a visible row in the Now Playing radio pane (does not start playback).
    pub fn select_radio_visible_row(&mut self, visible_row: usize) {
        let len = match &self.radio.stations {
            LoadingState::Loaded(stations) => stations.len(),
            _ => return,
        };
        let idx = self.radio.scroll + visible_row;
        if idx < len {
            self.radio.selected = idx;
            self.np_pane_focus = NowPlayingPaneFocus::Radio;
            LibraryState::clamp_vertical_scroll(
                &mut self.radio.scroll,
                self.radio.selected,
                len,
                self.queue_viewport_rows.max(1),
            );
        }
    }

    fn radio_station_step(&mut self, delta: i32) {
        let len = match &self.radio.stations {
            LoadingState::Loaded(stations) if !stations.is_empty() => stations.len(),
            _ => return,
        };
        let new_sel = if delta < 0 {
            self.radio
                .selected
                .saturating_sub(delta.unsigned_abs() as usize)
        } else {
            (self.radio.selected + delta as usize).min(len - 1)
        };
        self.radio.selected = new_sel;
        let visible = self.queue_viewport_rows.max(1);
        LibraryState::clamp_vertical_scroll(
            &mut self.radio.scroll,
            self.radio.selected,
            len,
            visible,
        );
        if self.is_playing_radio() {
            self.play_selected_radio_station();
        }
    }

    #[must_use]
    pub fn is_playing_radio(&self) -> bool {
        self.playback
            .current_song
            .as_ref()
            .is_some_and(Self::is_radio_song)
            && self.playback.player_loaded
    }

    /// Live radio is the current now-playing source (including while buffering).
    #[must_use]
    pub fn radio_now_playing_active(&self) -> bool {
        self.playback
            .current_song
            .as_ref()
            .is_some_and(Self::is_radio_song)
    }

    /// Now Playing can split the sidebar between radio stations and the library queue.
    #[must_use]
    pub fn np_radio_pane_available(&self) -> bool {
        self.config.radio_enabled
    }

    /// Align Radio tab selection with the station in `playback.current_song`.
    pub fn sync_radio_selection_from_playback(&mut self) {
        let Some(song) = self.playback.current_song.as_ref() else {
            return;
        };
        if !Self::is_radio_song(song) {
            return;
        };
        let Some(station_id) = song.id.strip_prefix(RADIO_SONG_ID_PREFIX) else {
            return;
        };
        let LoadingState::Loaded(stations) = &self.radio.stations else {
            return;
        };
        if let Some(idx) = stations.iter().position(|s| s.id == station_id) {
            self.radio.selected = idx;
            LibraryState::clamp_vertical_scroll(
                &mut self.radio.scroll,
                self.radio.selected,
                stations.len(),
                self.queue_viewport_rows.max(1),
            );
        }
    }

    fn play_queue_from_np(&mut self) {
        if self.queue.songs.is_empty() {
            return;
        }
        self.queue.cursor = self
            .queue
            .selection
            .min(self.queue.songs.len().saturating_sub(1));
        self.queue.selection = self.queue.cursor;
        self.np_pane_focus = NowPlayingPaneFocus::Queue;
        self.play_current();
    }

    fn handle_toggle_np_pane_focus(&mut self) {
        if !self.np_radio_pane_available() {
            self.np_pane_focus = NowPlayingPaneFocus::Queue;
            return;
        }
        self.np_pane_focus = match self.np_pane_focus {
            NowPlayingPaneFocus::Radio => NowPlayingPaneFocus::Queue,
            NowPlayingPaneFocus::Queue => {
                if self.radio_now_playing_active() {
                    self.sync_radio_selection_from_playback();
                }
                NowPlayingPaneFocus::Radio
            }
        };
    }

    fn radio_form_values(mode: &RadioInputMode) -> Option<(&str, &str, &str)> {
        match mode {
            RadioInputMode::Creating {
                name,
                stream_url,
                home_page_url,
                ..
            }
            | RadioInputMode::Editing {
                name,
                stream_url,
                home_page_url,
                ..
            } => Some((name.as_str(), stream_url.as_str(), home_page_url.as_str())),
            _ => None,
        }
    }

    fn radio_form_is_valid(mode: &RadioInputMode) -> bool {
        Self::radio_form_values(mode).is_some_and(|(name, stream_url, _)| {
            !name.trim().is_empty() && !stream_url.trim().is_empty()
        })
    }

    fn radio_form_focused_buffer(mode: &mut RadioInputMode) -> Option<&mut String> {
        match mode {
            RadioInputMode::Creating {
                name,
                stream_url,
                home_page_url,
                focused,
            }
            | RadioInputMode::Editing {
                name,
                stream_url,
                home_page_url,
                focused,
                ..
            } => Some(match focused {
                RadioField::Name => name,
                RadioField::StreamUrl => stream_url,
                RadioField::HomePageUrl => home_page_url,
            }),
            _ => None,
        }
    }

    fn radio_form_focused_field(mode: &RadioInputMode) -> Option<RadioField> {
        match mode {
            RadioInputMode::Creating { focused, .. } | RadioInputMode::Editing { focused, .. } => {
                Some(*focused)
            }
            _ => None,
        }
    }

    fn radio_form_set_focus(mode: &mut RadioInputMode, field: RadioField) {
        match mode {
            RadioInputMode::Creating { focused, .. } | RadioInputMode::Editing { focused, .. } => {
                *focused = field;
            }
            _ => {}
        }
    }

    pub fn handle_radio_mutation(&mut self, action: Action) {
        match action {
            Action::RadioCreate => {
                self.radio.input_mode = RadioInputMode::Creating {
                    name: String::new(),
                    stream_url: String::new(),
                    home_page_url: String::new(),
                    focused: RadioField::Name,
                };
            }
            Action::RadioEdit => {
                if let LoadingState::Loaded(stations) = &self.radio.stations {
                    if let Some(station) = stations.get(self.radio.selected) {
                        self.radio.input_mode = RadioInputMode::Editing {
                            station_id: station.id.clone(),
                            name: station.name.clone(),
                            stream_url: station.stream_url.clone(),
                            home_page_url: station.home_page_url.clone().unwrap_or_default(),
                            focused: RadioField::Name,
                        };
                    }
                }
            }
            Action::RadioDelete => {
                if let LoadingState::Loaded(stations) = &self.radio.stations {
                    if let Some(station) = stations.get(self.radio.selected) {
                        self.radio.input_mode = RadioInputMode::ConfirmingDelete {
                            station_id: station.id.clone(),
                            name: station.name.clone(),
                        };
                    }
                }
            }
            Action::RadioFieldNext => {
                if let Some(focused) = Self::radio_form_focused_field(&self.radio.input_mode) {
                    Self::radio_form_set_focus(&mut self.radio.input_mode, focused.next());
                }
            }
            Action::RadioFieldPrev => {
                if let Some(focused) = Self::radio_form_focused_field(&self.radio.input_mode) {
                    Self::radio_form_set_focus(&mut self.radio.input_mode, focused.prev());
                }
            }
            Action::RadioInputChar(c) => {
                if let Some(buffer) = Self::radio_form_focused_buffer(&mut self.radio.input_mode) {
                    if c == '\x08' {
                        buffer.pop();
                    } else {
                        buffer.push(c);
                    }
                }
            }
            Action::RadioInputConfirm => match self.radio.input_mode.clone() {
                RadioInputMode::Creating {
                    name,
                    stream_url,
                    home_page_url,
                    ..
                } if Self::radio_form_is_valid(&self.radio.input_mode) => {
                    let home = home_page_url.trim();
                    self.spawn_save_radio_station(
                        None,
                        name.trim().to_string(),
                        stream_url.trim().to_string(),
                        (!home.is_empty()).then(|| home.to_string()),
                    );
                }
                RadioInputMode::Editing {
                    station_id,
                    name,
                    stream_url,
                    home_page_url,
                    ..
                } if Self::radio_form_is_valid(&self.radio.input_mode) => {
                    let home = home_page_url.trim();
                    self.spawn_save_radio_station(
                        Some(station_id),
                        name.trim().to_string(),
                        stream_url.trim().to_string(),
                        (!home.is_empty()).then(|| home.to_string()),
                    );
                }
                _ => {}
            },
            Action::RadioInputCancel => {
                self.radio.input_mode = RadioInputMode::Normal;
            }
            Action::RadioConfirmYes => {
                if let RadioInputMode::ConfirmingDelete { station_id, .. } =
                    self.radio.input_mode.clone()
                {
                    self.spawn_delete_radio_station(station_id);
                }
            }
            Action::RadioConfirmNo => {
                self.radio.input_mode = RadioInputMode::Normal;
            }
            _ => {}
        }
    }

    fn spawn_save_radio_station(
        &self,
        station_id: Option<String>,
        name: String,
        stream_url: String,
        home_page_url: Option<String>,
    ) {
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let result = if let Some(id) = station_id {
                client
                    .update_internet_radio_station(
                        &id,
                        &name,
                        &stream_url,
                        home_page_url.as_deref(),
                    )
                    .await
            } else {
                client
                    .create_internet_radio_station(&name, &stream_url, home_page_url.as_deref())
                    .await
            }
            .map_err(|e| e.to_string());
            let _ = tx.send(LibraryUpdate::RadioMutation(result)).await;
        });
    }

    fn spawn_delete_radio_station(&self, station_id: String) {
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let result = client
                .delete_internet_radio_station(&station_id)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(LibraryUpdate::RadioMutation(result)).await;
        });
    }

    /// Spawn a background task to download `song_id` for caching.
    ///
    /// Callers are responsible for checking `cache.get_const()` first.
    /// The task checks `prefetch_gen` after download and discards stale bytes
    /// (from rapid skips or queue changes since spawn time).
    fn spawn_cache_download(&self, song_id: &str, album_id: &str, suffix: Option<&str>) {
        if !self.remote_available() {
            return;
        }
        let format = self.config.transcode_format(suffix).map(str::to_owned);
        let url = self
            .subsonic
            .stream_url(song_id, self.config.max_bit_rate, format.as_deref());
        let song_id = song_id.to_string();
        let album_id = album_id.to_string();
        let tx = self.library_tx.clone();
        let gen_arc = self.prefetch_gen.clone();
        let expected = gen_arc.load(Ordering::Acquire);
        tokio::spawn(async move {
            if let Ok(resp) = reqwest::Client::new().get(&url).send().await {
                if let Ok(bytes) = resp.bytes().await {
                    if gen_arc.load(Ordering::Acquire) == expected {
                        let _ = tx
                            .send(LibraryUpdate::CacheTrack {
                                song_id,
                                album_id,
                                bytes: bytes.to_vec(),
                            })
                            .await;
                    }
                }
            }
        });
    }

    /// Item targeted by the favorite toggle key.
    fn favorite_target(&self) -> Option<FavoriteTarget> {
        if self.server_search_overlay.visible
            && self.server_search_overlay.focus != ServerSearchFocus::Query
        {
            let idx = self.server_search_overlay.selected_item_index;
            return match self.server_search_overlay.category {
                FavoritesCategory::Songs => {
                    self.server_search_overlay
                        .songs
                        .get(idx)
                        .map(|s| FavoriteTarget {
                            id: s.id.clone(),
                            kind: FavoriteKind::Song,
                            was_starred: s.starred.is_some(),
                        })
                }
                FavoritesCategory::Albums => {
                    self.server_search_overlay
                        .albums
                        .get(idx)
                        .map(|a| FavoriteTarget {
                            id: a.id.clone(),
                            kind: FavoriteKind::Album,
                            was_starred: a.starred.is_some(),
                        })
                }
                FavoritesCategory::Artists => {
                    self.server_search_overlay
                        .artists
                        .get(idx)
                        .map(|a| FavoriteTarget {
                            id: a.id.clone(),
                            kind: FavoriteKind::Artist,
                            was_starred: a.starred.is_some(),
                        })
                }
            };
        }
        if self.favorites_overlay.visible {
            let idx = self.favorites_overlay.selected_item_index;
            return match self.favorites_overlay.category {
                FavoritesCategory::Songs => {
                    self.favorites_overlay
                        .songs
                        .get(idx)
                        .map(|s| FavoriteTarget {
                            id: s.id.clone(),
                            kind: FavoriteKind::Song,
                            was_starred: s.starred.is_some(),
                        })
                }
                FavoritesCategory::Albums => {
                    self.favorites_overlay
                        .albums
                        .get(idx)
                        .map(|a| FavoriteTarget {
                            id: a.id.clone(),
                            kind: FavoriteKind::Album,
                            was_starred: a.starred.is_some(),
                        })
                }
                FavoritesCategory::Artists => {
                    self.favorites_overlay
                        .artists
                        .get(idx)
                        .map(|a| FavoriteTarget {
                            id: a.id.clone(),
                            kind: FavoriteKind::Artist,
                            was_starred: a.starred.is_some(),
                        })
                }
            };
        }
        if self.active_tab == Tab::Browser && !self.browse_files() {
            match self.browser_focus {
                BrowserColumn::Artists => {
                    return self.library.current_artist().map(|a| FavoriteTarget {
                        id: a.id.clone(),
                        kind: FavoriteKind::Artist,
                        was_starred: a.starred.is_some(),
                    });
                }
                BrowserColumn::Albums => {
                    return self.library.current_album().map(|a| FavoriteTarget {
                        id: a.id.clone(),
                        kind: FavoriteKind::Album,
                        was_starred: a.starred.is_some(),
                    });
                }
                BrowserColumn::Tracks => {}
            }
            if let Some(song) = self.library.current_track() {
                return Some(FavoriteTarget {
                    id: song.id.clone(),
                    kind: FavoriteKind::Song,
                    was_starred: song.starred.is_some(),
                });
            }
            return None;
        }
        if self.active_tab == Tab::Browser && self.browse_files() {
            if let Some(song) = self
                .folders
                .current_preview_track(self.browser_column_filter(BrowserColumn::Tracks))
            {
                return Some(FavoriteTarget {
                    id: song.id.clone(),
                    kind: FavoriteKind::Song,
                    was_starred: song.starred.is_some(),
                });
            }
            return None;
        }
        if self.active_tab == Tab::NowPlaying {
            if let Some(song) = self.queue.songs.get(self.queue.selection) {
                return Some(FavoriteTarget {
                    id: song.id.clone(),
                    kind: FavoriteKind::Song,
                    was_starred: song.starred.is_some(),
                });
            }
            if let Some(song) = self.playback.current_song.as_ref() {
                return Some(FavoriteTarget {
                    id: song.id.clone(),
                    kind: FavoriteKind::Song,
                    was_starred: song.starred.is_some(),
                });
            }
            return None;
        }
        self.playback
            .current_song
            .as_ref()
            .map(|song| FavoriteTarget {
                id: song.id.clone(),
                kind: FavoriteKind::Song,
                was_starred: song.starred.is_some(),
            })
    }

    /// Item targeted by rating keys (1–5 / clear): song, album, or artist.
    fn rating_target(&self) -> Option<RatingTarget> {
        if self.server_search_overlay.visible
            && self.server_search_overlay.focus != ServerSearchFocus::Query
        {
            let idx = self.server_search_overlay.selected_item_index;
            return match self.server_search_overlay.category {
                FavoritesCategory::Songs => {
                    self.server_search_overlay
                        .songs
                        .get(idx)
                        .map(|s| RatingTarget {
                            id: s.id.clone(),
                            kind: FavoriteKind::Song,
                        })
                }
                FavoritesCategory::Albums => {
                    self.server_search_overlay
                        .albums
                        .get(idx)
                        .map(|a| RatingTarget {
                            id: a.id.clone(),
                            kind: FavoriteKind::Album,
                        })
                }
                FavoritesCategory::Artists => {
                    self.server_search_overlay
                        .artists
                        .get(idx)
                        .map(|a| RatingTarget {
                            id: a.id.clone(),
                            kind: FavoriteKind::Artist,
                        })
                }
            };
        }
        if self.favorites_overlay.visible {
            let idx = self.favorites_overlay.selected_item_index;
            return match self.favorites_overlay.category {
                FavoritesCategory::Songs => {
                    self.favorites_overlay.songs.get(idx).map(|s| RatingTarget {
                        id: s.id.clone(),
                        kind: FavoriteKind::Song,
                    })
                }
                FavoritesCategory::Albums => {
                    self.favorites_overlay
                        .albums
                        .get(idx)
                        .map(|a| RatingTarget {
                            id: a.id.clone(),
                            kind: FavoriteKind::Album,
                        })
                }
                FavoritesCategory::Artists => {
                    self.favorites_overlay
                        .artists
                        .get(idx)
                        .map(|a| RatingTarget {
                            id: a.id.clone(),
                            kind: FavoriteKind::Artist,
                        })
                }
            };
        }
        if self.active_tab == Tab::Browser && !self.browse_files() {
            match self.browser_focus {
                BrowserColumn::Artists => {
                    return self.library.current_artist().map(|a| RatingTarget {
                        id: a.id.clone(),
                        kind: FavoriteKind::Artist,
                    });
                }
                BrowserColumn::Albums => {
                    return self.library.current_album().map(|a| RatingTarget {
                        id: a.id.clone(),
                        kind: FavoriteKind::Album,
                    });
                }
                BrowserColumn::Tracks => {}
            }
            if let Some(song) = self.library.current_track() {
                return Some(RatingTarget {
                    id: song.id.clone(),
                    kind: FavoriteKind::Song,
                });
            }
            return None;
        }
        if self.active_tab == Tab::Browser && self.browse_files() {
            if let Some(song) = self
                .folders
                .current_preview_track(self.browser_column_filter(BrowserColumn::Tracks))
            {
                return Some(RatingTarget {
                    id: song.id.clone(),
                    kind: FavoriteKind::Song,
                });
            }
            return None;
        }
        if self.active_tab == Tab::NowPlaying {
            if let Some(song) = self.queue.songs.get(self.queue.selection) {
                return Some(RatingTarget {
                    id: song.id.clone(),
                    kind: FavoriteKind::Song,
                });
            }
            if let Some(song) = self.playback.current_song.as_ref() {
                return Some(RatingTarget {
                    id: song.id.clone(),
                    kind: FavoriteKind::Song,
                });
            }
            return None;
        }
        self.playback
            .current_song
            .as_ref()
            .map(|song| RatingTarget {
                id: song.id.clone(),
                kind: FavoriteKind::Song,
            })
    }

    fn set_item_starred(&mut self, kind: FavoriteKind, item_id: &str, starred: Option<String>) {
        match kind {
            FavoriteKind::Song => self.set_song_starred(item_id, starred),
            FavoriteKind::Album => {
                for state in self.library.albums.values_mut() {
                    if let LoadingState::Loaded(albums) = state {
                        for a in albums.iter_mut().filter(|a| a.id == item_id) {
                            a.starred = starred.clone();
                        }
                    }
                }
                if let LoadingState::Loaded(albums) = &mut self.library.flat_albums {
                    for a in albums.iter_mut().filter(|a| a.id == item_id) {
                        a.starred = starred.clone();
                    }
                }
                for a in self
                    .favorites_overlay
                    .albums
                    .iter_mut()
                    .filter(|a| a.id == item_id)
                {
                    a.starred = starred.clone();
                }
                if starred.is_none() {
                    self.favorites_overlay.albums.retain(|a| a.id != item_id);
                    let max = self.favorites_overlay.item_count().saturating_sub(1);
                    self.favorites_overlay.selected_item_index =
                        self.favorites_overlay.selected_item_index.min(max);
                }
            }
            FavoriteKind::Artist => {
                if let LoadingState::Loaded(artists) = &mut self.library.artists {
                    for a in artists.iter_mut().filter(|a| a.id == item_id) {
                        a.starred = starred.clone();
                    }
                }
                for a in self
                    .favorites_overlay
                    .artists
                    .iter_mut()
                    .filter(|a| a.id == item_id)
                {
                    a.starred = starred.clone();
                }
                if starred.is_none() {
                    self.favorites_overlay.artists.retain(|a| a.id != item_id);
                    let max = self.favorites_overlay.item_count().saturating_sub(1);
                    self.favorites_overlay.selected_item_index =
                        self.favorites_overlay.selected_item_index.min(max);
                }
            }
        }
    }

    /// Update `starred` everywhere a song appears in local state.
    fn set_song_starred(&mut self, song_id: &str, starred: Option<String>) {
        for state in self.library.tracks.values_mut() {
            if let LoadingState::Loaded(songs) = state {
                for s in songs.iter_mut().filter(|s| s.id == song_id) {
                    s.starred = starred.clone();
                }
            }
        }
        for s in self.queue.songs.iter_mut().filter(|s| s.id == song_id) {
            s.starred = starred.clone();
        }
        if let Some(s) = self.playback.current_song.as_mut() {
            if s.id == song_id {
                s.starred = starred.clone();
            }
        }
        for state in self.folders.listings.values_mut() {
            if let LoadingState::Loaded(li) = state {
                for s in li.tracks.iter_mut().filter(|s| s.id == song_id) {
                    s.starred = starred.clone();
                }
            }
        }
        if let LoadingState::Loaded(tracks) = &mut self.playlist_overlay.tracks {
            for s in tracks.iter_mut().filter(|s| s.id == song_id) {
                s.starred = starred.clone();
            }
        }
        for s in self
            .library_index_tracks
            .iter_mut()
            .filter(|s| s.id == song_id)
        {
            s.starred = starred.clone();
        }
        if starred.is_none() {
            self.favorites_overlay.songs.retain(|s| s.id != song_id);
            let max = self.favorites_overlay.item_count().saturating_sub(1);
            self.favorites_overlay.selected_item_index =
                self.favorites_overlay.selected_item_index.min(max);
        }
    }

    fn set_item_rating(&mut self, kind: FavoriteKind, item_id: &str, rating: Option<u8>) {
        match kind {
            FavoriteKind::Song => self.set_song_rating(item_id, rating),
            FavoriteKind::Album => {
                for state in self.library.albums.values_mut() {
                    if let LoadingState::Loaded(albums) = state {
                        for a in albums.iter_mut().filter(|a| a.id == item_id) {
                            a.user_rating = rating;
                        }
                    }
                }
                if let LoadingState::Loaded(albums) = &mut self.library.flat_albums {
                    for a in albums.iter_mut().filter(|a| a.id == item_id) {
                        a.user_rating = rating;
                    }
                }
                for a in self
                    .favorites_overlay
                    .albums
                    .iter_mut()
                    .filter(|a| a.id == item_id)
                {
                    a.user_rating = rating;
                }
            }
            FavoriteKind::Artist => {
                if let LoadingState::Loaded(artists) = &mut self.library.artists {
                    for a in artists.iter_mut().filter(|a| a.id == item_id) {
                        a.user_rating = rating;
                    }
                }
                for a in self
                    .favorites_overlay
                    .artists
                    .iter_mut()
                    .filter(|a| a.id == item_id)
                {
                    a.user_rating = rating;
                }
            }
        }
    }

    /// Update `user_rating` everywhere a song appears in local state.
    fn set_song_rating(&mut self, song_id: &str, rating: Option<u8>) {
        for state in self.library.tracks.values_mut() {
            if let LoadingState::Loaded(songs) = state {
                for s in songs.iter_mut().filter(|s| s.id == song_id) {
                    s.user_rating = rating;
                }
            }
        }
        for s in self.queue.songs.iter_mut().filter(|s| s.id == song_id) {
            s.user_rating = rating;
        }
        if let Some(s) = self.playback.current_song.as_mut() {
            if s.id == song_id {
                s.user_rating = rating;
            }
        }
        for state in self.folders.listings.values_mut() {
            if let LoadingState::Loaded(li) = state {
                for s in li.tracks.iter_mut().filter(|s| s.id == song_id) {
                    s.user_rating = rating;
                }
            }
        }
        if let LoadingState::Loaded(tracks) = &mut self.playlist_overlay.tracks {
            for s in tracks.iter_mut().filter(|s| s.id == song_id) {
                s.user_rating = rating;
            }
        }
        for s in self
            .library_index_tracks
            .iter_mut()
            .filter(|s| s.id == song_id)
        {
            s.user_rating = rating;
        }
        for s in self
            .favorites_overlay
            .songs
            .iter_mut()
            .filter(|s| s.id == song_id)
        {
            s.user_rating = rating;
        }
    }

    fn clear_stale_stars(&mut self, kind: FavoriteKind, server_ids: &HashSet<String>) {
        let stale: Vec<String> = match kind {
            FavoriteKind::Song => {
                let mut stale: HashSet<String> = self
                    .library_index_tracks
                    .iter()
                    .filter(|s| s.starred.is_some() && !server_ids.contains(&s.id))
                    .map(|s| s.id.clone())
                    .collect();
                for s in &self.queue.songs {
                    if s.starred.is_some() && !server_ids.contains(&s.id) {
                        stale.insert(s.id.clone());
                    }
                }
                for state in self.library.tracks.values() {
                    if let LoadingState::Loaded(songs) = state {
                        for s in songs {
                            if s.starred.is_some() && !server_ids.contains(&s.id) {
                                stale.insert(s.id.clone());
                            }
                        }
                    }
                }
                stale.into_iter().collect()
            }
            FavoriteKind::Album => self
                .library
                .albums
                .values()
                .filter_map(|state| {
                    if let LoadingState::Loaded(albums) = state {
                        Some(
                            albums
                                .iter()
                                .filter(|a| a.starred.is_some() && !server_ids.contains(&a.id))
                                .map(|a| a.id.clone())
                                .collect::<Vec<_>>(),
                        )
                    } else {
                        None
                    }
                })
                .flatten()
                .collect(),
            FavoriteKind::Artist => {
                if let LoadingState::Loaded(artists) = &self.library.artists {
                    artists
                        .iter()
                        .filter(|a| a.starred.is_some() && !server_ids.contains(&a.id))
                        .map(|a| a.id.clone())
                        .collect()
                } else {
                    Vec::new()
                }
            }
        };
        for id in stale {
            self.set_item_starred(kind, &id, None);
        }
    }

    /// Merge server starred state into browse caches, queue, and the favorites overlay.
    fn apply_server_starred(&mut self, starred: ratune_subsonic::Starred2) {
        let starred = starred.normalize();
        let path = crate::favorites_cache::default_path();
        match crate::favorites_cache::save(&path, &starred) {
            Ok(ts) => self.favorites_snapshot_refreshed_at = Some(ts),
            Err(e) => eprintln!("favorites cache save: {e}"),
        }
        self.server_starred = Some(starred.clone());
        self.sync_from_server_starred(&starred, true);
    }

    /// Re-apply cached starred marks after browse/index data loads (no stale clearing).
    fn merge_server_starred(&mut self) {
        if let Some(starred) = self.server_starred.clone() {
            self.sync_from_server_starred(&starred, false);
        }
    }

    fn sync_from_server_starred(&mut self, starred: &ratune_subsonic::Starred2, clear_stale: bool) {
        let songs: Vec<_> = starred.songs().to_vec();
        let albums = &starred.album;
        let artists = &starred.artist;

        if clear_stale {
            let song_ids: HashSet<String> = songs.iter().map(|s| s.id.clone()).collect();
            let album_ids: HashSet<String> = albums.iter().map(|a| a.id.clone()).collect();
            let artist_ids: HashSet<String> = artists.iter().map(|a| a.id.clone()).collect();
            self.clear_stale_stars(FavoriteKind::Song, &song_ids);
            self.clear_stale_stars(FavoriteKind::Album, &album_ids);
            self.clear_stale_stars(FavoriteKind::Artist, &artist_ids);
        }

        for song in &songs {
            let starred_at = song.starred.clone().or_else(|| Some(String::new()));
            self.set_item_starred(FavoriteKind::Song, &song.id, starred_at);
        }
        for album in albums {
            let starred_at = album.starred.clone().or_else(|| Some(String::new()));
            self.set_item_starred(FavoriteKind::Album, &album.id, starred_at);
        }
        for artist in artists {
            let starred_at = artist.starred.clone().or_else(|| Some(String::new()));
            self.set_item_starred(FavoriteKind::Artist, &artist.id, starred_at);
        }

        self.favorites_overlay.songs = songs;
        self.favorites_overlay.albums = albums.clone();
        self.favorites_overlay.artists = artists.clone();
        if self.favorites_overlay.visible {
            self.favorites_overlay.sync_category_from_index();
        }
    }

    fn spawn_toggle_star(&self, id: String, kind: FavoriteKind, was_starred: bool) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        let item_type = favorite_kind_to_star_item_type(kind);
        tokio::spawn(async move {
            let result = client.set_starred(item_type, &id, !was_starred).await;
            let error = result.err().map(|e| e.to_string());
            let _ = tx
                .send(LibraryUpdate::StarToggled {
                    id,
                    kind,
                    was_starred,
                    error,
                })
                .await;
        });
    }

    fn spawn_set_rating(&self, id: String, kind: FavoriteKind, rating: u8) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let result = client.set_rating(&id, rating).await;
            let error = result.err().map(|e| e.to_string());
            let _ = tx
                .send(LibraryUpdate::RatingSet {
                    id,
                    kind,
                    rating,
                    error,
                })
                .await;
        });
    }

    fn maybe_prefetch_starred_cache(&self) {
        if !self.config.cache_enabled || !self.remote_available() {
            return;
        }
        if !self.config.cache_starred && !self.config.cache_starred_albums {
            return;
        }
        let Some(ref starred) = self.server_starred else {
            return;
        };
        let mut pairs: Vec<(String, String, Option<String>)> = Vec::new();
        if self.config.cache_starred {
            for song in starred.songs() {
                if let Some(album_id) = song.album_id.as_ref().filter(|a| !a.is_empty()) {
                    pairs.push((song.id.clone(), album_id.clone(), song.suffix.clone()));
                }
            }
        }
        if self.config.cache_starred_albums {
            for album in &starred.album {
                pairs.extend(self.cache_pairs_for_album(&album.id));
            }
        }
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs.dedup_by(|a, b| a.0 == b.0);
        if pairs.is_empty() {
            return;
        }
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(LibraryUpdate::PrefetchStarredCache(pairs)).await;
        });
    }

    fn cache_pairs_for_album(&self, album_id: &str) -> Vec<(String, String, Option<String>)> {
        self.library_index_tracks
            .iter()
            .filter(|s| s.album_id.as_deref() == Some(album_id))
            .map(|s| (s.id.clone(), album_id.to_string(), s.suffix.clone()))
            .collect()
    }

    fn spawn_prefetch_album_cache(&self, album_id: &str) {
        if !self.config.cache_enabled
            || !self.config.cache_starred_albums
            || !self.remote_available()
        {
            return;
        }
        let from_index = self.cache_pairs_for_album(album_id);
        if !from_index.is_empty() {
            let uncached: Vec<_> = from_index
                .into_iter()
                .filter(|(sid, _, _)| !self.cache.get_const(sid))
                .collect();
            if !uncached.is_empty() {
                self.spawn_prefetch_starred_downloads(uncached);
            }
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        let album_id = album_id.to_string();
        tokio::spawn(async move {
            let pairs = match client.get_album(&album_id).await {
                Ok(album) => album
                    .song
                    .into_iter()
                    .map(|s| {
                        let aid = s.album_id.unwrap_or_else(|| album_id.clone());
                        (s.id, aid, s.suffix)
                    })
                    .collect::<Vec<_>>(),
                Err(_) => return,
            };
            if pairs.is_empty() {
                return;
            }
            let _ = tx.send(LibraryUpdate::PrefetchStarredCache(pairs)).await;
        });
    }

    /// Show the last on-disk favorites snapshot when the server is unreachable.
    fn open_offline_favorites_snapshot(&mut self) -> bool {
        if self.server_starred.is_none() {
            self.load_persisted_favorites();
        }
        let has_items = self
            .server_starred
            .as_ref()
            .is_some_and(|s| !s.songs().is_empty() || !s.album.is_empty() || !s.artist.is_empty());
        if has_items {
            self.favorites_overlay.offline_snapshot = true;
            self.favorites_overlay.snapshot_refreshed_at = self.favorites_snapshot_refreshed_at;
            true
        } else {
            false
        }
    }

    fn spawn_prefetch_starred_downloads(&self, tracks: Vec<(String, String, Option<String>)>) {
        let parallelism = self.config.cache_starred_parallelism.max(1);
        let max_bit_rate = self.config.max_bit_rate;
        let subsonic = self.subsonic.clone();
        let tx = self.library_tx.clone();
        let jobs: Vec<_> = tracks
            .into_iter()
            .map(|(song_id, album_id, suffix)| {
                let format = self
                    .config
                    .transcode_format(suffix.as_deref())
                    .map(str::to_owned);
                (song_id, album_id, format)
            })
            .collect::<Vec<_>>();
        tokio::spawn(async move {
            let sem = Arc::new(Semaphore::new(parallelism));
            for (song_id, album_id, format) in jobs {
                let sem = sem.clone();
                let subsonic = subsonic.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let _permit = sem.acquire().await.ok();
                    let url = subsonic.stream_url(&song_id, max_bit_rate, format.as_deref());
                    if let Ok(resp) = reqwest::Client::new().get(&url).send().await {
                        if let Ok(bytes) = resp.bytes().await {
                            let _ = tx
                                .send(LibraryUpdate::CacheTrack {
                                    song_id,
                                    album_id,
                                    bytes: bytes.to_vec(),
                                })
                                .await;
                        }
                    }
                });
            }
        });
    }

    // ── Action dispatch ───────────────────────────────────────────────────────

    pub fn dispatch(&mut self, action: Action) {
        let mpris_action_hook = action.clone();
        match action {
            Action::ToggleHelp => {
                self.pending_gg = false;
                let was_visible = self.help_visible;
                self.help_visible = !self.help_visible;
                if !was_visible && self.help_visible {
                    self.help_scroll = 0;
                }
                if self.active_tab == Tab::Home {
                    if self.kitty_apc_overlay_active() {
                        if !was_visible && self.help_visible {
                            // Opening help. Clear Kitty strip so it doesn't bleed through.
                            let _ = crate::ui::kitty_art::clear_art_strip(self.in_tmux);
                        } else if was_visible && !self.help_visible {
                            // Closing help. Post-draw strip redraw.
                            self.home_art_needs_redraw = true;
                        }
                    }
                    if self.ratatui_art_ready()
                        && !self.ratatui_uses_kitty_apc()
                        && !was_visible
                        && self.help_visible
                    {
                        self.clear_ratatui_art_state();
                    }
                }
            }
            Action::HelpScrollUp => {
                self.help_scroll = self.help_scroll.saturating_sub(1);
            }
            Action::HelpScrollDown => {
                self.help_scroll = self.help_scroll.saturating_add(1);
            }
            Action::ToggleFavorite => {
                if !self.remote_available() {
                    self.flash_status_secs("Server offline — cannot change favorites", 4);
                } else if let Some(target) = self.favorite_target() {
                    self.spawn_toggle_star(target.id.clone(), target.kind, target.was_starred);
                    self.flash_status("Updating favorite…");
                } else {
                    self.flash_status("No item selected");
                }
            }
            Action::RateSong(rating) => {
                if rating > 5 {
                    return;
                }
                if !self.config.ratings_enabled {
                    self.flash_status_secs("Ratings disabled — set [ratings].enabled = true", 5);
                } else if !self.remote_available() {
                    self.flash_status_secs("Server offline — cannot change rating", 4);
                } else if let Some(target) = self.rating_target() {
                    if target.kind == FavoriteKind::Song && Self::is_radio_song_id(&target.id) {
                        self.flash_status("Ratings are not available for radio");
                    } else {
                        let stored = if rating == 0 { None } else { Some(rating) };
                        self.set_item_rating(target.kind, &target.id, stored);
                        if target.kind == FavoriteKind::Song {
                            #[cfg(any(target_os = "linux", target_os = "macos"))]
                            self.mpris_emit_props();
                        }
                        self.spawn_set_rating(target.id.clone(), target.kind, rating);
                        self.flash_status(if rating == 0 {
                            "Clearing rating…".to_string()
                        } else {
                            format!("Rated {rating} star(s)")
                        });
                    }
                } else {
                    self.flash_status("No item selected");
                }
            }
            Action::LibraryIndexRefresh => {
                if self.pending_global_confirm.is_some() {
                    self.flash_status("Already confirming — press y or n");
                } else {
                    self.pending_global_confirm = Some(GlobalConfirm::LibraryIndexRefresh);
                    self.flash_status_secs("Full library index refresh? (y/n)", 12);
                }
            }
            Action::CheckConnection => {
                self.flash_status_secs("Checking server…", 10);
                self.spawn_connectivity_check(true);
            }
            Action::ConfirmLibraryIndexRefresh => {
                if self.pending_global_confirm == Some(GlobalConfirm::LibraryIndexRefresh) {
                    self.pending_global_confirm = None;
                    self.spawn_library_index_refresh(true);
                }
            }
            Action::LibraryIndexAppendQueue => {
                if self.pending_global_confirm.is_some() {
                    self.flash_status("Already confirming — press y or n");
                } else if self.library_index_refreshing {
                    self.flash_status_secs(
                        "Library index refresh in progress — try again shortly",
                        8,
                    );
                } else if self.library_server_append_fetching {
                    self.flash_status_secs("Library fetch already in progress", 8);
                } else if self.config.library_index_enabled && !self.library_index_tracks.is_empty()
                {
                    // Fast path: local metadata index already loaded.
                    let n = self.library_index_tracks.len();
                    self.pending_global_confirm = Some(GlobalConfirm::LibraryIndexAppendQueue);
                    self.flash_status_secs(
                        format!("Append all {n} indexed tracks to queue? (y/n)"),
                        12,
                    );
                } else {
                    // Slow path: no local index available; fetch full library from server.
                    self.pending_global_confirm = Some(GlobalConfirm::LibraryServerAppendQueue);
                    self.flash_status_secs(
                        "Fetch full library from server and append to queue? (y/n)",
                        12,
                    );
                }
            }
            Action::ConfirmLibraryIndexAppendQueue => {
                if self.pending_global_confirm == Some(GlobalConfirm::LibraryIndexAppendQueue) {
                    self.pending_global_confirm = None;
                    self.handle_confirm_library_index_append_queue();
                }
            }
            Action::ConfirmLibraryServerAppendQueue => {
                if self.pending_global_confirm == Some(GlobalConfirm::LibraryServerAppendQueue) {
                    self.pending_global_confirm = None;
                    self.spawn_library_server_append_queue();
                }
            }
            Action::CancelGlobalConfirm => {
                if self.pending_global_confirm.take().is_some() {
                    self.flash_status("Cancelled");
                }
            }
            Action::LibraryFzfPicker | Action::LibraryFzfAlbumPicker => {}
            Action::Quit => self.should_quit = true,
            Action::QuitStop => {
                self.stop_daemon_on_quit = true;
                self.should_quit = true;
            }
            Action::SwitchTab => {
                self.playlist_overlay.visible = false;
                self.playlist_picker = None;
                self.close_radio_picker();
                self.clear_art_on_tab_switch();
                self.active_tab = self.active_tab.next();
                self.clear_browser_search();
                self.on_tab_entered();
            }
            Action::SwitchTabReverse => {
                self.playlist_overlay.visible = false;
                self.playlist_picker = None;
                self.close_radio_picker();
                self.clear_art_on_tab_switch();
                self.active_tab = self.active_tab.prev();
                self.clear_browser_search();
                self.on_tab_entered();
            }
            Action::GoToHome => {
                self.playlist_overlay.visible = false;
                self.playlist_picker = None;
                self.close_radio_picker();
                if self.kitty_apc_overlay_active() {
                    let _ = crate::ui::kitty_art::clear_image(self.in_tmux);
                }
                self.active_tab = Tab::Home;
                self.clear_browser_search();
                self.on_tab_entered();
            }
            Action::GoToBrowser => {
                self.playlist_overlay.visible = false;
                self.playlist_picker = None;
                self.close_radio_picker();
                self.clear_art_on_tab_switch();
                self.active_tab = Tab::Browser;
                self.clear_browser_search();
                self.apply_pending_artist_select();
            }
            Action::ToggleBrowserFolder => {
                self.playlist_overlay.visible = false;
                self.playlist_picker = None;
                self.close_radio_picker();
                self.clear_art_on_tab_switch();
                self.pending_gg = false;
                if self.browser_browse_mode == BrowseMode::Genre {
                    self.flash_status("Genre browse is not implemented (change mode in config)");
                } else {
                    // Cycle: Artists → Albums → Files (if enabled) → Artists
                    let next = match self.browser_browse_mode {
                        BrowseMode::Artists => BrowseMode::Albums,
                        BrowseMode::Albums if self.config.browse_folder_navigation => {
                            BrowseMode::Files
                        }
                        BrowseMode::Albums => BrowseMode::Artists,
                        BrowseMode::Files => BrowseMode::Artists,
                        BrowseMode::Genre => BrowseMode::Artists,
                    };
                    self.active_tab = Tab::Browser;
                    self.clear_browser_search();
                    match next {
                        BrowseMode::Albums => {
                            self.enter_albums_browse_mode();
                            self.flash_status(format!(
                                "Browse: albums ({})",
                                self.album_list_sort.label()
                            ));
                        }
                        BrowseMode::Files => {
                            self.browser_browse_mode = BrowseMode::Files;
                            self.library.use_flat_albums = false;
                            if matches!(
                                &self.folders.roots,
                                LoadingState::NotLoaded | LoadingState::Error(_)
                            ) {
                                self.fetch_music_folders();
                            }
                            self.sync_folder_preview_from_left();
                            self.flash_status("Browse: folders");
                        }
                        _ => {
                            self.enter_artists_browse_mode();
                            self.flash_status("Browse: artists / albums / tracks");
                        }
                    }
                }
            }
            Action::CycleAlbumSort => {
                self.cycle_album_list_sort();
            }
            Action::GoToNowPlaying => {
                self.playlist_overlay.visible = false;
                self.playlist_picker = None;
                self.close_radio_picker();
                self.clear_art_on_tab_switch();
                self.active_tab = Tab::NowPlaying;
                self.clear_browser_search();
            }
            Action::ToggleRadioPicker => self.toggle_radio_picker(),
            Action::RadioPickerSelect => self.play_radio_from_picker(),
            Action::RadioPickerCancel => self.close_radio_picker(),
            Action::FocusLeft => self.handle_focus_left(),
            Action::FocusRight => self.handle_focus_right(),
            Action::Navigate(dir) => {
                // On NowPlaying tab with unsynced lyrics visible, j/k scroll
                // the lyrics pane instead of the queue.
                if self.active_tab == Tab::NowPlaying
                    && self.lyrics_visible
                    && self.lyrics_are_unsynced()
                {
                    match dir {
                        Direction::Up | Direction::Top => {
                            self.lyrics_scroll = self.lyrics_scroll.saturating_sub(1);
                        }
                        Direction::Down | Direction::Bottom => {
                            self.lyrics_scroll = self.lyrics_scroll.saturating_add(1);
                        }
                        Direction::PageUp => {
                            self.lyrics_scroll = self.lyrics_scroll.saturating_sub(16);
                        }
                        Direction::PageDown => {
                            self.lyrics_scroll = self.lyrics_scroll.saturating_add(16);
                        }
                    }
                } else {
                    self.handle_navigate(dir);
                }
            }
            Action::Select => self.handle_select(),
            Action::Back => self.handle_focus_left(),
            Action::AddToQueue => self.handle_add_to_queue(),
            Action::AddAllToQueue => self.handle_add_all_to_queue(AddAllMode::Append),
            Action::AddAllToQueueReplaceAlbum => {
                self.handle_add_all_to_queue(AddAllMode::ReplaceAlbum)
            }
            Action::AddAllToQueueReplaceArtist => {
                self.handle_add_all_to_queue(AddAllMode::ReplaceArtist)
            }
            Action::AddAllToQueuePrepend => self.handle_add_all_to_queue(AddAllMode::Prepend),
            Action::PlayPause => {
                if self.is_playing_radio()
                    || self
                        .playback
                        .current_song
                        .as_ref()
                        .is_some_and(Self::is_radio_song)
                {
                    if !self.playback.player_loaded {
                        self.play_selected_radio_station();
                    } else if self.playback.paused {
                        self.playback.paused = false;
                        self.send_player(PlayerCommand::Resume);
                    } else {
                        self.playback.paused = true;
                        self.send_player(PlayerCommand::Pause);
                    }
                } else if !self.playback.player_loaded && self.queue.current().is_some() {
                    // Restored queue: engine has no track yet. Load and start playing.
                    self.play_current();
                } else if self.playback.paused {
                    self.playback.paused = false;
                    self.send_player(PlayerCommand::Resume);
                } else {
                    self.playback.paused = true;
                    self.send_player(PlayerCommand::Pause);
                }
            }
            Action::NextTrack => {
                if self.is_playing_radio() {
                    self.radio_station_step(1);
                } else {
                    // Only consume when playback can move on; otherwise the skipped
                    // track would leave the queue while it keeps playing.
                    let consume = self.queue.consume
                        && self.config.queue_consume_skipped
                        && self.playback.player_loaded
                        && self.queue.peek_next().is_some();
                    if self.advance_queue(consume) {
                        self.play_current();
                    }
                }
            }
            Action::PrevTrack => {
                if self.is_playing_radio() {
                    self.radio_station_step(-1);
                } else if self.queue.prev() {
                    self.play_current();
                }
            }
            Action::VolumeUp => {
                self.config.default_volume = self.config.default_volume.saturating_add(5).min(100);
                self.send_player(PlayerCommand::SetVolume(
                    self.config.default_volume as f32 / 100.0,
                ));
            }
            Action::VolumeDown => {
                self.config.default_volume = self.config.default_volume.saturating_sub(5);
                self.send_player(PlayerCommand::SetVolume(
                    self.config.default_volume as f32 / 100.0,
                ));
            }
            Action::ClearQueue => self.handle_clear_queue(),
            Action::RemoveFromQueue => self.handle_remove_from_queue(),
            Action::QueueShowPlaying => self.handle_queue_show_playing(),
            Action::Shuffle => self.handle_shuffle(),
            Action::Unshuffle => self.handle_unshuffle(),
            Action::ToggleShuffleMode => self.handle_toggle_shuffle_mode(),
            Action::ToggleQueueLoop => self.handle_toggle_queue_loop(),
            Action::ToggleQueueConsume => self.handle_toggle_queue_consume(),
            Action::ToggleNpPaneFocus => self.handle_toggle_np_pane_focus(),
            Action::SeekForward => {
                let new_pos = if let Some(total) = self.playback.total {
                    (self.playback.elapsed + std::time::Duration::from_secs(10)).min(total)
                } else {
                    self.playback.elapsed + std::time::Duration::from_secs(10)
                };
                self.send_player(PlayerCommand::Seek(new_pos));
                self.playback.elapsed = new_pos;
            }
            Action::SeekBackward => {
                let new_pos = self
                    .playback
                    .elapsed
                    .saturating_sub(std::time::Duration::from_secs(10));
                self.send_player(PlayerCommand::Seek(new_pos));
                self.playback.elapsed = new_pos;
            }
            Action::SeekTo(pos) => {
                let new_pos = if let Some(total) = self.playback.total {
                    pos.min(total)
                } else {
                    pos
                };
                self.send_player(PlayerCommand::Seek(new_pos));
                self.playback.elapsed = new_pos;
            }
            Action::SearchStart => {
                self.pending_gg = false;
                self.search_filter_before_edit =
                    match (&self.search_filter, self.search_filter_column) {
                        (Some(q), Some(col)) => Some((col, q.clone())),
                        _ => None,
                    };
                self.search_mode.active = true;
                self.search_mode.query.clear();
                self.search_mode.selected = 0;
                // Starting a new search clears the previous filter while typing.
                self.clear_browser_search();
            }
            Action::SearchInput(ch) => {
                if self.search_mode.active {
                    self.search_mode.query.push(ch);
                    self.search_mode.selected = 0;
                }
            }
            Action::SearchBackspace => {
                if self.search_mode.active {
                    self.search_mode.query.pop();
                    self.search_mode.selected = 0;
                }
            }
            Action::SearchConfirm => {
                if self.search_mode.active {
                    let q = self.search_mode.query.to_lowercase();
                    if q.is_empty() {
                        self.clear_browser_search();
                    } else {
                        self.search_filter = Some(q);
                        self.search_filter_column = Some(self.browser_focus);
                    }
                    self.handle_search_confirm();
                    self.search_mode.active = false;
                    self.search_mode.query.clear();
                    self.search_filter_before_edit = None;
                }
            }
            Action::SearchCancel => {
                self.pending_gg = false;
                self.search_mode.active = false;
                self.search_mode.query.clear();
                self.search_mode.selected = 0;
                if let Some((col, q)) = self.search_filter_before_edit.take() {
                    self.search_filter = Some(q);
                    self.search_filter_column = Some(col);
                } else {
                    let had_filter = self.search_filter.is_some();
                    self.clear_browser_search();
                    if had_filter {
                        self.flash_status_secs("Search cleared", 2);
                    }
                }
            }
            Action::ToggleLyrics => {
                // Only active on NowPlaying tab; silently ignored on Browser.
                if self.active_tab == Tab::NowPlaying && self.config.lyrics_enabled {
                    self.lyrics_visible = !self.lyrics_visible;
                    // Trigger a lyrics fetch if we just enabled the overlay and
                    // nothing is cached for the current song yet.
                    if self.lyrics_visible {
                        if let Some(song) = self.playback.current_song.clone() {
                            let cached = self
                                .lyrics_cache
                                .as_ref()
                                .map(|(id, _)| id == &song.id)
                                .unwrap_or(false);
                            if !cached {
                                self.fetch_lyrics(
                                    song.id.clone(),
                                    song.artist.clone().unwrap_or_default(),
                                    song.title.clone(),
                                    song.album.clone().unwrap_or_default(),
                                );
                            }
                        }
                    }
                }
            }
            Action::ToggleVisualizer => {
                if self.active_tab == Tab::NowPlaying && self.config.visualizer_enabled {
                    self.visualizer_visible = !self.visualizer_visible;
                    if !self.visualizer_visible {
                        self.spectrum_bands = vec![0.0; 32];
                        self.waveform.clear();
                        self.visualizer_last_tick = None;
                    }
                }
            }
            Action::HomeSectionNext => {
                if self.active_tab == Tab::Home {
                    self.home.active_section = self.home_section_step(true);
                    self.home.selected_index = 0;
                }
            }
            Action::HomeSectionPrev => {
                if self.active_tab == Tab::Home {
                    self.home.active_section = self.home_section_step(false);
                    self.home.selected_index = 0;
                }
            }
            Action::HomeRefresh => {
                if self.active_tab == Tab::Home {
                    // Preserve the active section so the user stays in Rediscover
                    // after pressing r. The re-roll is visible immediately.
                    let saved_section = self.home.active_section;
                    self.refresh_home_data();
                    self.home.active_section = saved_section;
                    self.home_art_needs_redraw = true;
                }
            }
            Action::RadioRefresh => {
                if self.radio.picker_visible {
                    self.fetch_radio_stations();
                }
            }
            Action::RadioCreate
            | Action::RadioEdit
            | Action::RadioDelete
            | Action::RadioFieldNext
            | Action::RadioFieldPrev
            | Action::RadioInputConfirm
            | Action::RadioInputCancel
            | Action::RadioInputChar(_)
            | Action::RadioConfirmYes
            | Action::RadioConfirmNo => {
                self.handle_radio_mutation(action);
            }
            Action::HomeAlbumLeft => {
                if self.active_tab == Tab::Home {
                    if self.home.active_section == HomeSection::RecentAlbums {
                        if !self.config.home_recent_albums_show_art {
                            // No-art list mode: h = up.
                            self.home.album_selected_index =
                                self.home.album_selected_index.saturating_sub(1);
                            if self.home.album_selected_index < self.home.album_scroll_offset {
                                self.home.album_scroll_offset = self.home.album_selected_index;
                            }
                            return;
                        }
                        if self.home.recent_albums.is_empty() {
                            return;
                        }
                        let max_idx = self.home.recent_albums.len().saturating_sub(1);
                        let per_row = self
                            .home_recent_albums_inner
                            .map(|inner| {
                                crate::ui::kitty_art::art_strip_layout(inner.width, inner.height)
                                    .per_row
                            })
                            .unwrap_or(1)
                            .max(1);

                        // Only move within the current visible row (no wrapping).
                        let rel = self
                            .home
                            .album_selected_index
                            .saturating_sub(self.home.album_scroll_offset);
                        let col = rel % per_row;
                        if col == 0 {
                            return;
                        }
                        self.home.album_selected_index =
                            self.home.album_selected_index.saturating_sub(1);

                        // Ensure still visible (row-step scroll).
                        if self.home.album_selected_index < self.home.album_scroll_offset {
                            let diff =
                                self.home.album_scroll_offset - self.home.album_selected_index;
                            let rows = diff.div_ceil(per_row);
                            self.home.album_scroll_offset =
                                self.home.album_scroll_offset.saturating_sub(rows * per_row);
                        }
                        self.home.album_scroll_offset = self.home.album_scroll_offset.min(max_idx);

                        if !self.in_tmux {
                            self.home_art_needs_redraw = true;
                        }
                    } else {
                        // In bottom panes: h escapes to previous section.
                        self.home.active_section = self.home_section_step(false);
                        self.home.selected_index = 0;
                    }
                }
            }
            Action::HomeAlbumRight => {
                if self.active_tab == Tab::Home {
                    if self.home.active_section == HomeSection::RecentAlbums {
                        if !self.config.home_recent_albums_show_art {
                            // No-art list mode: l = down.
                            let max_idx = self.home.recent_albums.len().saturating_sub(1);
                            self.home.album_selected_index =
                                (self.home.album_selected_index + 1).min(max_idx);
                            let visible_rows = self
                                .home_recent_albums_inner
                                .map(|r| r.height as usize)
                                .unwrap_or(8)
                                .max(1);
                            let scroll_end =
                                self.home.album_scroll_offset + visible_rows.saturating_sub(1);
                            if self.home.album_selected_index > scroll_end {
                                self.home.album_scroll_offset =
                                    self.home.album_scroll_offset.saturating_add(1);
                            }
                            return;
                        }
                        let max_idx = self.home.recent_albums.len().saturating_sub(1);
                        if self.home.recent_albums.is_empty() {
                            return;
                        }
                        let per_row = self
                            .home_recent_albums_inner
                            .map(|inner| {
                                crate::ui::kitty_art::art_strip_layout(inner.width, inner.height)
                                    .per_row
                            })
                            .unwrap_or(1)
                            .max(1);
                        let visible_count = self.home_album_strip_visible_count().max(1);

                        let rel = self
                            .home
                            .album_selected_index
                            .saturating_sub(self.home.album_scroll_offset);
                        let row = rel / per_row;
                        let col = rel % per_row;
                        let row_end_rel = row * per_row + (per_row - 1);
                        // Can't move right past the row end or past data end.
                        if col + 1 >= per_row || self.home.album_selected_index >= max_idx {
                            return;
                        }
                        // Also avoid stepping into a non-visible slot in a short last row.
                        let candidate_rel = rel + 1;
                        if candidate_rel > row_end_rel {
                            return;
                        }

                        self.home.album_selected_index += 1;

                        // Ensure still visible (row-step scroll).
                        let end = self.home.album_scroll_offset + visible_count.saturating_sub(1);
                        if self.home.album_selected_index > end {
                            let diff = self.home.album_selected_index - end;
                            let rows = diff.div_ceil(per_row);
                            self.home.album_scroll_offset += rows * per_row;
                        }
                        self.home.album_scroll_offset = self.home.album_scroll_offset.min(max_idx);

                        if !self.in_tmux {
                            self.home_art_needs_redraw = true;
                        }
                    } else {
                        // In bottom panes: l escapes to next section.
                        self.home.active_section = self.home_section_step(true);
                        self.home.selected_index = 0;
                    }
                }
            }
            Action::HomeAlbumPlay => {
                if self.active_tab == Tab::Home {
                    if let Some(album_id) = self.home_selected_album_id() {
                        self.play_album_replacing_queue(album_id);
                    }
                }
            }
            Action::HomeAlbumAddToQueue => {
                if self.active_tab == Tab::Home {
                    if let Some(album_id) = self.home_selected_album_id() {
                        self.fetch_and_append_album_to_queue(album_id);
                    }
                }
            }
            Action::ToggleDynamicTheme => {
                if matches!(self.theme.preset, crate::config::ThemePreset::Terminal) {
                    // In terminal/OS mode we inherit colors from the terminal; don't override.
                    return;
                }
                if self.theme.dynamic {
                    // Disable: instant snap back to static accent.
                    self.theme.dynamic = false;
                    self.accent_current = self.theme.accent;
                    self.accent_target = self.theme.accent;
                    self.accent_transition_start = None;
                } else {
                    // Enable: start transition from current to dynamic accent (if any).
                    self.theme.dynamic = true;
                    let target = self.dynamic_accent.unwrap_or(self.theme.accent);
                    self.accent_lerp_from = self.accent_current;
                    self.accent_target = target;
                    self.accent_transition_start = Some(Instant::now());
                }
            }
            Action::TogglePlaylistOverlay
            | Action::PlaylistNavigate(_)
            | Action::PlaylistFocusTracks
            | Action::PlaylistFocusList
            | Action::PlaylistPlayAll
            | Action::PlaylistAppendAll
            | Action::PlaylistPlayTrack
            | Action::PlaylistAppendTrack => {
                self.handle_playlist_action(action);
            }
            Action::PlaylistCreate
            | Action::PlaylistDelete
            | Action::PlaylistRename
            | Action::PlaylistRemoveTrack
            | Action::BrowserAddToPlaylist
            | Action::PlaylistPickerSelect
            | Action::PlaylistPickerCancel
            | Action::PlaylistPickerNavigate(_)
            | Action::PlaylistInputConfirm
            | Action::PlaylistInputCancel
            | Action::PlaylistInputChar(_)
            | Action::PlaylistConfirmYes
            | Action::PlaylistConfirmNo => {
                self.handle_playlist_mutation(action);
            }
            Action::ToggleFavoritesOverlay
            | Action::FavoritesNavigate(_)
            | Action::FavoritesFocusCategories
            | Action::FavoritesFocusItems
            | Action::FavoritesPlay
            | Action::FavoritesAddAndClose
            | Action::FavoritesAppend
            | Action::FavoritesAppendAll => {
                self.handle_favorites_action(action);
            }
            Action::ToggleServerSearch
            | Action::ServerSearchNavigate(_)
            | Action::ServerSearchFocusQuery
            | Action::ServerSearchFocusCategories
            | Action::ServerSearchFocusItems
            | Action::ServerSearchConfirm
            | Action::ServerSearchInput(_)
            | Action::ServerSearchBackspace
            | Action::ServerSearchPlay
            | Action::ServerSearchAppend => {
                self.handle_server_search_action(action);
            }
            Action::None => {}
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.mpris_after_action(&mpris_action_hook);
    }

    // ── Pending artist pre-selection ──────────────────────────────────────────

    /// If `pending_artist_select` is set, find the artist by name in the loaded
    /// artist list, select it, and clear the pending value.
    /// Called whenever the Browser tab becomes active.
    pub fn apply_pending_artist_select(&mut self) {
        if let Some(name) = self.pending_artist_select.take() {
            if let LoadingState::Loaded(artists) = &self.library.artists {
                if let Some(idx) = artists.iter().position(|a| a.name == name) {
                    let artist_id = artists[idx].id.clone();
                    self.library.selected_artist = Some(idx);
                    self.library.selected_album = Some(0);
                    self.library.selected_track = Some(0);
                    self.browser_focus = BrowserColumn::Artists;
                    if !self.library.albums.contains_key(&artist_id) {
                        self.library
                            .albums
                            .insert(artist_id.clone(), LoadingState::Loading);
                        self.fetch_albums(artist_id);
                    }
                }
                // If artist not found, pending was taken (cleared). Switch Browser normally.
            }
            // If artists not yet loaded, pending was taken. No-op.
        }
    }

    // ── Focus movement ────────────────────────────────────────────────────────

    fn handle_focus_right(&mut self) {
        if self.active_tab != Tab::Browser {
            return;
        }
        if self.browse_files() {
            match self.browser_focus {
                BrowserColumn::Artists => {
                    self.browser_focus = BrowserColumn::Tracks;
                    self.sync_folder_preview_from_left();
                }
                BrowserColumn::Albums | BrowserColumn::Tracks => {}
            }
            return;
        }
        if self.browse_albums() {
            match self.browser_focus {
                BrowserColumn::Artists | BrowserColumn::Albums => {
                    if let Some(album) = self.library.current_album() {
                        let album_id = album.id.clone();
                        if !self.library.tracks.contains_key(&album_id) {
                            self.library
                                .tracks
                                .insert(album_id.clone(), LoadingState::Loading);
                            self.fetch_tracks(album_id);
                        }
                    }
                    self.browser_focus = BrowserColumn::Tracks;
                }
                BrowserColumn::Tracks => {}
            }
            return;
        }
        match self.browser_focus {
            BrowserColumn::Artists => {
                if let Some(artist) = self.library.current_artist() {
                    let artist_id = artist.id.clone();
                    if !self.library.albums.contains_key(&artist_id) {
                        self.library
                            .albums
                            .insert(artist_id.clone(), LoadingState::Loading);
                        self.fetch_albums(artist_id);
                    }
                }
                self.browser_focus = BrowserColumn::Albums;
            }
            BrowserColumn::Albums => {
                if let Some(album) = self.library.current_album() {
                    let album_id = album.id.clone();
                    if !self.library.tracks.contains_key(&album_id) {
                        self.library
                            .tracks
                            .insert(album_id.clone(), LoadingState::Loading);
                        self.fetch_tracks(album_id);
                    }
                }
                self.browser_focus = BrowserColumn::Tracks;
            }
            BrowserColumn::Tracks => {} // already rightmost
        }
    }

    fn handle_focus_left(&mut self) {
        if self.active_tab != Tab::Browser {
            return;
        }
        if self.browse_files() {
            match self.browser_focus {
                BrowserColumn::Tracks => {
                    self.browser_focus = BrowserColumn::Artists;
                    self.sync_folder_preview_from_left();
                }
                BrowserColumn::Artists | BrowserColumn::Albums => {}
            }
            return;
        }
        if self.browse_albums() {
            match self.browser_focus {
                BrowserColumn::Tracks => {
                    self.browser_focus = BrowserColumn::Albums;
                }
                BrowserColumn::Artists | BrowserColumn::Albums => {}
            }
            return;
        }
        self.browser_focus = self.browser_focus.left();
    }

    // ── Navigation ────────────────────────────────────────────────────────────

    fn handle_navigate(&mut self, dir: Direction) {
        if self.radio.picker_visible && self.radio.input_mode.is_normal() {
            self.handle_navigate_radio(dir);
            return;
        }
        match self.active_tab {
            Tab::Home => self.handle_navigate_home(dir),
            Tab::Browser => self.handle_navigate_browser(dir, 1),
            Tab::NowPlaying => {
                if self.np_radio_pane_available() {
                    match self.np_pane_focus {
                        NowPlayingPaneFocus::Radio => self.handle_navigate_radio(dir),
                        NowPlayingPaneFocus::Queue if !self.queue.songs.is_empty() => {
                            self.handle_navigate_queue(dir);
                        }
                        NowPlayingPaneFocus::Queue => {}
                    }
                } else if !self.queue.songs.is_empty() {
                    self.handle_navigate_queue(dir);
                }
            }
        }
    }

    fn handle_navigate_radio(&mut self, dir: Direction) {
        if !self.radio.input_mode.is_normal() {
            return;
        }
        let len = match &self.radio.stations {
            LoadingState::Loaded(stations) if !stations.is_empty() => stations.len(),
            _ => return,
        };
        let page = self.queue_viewport_rows.max(1);
        self.radio.selected = match dir {
            Direction::Up => self.radio.selected.saturating_sub(1),
            Direction::Down => (self.radio.selected + 1).min(len - 1),
            Direction::Top => 0,
            Direction::Bottom => len - 1,
            Direction::PageUp => self.radio.selected.saturating_sub(page),
            Direction::PageDown => (self.radio.selected + page).min(len - 1),
        };
        LibraryState::clamp_vertical_scroll(&mut self.radio.scroll, self.radio.selected, len, page);
    }

    fn handle_navigate_home(&mut self, dir: Direction) {
        if self.home.active_section == HomeSection::RecentAlbums {
            if !self.config.home_recent_albums_show_art {
                // No-art list mode: j/k navigate the album list vertically.
                if self.home.recent_albums.is_empty() {
                    return;
                }
                let max_idx = self.home.recent_albums.len().saturating_sub(1);
                let visible_rows = self
                    .home_recent_albums_inner
                    .map(|r| r.height as usize)
                    .unwrap_or(8)
                    .max(1);
                match dir {
                    Direction::Up | Direction::Top => {
                        self.home.album_selected_index =
                            self.home.album_selected_index.saturating_sub(1);
                        if self.home.album_selected_index < self.home.album_scroll_offset {
                            self.home.album_scroll_offset = self.home.album_selected_index;
                        }
                    }
                    Direction::Down | Direction::Bottom => {
                        self.home.album_selected_index =
                            (self.home.album_selected_index + 1).min(max_idx);
                        let scroll_end =
                            self.home.album_scroll_offset + visible_rows.saturating_sub(1);
                        if self.home.album_selected_index > scroll_end {
                            self.home.album_scroll_offset =
                                self.home.album_scroll_offset.saturating_add(1);
                        }
                    }
                    Direction::PageUp => {
                        self.home.album_selected_index =
                            self.home.album_selected_index.saturating_sub(visible_rows);
                        self.home.album_scroll_offset = self
                            .home
                            .album_scroll_offset
                            .min(self.home.album_selected_index);
                    }
                    Direction::PageDown => {
                        self.home.album_selected_index =
                            (self.home.album_selected_index + visible_rows).min(max_idx);
                        let scroll_end =
                            self.home.album_scroll_offset + visible_rows.saturating_sub(1);
                        if self.home.album_selected_index > scroll_end {
                            self.home.album_scroll_offset = self
                                .home
                                .album_selected_index
                                .saturating_sub(visible_rows.saturating_sub(1));
                        }
                    }
                }
                return;
            }

            // Art-strip mode: 2D-ish navigation on the visible grid.
            // - j/k: move up/down one thumbnail row (±per_row)
            // - h/l: move left/right one column (handled by HomeAlbumLeft/Right)
            let max_idx = self.home.recent_albums.len().saturating_sub(1);
            if self.home.recent_albums.is_empty() {
                return;
            }
            let per_row = self
                .home_recent_albums_inner
                .map(|inner| {
                    crate::ui::kitty_art::art_strip_layout(inner.width, inner.height).per_row
                })
                .unwrap_or(1)
                .max(1);
            let visible_count = self.home_album_strip_visible_count().max(1);

            let step = match dir {
                Direction::PageUp | Direction::PageDown => visible_count,
                _ => per_row,
            };

            let mut new_sel = self.home.album_selected_index;
            match dir {
                Direction::Up | Direction::Top | Direction::PageUp => {
                    new_sel = new_sel.saturating_sub(step);
                }
                Direction::Down | Direction::Bottom | Direction::PageDown => {
                    new_sel = (new_sel + step).min(max_idx);
                }
            }
            self.home.album_selected_index = new_sel;

            // Keep selection visible by adjusting scroll in row-sized steps.
            let vis = visible_count;
            let mut off = self.home.album_scroll_offset;
            if self.home.album_selected_index < off {
                let diff = off - self.home.album_selected_index;
                let rows = diff.div_ceil(per_row);
                off = off.saturating_sub(rows * per_row);
            } else {
                let end = off + vis.saturating_sub(1);
                if self.home.album_selected_index > end {
                    let diff = self.home.album_selected_index - end;
                    let rows = diff.div_ceil(per_row);
                    off = off.saturating_add(rows * per_row);
                }
            }
            self.home.album_scroll_offset = off.min(max_idx);

            if !self.in_tmux {
                self.home_art_needs_redraw = true;
            }
            return;
        }
        let section_len = match self.home.active_section {
            HomeSection::RecentAlbums => 0,
            HomeSection::RecentTracks => self.home.recent_tracks.len(),
            HomeSection::TopArtists => self.home.top_artists.len(),
            HomeSection::Rediscover => self.home.rediscover.len(),
            HomeSection::RecentlyAdded => self.home.recently_added.len(),
            HomeSection::RecentlyReleased => self.home.recently_released.len(),
        };
        if section_len == 0 {
            return;
        }
        const HOME_PAGE: usize = 8;
        self.home.selected_index = match dir {
            Direction::Up | Direction::Top => self.home.selected_index.saturating_sub(1),
            Direction::Down | Direction::Bottom => {
                (self.home.selected_index + 1).min(section_len - 1)
            }
            Direction::PageUp => self.home.selected_index.saturating_sub(HOME_PAGE),
            Direction::PageDown => (self.home.selected_index + HOME_PAGE).min(section_len - 1),
        };
    }

    fn handle_navigate_browser(&mut self, dir: Direction, line_steps: usize) {
        if self.browse_files() {
            self.handle_navigate_browser_files(dir, line_steps);
            return;
        }
        if self.browse_albums() && self.browser_focus == BrowserColumn::Artists {
            self.browser_focus = BrowserColumn::Albums;
        }
        match self.browser_focus {
            BrowserColumn::Artists => {
                let result = if let LoadingState::Loaded(artists) = &self.library.artists {
                    // Build navigable index set. Filtered or full.
                    let indices: Vec<usize> =
                        if let Some(q) = self.browser_column_filter(BrowserColumn::Artists) {
                            artists
                                .iter()
                                .enumerate()
                                .filter(|(_, a)| a.name.to_lowercase().contains(q))
                                .map(|(i, _)| i)
                                .collect()
                        } else {
                            (0..artists.len()).collect()
                        };
                    if indices.is_empty() {
                        return;
                    }
                    let cur_pos = self
                        .library
                        .selected_artist
                        .and_then(|sel| indices.iter().position(|&i| i == sel))
                        .unwrap_or(0);
                    let page = self.browser_list_viewport_rows.max(1);
                    let new_pos = match dir {
                        Direction::Up => cur_pos.saturating_sub(line_steps),
                        Direction::Down => (cur_pos + line_steps).min(indices.len() - 1),
                        Direction::Top => 0,
                        Direction::Bottom => indices.len() - 1,
                        Direction::PageUp => cur_pos.saturating_sub(page),
                        Direction::PageDown => (cur_pos + page).min(indices.len() - 1),
                    };
                    let new_orig = indices[new_pos];
                    Some((new_orig, artists[new_orig].id.clone()))
                } else {
                    None
                };
                if let Some((new_idx, artist_id)) = result {
                    self.library.selected_artist = Some(new_idx);
                    self.library.selected_album = Some(0);
                    self.library.selected_track = Some(0);
                    self.abort_stale_album_fetches(Some(&artist_id));
                    self.abort_stale_track_fetches(None);
                    if !self.library.albums.contains_key(&artist_id) {
                        self.library
                            .albums
                            .insert(artist_id.clone(), LoadingState::Loading);
                        self.fetch_albums(artist_id);
                    } else {
                        let first_album_id =
                            self.library.albums.get(&artist_id).and_then(|state| {
                                if let LoadingState::Loaded(albums) = state {
                                    albums.first().map(|a| a.id.clone())
                                } else {
                                    None
                                }
                            });
                        if let Some(album_id) = first_album_id {
                            self.abort_stale_track_fetches(Some(&album_id));
                            if !self.library.tracks.contains_key(&album_id) {
                                self.library
                                    .tracks
                                    .insert(album_id.clone(), LoadingState::Loading);
                                self.fetch_tracks(album_id);
                            }
                        }
                    }
                }
            }
            BrowserColumn::Albums => {
                let result = {
                    let albums_state = if self.library.use_flat_albums {
                        Some(&self.library.flat_albums)
                    } else {
                        let artist_id = match self.library.current_artist() {
                            Some(a) => a.id.clone(),
                            None => return,
                        };
                        self.library.albums.get(&artist_id)
                    };
                    if let Some(LoadingState::Loaded(albums)) = albums_state {
                        let indices: Vec<usize> =
                            if let Some(q) = self.browser_column_filter(BrowserColumn::Albums) {
                                albums
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, a)| {
                                        let name_hit = a.name.to_lowercase().contains(q);
                                        let artist_hit = a
                                            .artist
                                            .as_deref()
                                            .map(|s| s.to_lowercase().contains(q))
                                            .unwrap_or(false);
                                        name_hit || artist_hit
                                    })
                                    .map(|(i, _)| i)
                                    .collect()
                            } else {
                                (0..albums.len()).collect()
                            };
                        if indices.is_empty() {
                            return;
                        }
                        let cur_pos = self
                            .library
                            .selected_album
                            .and_then(|sel| indices.iter().position(|&i| i == sel))
                            .unwrap_or(0);
                        let page = self.browser_list_viewport_rows.max(1);
                        let new_pos = match dir {
                            Direction::Up => cur_pos.saturating_sub(line_steps),
                            Direction::Down => (cur_pos + line_steps).min(indices.len() - 1),
                            Direction::Top => 0,
                            Direction::Bottom => indices.len() - 1,
                            Direction::PageUp => cur_pos.saturating_sub(page),
                            Direction::PageDown => (cur_pos + page).min(indices.len() - 1),
                        };
                        let new_orig = indices[new_pos];
                        Some((new_orig, albums[new_orig].id.clone()))
                    } else {
                        None
                    }
                };
                if let Some((new_idx, album_id)) = result {
                    self.library.selected_album = Some(new_idx);
                    self.library.selected_track = Some(0);
                    self.abort_stale_track_fetches(Some(&album_id));
                    if !self.library.tracks.contains_key(&album_id) {
                        self.library
                            .tracks
                            .insert(album_id.clone(), LoadingState::Loading);
                        self.fetch_tracks(album_id);
                    }
                }
            }
            BrowserColumn::Tracks => {
                let album_id = match self.library.current_album() {
                    Some(a) => a.id.clone(),
                    None => return,
                };
                if let Some(LoadingState::Loaded(songs)) = self.library.tracks.get(&album_id) {
                    let indices: Vec<usize> =
                        album_track_rows(songs, self.browser_column_filter(BrowserColumn::Tracks))
                            .into_iter()
                            .filter_map(AlbumTrackRow::track)
                            .collect();
                    if indices.is_empty() {
                        return;
                    }
                    let cur_pos = self
                        .library
                        .selected_track
                        .and_then(|sel| indices.iter().position(|&i| i == sel))
                        .unwrap_or(0);
                    let page = self.browser_list_viewport_rows.max(1);
                    let new_pos = match dir {
                        Direction::Up => cur_pos.saturating_sub(line_steps),
                        Direction::Down => (cur_pos + line_steps).min(indices.len() - 1),
                        Direction::Top => 0,
                        Direction::Bottom => indices.len() - 1,
                        Direction::PageUp => cur_pos.saturating_sub(page),
                        Direction::PageDown => (cur_pos + page).min(indices.len() - 1),
                    };
                    self.library.selected_track = Some(indices[new_pos]);
                }
            }
        }
    }

    fn handle_navigate_browser_files(&mut self, dir: Direction, line_steps: usize) {
        let page = self.browser_list_viewport_rows.max(1);
        match self.browser_focus {
            BrowserColumn::Artists | BrowserColumn::Albums => {
                let len = if self.folders.path.is_empty() {
                    match &self.folders.roots {
                        LoadingState::Loaded(roots) => {
                            if let Some(q) = self.browser_column_filter(BrowserColumn::Artists) {
                                roots
                                    .iter()
                                    .filter(|r| r.name.to_lowercase().contains(q))
                                    .count()
                            } else {
                                roots.len()
                            }
                        }
                        _ => return,
                    }
                } else {
                    match self.folders.current_listing() {
                        Some(LoadingState::Loaded(listing)) => {
                            let sub = if let Some(q) =
                                self.browser_column_filter(BrowserColumn::Artists)
                            {
                                listing
                                    .directories
                                    .iter()
                                    .filter(|(_, name)| name.to_lowercase().contains(q))
                                    .count()
                            } else {
                                listing.directories.len()
                            };
                            1 + sub
                        }
                        _ => return,
                    }
                };
                if len == 0 {
                    return;
                }
                let cur = self.folders.selected_dir.unwrap_or(0).min(len - 1);
                let new_pos = match dir {
                    Direction::Up => cur.saturating_sub(line_steps),
                    Direction::Down => (cur + line_steps).min(len - 1),
                    Direction::Top => 0,
                    Direction::Bottom => len - 1,
                    Direction::PageUp => cur.saturating_sub(page),
                    Direction::PageDown => (cur + page).min(len - 1),
                };
                self.folders.selected_dir = Some(new_pos);
                self.folders.folder_default_row_pending = false;
                self.sync_folder_preview_from_left();
            }
            BrowserColumn::Tracks => {
                let Some(ref pid) = self.folders.preview_dir_id.clone() else {
                    return;
                };
                if let Some(LoadingState::Loaded(listing)) = self.folders.listings.get(pid) {
                    let rows = folder_preview_rows(
                        listing,
                        self.browser_column_filter(BrowserColumn::Tracks),
                    );
                    if rows.is_empty() {
                        return;
                    }
                    let cur_pos = self.folders.preview_selected_row.min(rows.len() - 1);
                    let new_pos = match dir {
                        Direction::Up => cur_pos.saturating_sub(line_steps),
                        Direction::Down => (cur_pos + line_steps).min(rows.len() - 1),
                        Direction::Top => 0,
                        Direction::Bottom => rows.len() - 1,
                        Direction::PageUp => cur_pos.saturating_sub(page),
                        Direction::PageDown => (cur_pos + page).min(rows.len() - 1),
                    };
                    self.folders.preview_selected_row = new_pos;
                }
            }
        }
    }

    fn handle_navigate_queue(&mut self, dir: Direction) {
        let len = self.queue.songs.len();
        if len == 0 {
            return;
        }
        let page = self.queue_viewport_rows.max(1);
        self.queue.selection = match dir {
            Direction::Up => self.queue.selection.saturating_sub(1),
            Direction::Down => (self.queue.selection + 1).min(len - 1),
            Direction::Top => 0,
            Direction::Bottom => len - 1,
            Direction::PageUp => self.queue.selection.saturating_sub(page),
            Direction::PageDown => (self.queue.selection + page).min(len - 1),
        };
    }

    // ── Select ────────────────────────────────────────────────────────────────

    fn handle_select(&mut self) {
        if self.radio.picker_visible && self.radio.input_mode.is_normal() {
            self.play_radio_from_picker();
            return;
        }
        match self.active_tab {
            Tab::Home => self.handle_select_home(),
            Tab::Browser => {
                if self.browse_files() {
                    match self.browser_focus {
                        BrowserColumn::Artists | BrowserColumn::Albums => {
                            self.folder_activate_selected_dir()
                        }
                        BrowserColumn::Tracks => self.folder_activate_preview_selection(),
                    }
                } else {
                    match self.browser_focus {
                        BrowserColumn::Artists | BrowserColumn::Albums => self.handle_focus_right(),
                        BrowserColumn::Tracks => self.handle_add_to_queue(),
                    }
                }
            }
            Tab::NowPlaying => {
                if self.np_radio_pane_available() {
                    match self.np_pane_focus {
                        NowPlayingPaneFocus::Queue if !self.queue.songs.is_empty() => {
                            self.play_queue_from_np();
                        }
                        NowPlayingPaneFocus::Radio => {
                            self.play_selected_radio_station();
                        }
                        NowPlayingPaneFocus::Queue => {}
                    }
                } else if !self.queue.songs.is_empty() {
                    self.play_current();
                }
            }
        }
    }

    fn handle_select_home(&mut self) {
        match self.home.active_section {
            HomeSection::RecentAlbums => {
                // Enter on album strip: navigate to Browser with the album's artist pre-selected.
                let idx = self.home.album_selected_index;
                if let Some(album) = self.home.recent_albums.get(idx) {
                    let artist_name = album.artist_name.clone();
                    if self.kitty_apc_overlay_active() {
                        let _ = crate::ui::kitty_art::clear_image(self.in_tmux);
                        let _ = crate::ui::kitty_art::clear_art_strip(self.in_tmux);
                    }
                    if self.ratatui_art_ready() && !self.ratatui_uses_kitty_apc() {
                        self.clear_ratatui_art_state();
                    }
                    self.pending_artist_select = Some(artist_name);
                    self.active_tab = Tab::Browser;
                    self.clear_browser_search();
                    self.apply_pending_artist_select();
                }
            }
            HomeSection::RecentTracks => {
                let idx = self.home.selected_index;
                if let Some(record) = self.home.recent_tracks.get(idx).cloned() {
                    // We have a PlayRecord but need a Song. Find it in the queue or
                    // create a minimal Song so we can play it.  The simplest
                    // approach: push a synthetic Song into the queue, then resolve
                    // the stream URL (cache-aware, properly encoded query params).
                    let song_id = record.song_id.clone();
                    // Build a minimal Song for queue display.
                    let song = ratune_subsonic::Song {
                        id: song_id,
                        title: record.track_name.clone(),
                        artist: Some(record.artist_name.clone()),
                        artist_id: Some(record.artist_id.clone()),
                        album_artist: None,
                        album_artist_id: None,
                        album_artists: Vec::new(),
                        album_user_rating: None,
                        artist_user_rating: None,
                        album_created: None,
                        album_play_count: None,
                        album: Some(record.album_name.clone()),
                        album_id: Some(record.album_id.clone()),
                        duration: Some(record.duration_secs as u32),
                        track: None,
                        disc_number: None,
                        year: None,
                        genre: None,
                        cover_art: None,
                        path: None,
                        suffix: None,
                        content_type: None,
                        bit_rate: None,
                        size: None,
                        starred: None,
                        user_rating: None,
                        replay_gain: SongReplayGainInfo {
                            track_gain: None,
                            album_gain: None,
                            track_peak: None,
                            album_peak: None,
                        },
                    };
                    let result = self.enqueue_one(song);
                    if let Some(idx) = result.focus {
                        self.queue.cursor = idx;
                        self.queue.selection = idx;
                    }
                    self.play_gen += 1;
                    let duration = record.duration_secs;
                    let dur = if duration > 0 {
                        Some(std::time::Duration::from_secs(duration))
                    } else {
                        None
                    };
                    let sid = record.song_id.clone();
                    let resolved = match self.queue.current().cloned() {
                        Some(s) => self.resolve_playback(&s),
                        None => ResolvedPlayback::Url(self.song_stream_url(&sid, "", None)),
                    };
                    self.playback.player_loaded = true;
                    let gen = self.play_gen;
                    match resolved {
                        ResolvedPlayback::Cached(path) => {
                            self.playback_from_cache = Some((sid, gen));
                            self.send_player(ratune_player::PlayerCommand::PlayCached {
                                path,
                                duration: dur,
                                gen,
                                replay_gain: None,
                            });
                        }
                        ResolvedPlayback::Url(url) => {
                            self.playback_from_cache = None;
                            self.send_player(ratune_player::PlayerCommand::PlayUrl {
                                url,
                                duration: dur,
                                gen,
                                replay_gain: None,
                            });
                        }
                        ResolvedPlayback::UnavailableOffline => {
                            self.playback_from_cache = None;
                            self.playback.player_loaded = false;
                            self.flash_status_secs(
                                "Track is not available in the offline cache",
                                6,
                            );
                        }
                    }
                }
            }
            HomeSection::TopArtists => {
                // Switch to Browser tab.
                if self.kitty_apc_overlay_active() {
                    let _ = crate::ui::kitty_art::clear_image(self.in_tmux);
                    let _ = crate::ui::kitty_art::clear_art_strip(self.in_tmux);
                }
                if self.ratatui_art_ready() && !self.ratatui_uses_kitty_apc() {
                    self.clear_ratatui_art_state();
                }
                self.active_tab = Tab::Browser;
                self.clear_browser_search();
            }
            HomeSection::Rediscover => {
                // Pre-select the chosen artist in the Browser, then switch.
                if let Some((_, artist_name)) = self.home.rediscover.get(self.home.selected_index) {
                    self.pending_artist_select = Some(artist_name.clone());
                }
                if self.kitty_apc_overlay_active() {
                    let _ = crate::ui::kitty_art::clear_image(self.in_tmux);
                    let _ = crate::ui::kitty_art::clear_art_strip(self.in_tmux);
                }
                if self.ratatui_art_ready() && !self.ratatui_uses_kitty_apc() {
                    self.clear_ratatui_art_state();
                }
                self.active_tab = Tab::Browser;
                self.apply_pending_artist_select();
                self.clear_browser_search();
            }
            HomeSection::RecentlyAdded | HomeSection::RecentlyReleased => {
                // Enter plays the selected album (replace queue).
                if let Some(album_id) = self.home_selected_album_id() {
                    self.play_album_replacing_queue(album_id);
                }
            }
        }
    }

    // ── Queue helpers ─────────────────────────────────────────────────────────

    /// Append a Home-tab recent track to the queue (double-click).
    pub fn append_home_recent_track(&mut self, idx: usize) {
        let Some(record) = self.home.recent_tracks.get(idx).cloned() else {
            return;
        };
        let song = ratune_subsonic::Song {
            id: record.song_id.clone(),
            title: record.track_name.clone(),
            artist: Some(record.artist_name.clone()),
            artist_id: Some(record.artist_id.clone()),
            album_artist: None,
            album_artist_id: None,
            album_artists: Vec::new(),
            album_user_rating: None,
            artist_user_rating: None,
            album_created: None,
            album_play_count: None,
            album: Some(record.album_name.clone()),
            album_id: Some(record.album_id.clone()),
            duration: Some(record.duration_secs as u32),
            track: None,
            disc_number: None,
            year: None,
            genre: None,
            cover_art: None,
            path: None,
            suffix: None,
            content_type: None,
            bit_rate: None,
            size: None,
            starred: None,
            user_rating: None,
            replay_gain: SongReplayGainInfo {
                track_gain: None,
                album_gain: None,
                track_peak: None,
                album_peak: None,
            },
        };
        let was_empty = self.queue.songs.is_empty();
        self.enqueue_one(song);
        self.play_if_queue_was_empty(was_empty);
    }

    /// Append all tracks for a Home-tab rediscover artist (double-click).
    pub fn append_home_rediscover_artist(&mut self, idx: usize) {
        let Some((artist_id, _)) = self.home.rediscover.get(idx).cloned() else {
            return;
        };
        self.fetch_all_tracks_for_artist(
            artist_id,
            self.queue.songs.is_empty(),
            QueueInsert::Append,
        );
    }

    fn handle_add_to_queue(&mut self) {
        if self.browse_files() {
            if let Some(song) = self
                .folders
                .current_preview_track(self.browser_column_filter(BrowserColumn::Tracks))
                .cloned()
            {
                let was_empty = self.queue.songs.is_empty();
                self.enqueue_one(song);
                self.play_if_queue_was_empty(was_empty);
            }
            return;
        }
        if let Some(song) = self.library.current_track().cloned() {
            let was_empty = self.queue.songs.is_empty();
            self.enqueue_one(song);
            self.play_if_queue_was_empty(was_empty);
        }
    }

    /// Append every track from the on-disk metadata index to the queue (after y/n confirm).
    fn handle_confirm_library_index_append_queue(&mut self) {
        if !self.config.library_index_enabled {
            self.flash_status("Library index is disabled in config");
            return;
        }
        if self.library_index_tracks.is_empty() {
            self.flash_status("Library index empty");
            return;
        }
        let songs: Vec<_> = if !self.server_reachable && self.config.cache_enabled {
            self.cache.filter_cached_tracks(&self.library_index_tracks)
        } else {
            self.library_index_tracks.clone()
        };
        if songs.is_empty() {
            self.flash_status_secs("No cached tracks to queue", 5);
            return;
        }
        let was_empty = self.queue.songs.is_empty();
        self.enqueue_append(songs);
        self.play_if_queue_was_empty(was_empty);
    }

    fn handle_add_all_to_queue(&mut self, mode: AddAllMode) {
        if self.browse_files() {
            let Some(songs) = self.folder_preview_songs_for_queue() else {
                return;
            };
            match mode {
                AddAllMode::ReplaceAlbum | AddAllMode::ReplaceArtist => {
                    self.send_player(PlayerCommand::Stop);
                    self.playback.current_song = None;
                    self.playback.elapsed = std::time::Duration::ZERO;
                    self.playback.paused = false;
                    self.playback.player_loaded = false;
                    self.enqueue_replace(songs);
                    if !self.queue.songs.is_empty() {
                        self.play_current();
                    }
                }
                AddAllMode::Append => {
                    let was_empty = self.queue.songs.is_empty();
                    self.enqueue_append(songs);
                    self.play_if_queue_was_empty(was_empty);
                }
                AddAllMode::Prepend => {
                    let was_empty = self.queue.songs.is_empty();
                    self.enqueue_prepend(songs);
                    self.play_if_queue_was_empty(was_empty);
                }
            }
            return;
        }
        match mode {
            AddAllMode::ReplaceAlbum => self.handle_replace_queue_with_current_album(),
            AddAllMode::ReplaceArtist => self.handle_replace_queue_with_current_artist(),
            AddAllMode::Append | AddAllMode::Prepend => {
                let prepend = matches!(mode, AddAllMode::Prepend);
                match self.browser_focus {
                    BrowserColumn::Artists | BrowserColumn::Albums => {
                        if let Some(artist) = self.library.current_artist() {
                            let artist_id = artist.id.clone();
                            let start_playing = self.queue.songs.is_empty();
                            let insert = if prepend {
                                QueueInsert::Prepend
                            } else {
                                QueueInsert::Append
                            };
                            self.fetch_all_tracks_for_artist(artist_id, start_playing, insert);
                        }
                    }
                    BrowserColumn::Tracks => {
                        let album_id = match self.library.current_album() {
                            Some(a) => a.id.clone(),
                            None => return,
                        };
                        if let Some(LoadingState::Loaded(songs)) =
                            self.library.tracks.get(&album_id)
                        {
                            let mut sorted = songs.clone();
                            sorted.sort_by_key(|s| {
                                (s.disc_number.unwrap_or(1), s.track.unwrap_or(0))
                            });
                            let was_empty = self.queue.songs.is_empty();
                            if prepend {
                                self.enqueue_prepend(sorted);
                            } else {
                                self.enqueue_append(sorted);
                            }
                            self.play_if_queue_was_empty(was_empty);
                        }
                    }
                }
            }
        }
    }

    /// Replace the queue with the current album's tracks (from cache), or start a fetch.
    fn handle_replace_queue_with_current_album(&mut self) {
        let album_id = match self.library.current_album() {
            Some(a) => a.id.clone(),
            None => {
                self.flash_status("Select an album");
                return;
            }
        };
        if let Some(LoadingState::Loaded(songs)) = self.library.tracks.get(&album_id) {
            let mut sorted = songs.clone();
            sorted.sort_by_key(|s| (s.disc_number.unwrap_or(1), s.track.unwrap_or(0)));
            self.send_player(PlayerCommand::Stop);
            self.playback.current_song = None;
            self.playback.elapsed = std::time::Duration::ZERO;
            self.playback.paused = false;
            self.playback.player_loaded = false;
            self.enqueue_replace(sorted);
            if !self.queue.songs.is_empty() {
                self.play_current();
            }
        } else {
            let needs_fetch = matches!(
                self.library.tracks.get(&album_id),
                None | Some(LoadingState::NotLoaded | LoadingState::Error(_))
            );
            if needs_fetch {
                self.library
                    .tracks
                    .insert(album_id.clone(), LoadingState::Loading);
                self.fetch_tracks(album_id);
            }
            self.flash_status("Loading album tracks… press again when ready");
        }
    }

    /// Replace the queue with all tracks for the current artist (background fetch).
    fn handle_replace_queue_with_current_artist(&mut self) {
        let Some(artist) = self.library.current_artist() else {
            self.flash_status("Select an artist");
            return;
        };
        let artist_id = artist.id.clone();
        self.handle_clear_queue();
        self.fetch_all_tracks_for_artist(artist_id, true, QueueInsert::Replace);
    }

    fn handle_shuffle(&mut self) {
        let len = self.queue.songs.len();
        if len < 2 {
            return;
        }
        if !self.queue.shuffle_active {
            self.queue.pre_shuffle_order = Some(self.queue.songs.clone());
        } else if self.queue.pre_shuffle_order.is_none() {
            self.queue.pre_shuffle_order = Some(self.queue.songs.clone());
            self.queue.shuffle_active = false;
            return;
        }

        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(12345) as u64;
        let mut rng = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);

        let next_lcg = |state: &mut u64| -> usize {
            *state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (*state >> 33) as usize
        };

        // If something is playing, pull the current track to index 0 first,
        // then Fisher-Yates shuffle indices 1..len (index 0 stays the now-playing track).
        if self.playback.current_song.is_some() && self.queue.cursor < len {
            self.queue.songs.swap(0, self.queue.cursor);
            for i in (1..len).rev() {
                let j = 1 + next_lcg(&mut rng) % i;
                self.queue.songs.swap(i, j);
            }
        } else {
            for i in (1..len).rev() {
                let j = next_lcg(&mut rng) % (i + 1);
                self.queue.songs.swap(i, j);
            }
        }
        self.queue.zero_position();
        self.queue.shuffle_active = true;
    }

    fn handle_toggle_shuffle_mode(&mut self) {
        self.shuffle_mode = !self.shuffle_mode;
        self.theme.apply_shuffle_mode_borders(self.shuffle_mode);
        if self.shuffle_mode {
            self.flash_status("Shuffle mode on — new adds land shuffled");
        } else {
            self.flash_status("Shuffle mode off");
        }
    }

    /// Highlight `index` and ask the next queue paint to center it.
    fn focus_queue_selection(&mut self, index: usize) {
        if self.queue.songs.is_empty() {
            self.queue.zero_position();
            return;
        }
        let last = self.queue.songs.len() - 1;
        self.queue.selection = index.min(last);
        self.queue_recenter_selection = true;
    }

    fn note_duplicate_skips(&mut self, result: &QueueAddResult) {
        if result.added == 0 && result.skipped > 0 {
            let msg = if result.skipped == 1 {
                "Already in queue".to_string()
            } else {
                format!("{} tracks already in queue", result.skipped)
            };
            self.flash_status_secs(msg, 3);
        }
    }

    /// Confirm a non-empty append/prepend in the status bar. `first` is the first added song.
    fn note_queue_add(
        &mut self,
        first: Option<&ratune_subsonic::Song>,
        result: &QueueAddResult,
        front: bool,
    ) {
        let place = if front { "front of queue" } else { "queue" };
        let mut msg = match (result.added, first) {
            (1, Some(song)) => match song.artist.as_deref().filter(|a| !a.is_empty()) {
                Some(artist) => format!("Added to {place}: {} — {artist}", song.title),
                None => format!("Added to {place}: {}", song.title),
            },
            (n, _) => format!("Added {n} tracks to {place}"),
        };
        if result.skipped > 0 {
            msg.push_str(&format!(" ({} already in queue)", result.skipped));
        }
        self.flash_status_secs(msg, 3);
    }

    /// Start playback at the first row when an add filled an empty queue.
    /// The highlight stays on that row so later track changes keep following it.
    fn play_if_queue_was_empty(&mut self, was_empty: bool) {
        if was_empty && !self.queue.songs.is_empty() {
            self.queue.cursor = 0;
            self.focus_queue_selection(0);
            self.play_current();
        }
    }

    fn handle_queue_show_playing(&mut self) {
        if self.queue.songs.is_empty() {
            return;
        }
        self.focus_queue_selection(self.queue.cursor);
    }

    /// Append a block, shuffling play order when shuffle mode is on.
    /// Moves the highlight to the last new row. The playhead stays put.
    fn enqueue_append(&mut self, songs: Vec<ratune_subsonic::Song>) -> QueueAddResult {
        let (songs, skipped, first_existing) = self
            .queue
            .filter_duplicate_adds(songs, self.config.queue_skip_duplicates);
        if songs.is_empty() {
            if let Some(idx) = first_existing {
                self.focus_queue_selection(idx);
            }
            let result = QueueAddResult {
                added: 0,
                skipped,
                focus: first_existing,
            };
            self.note_duplicate_skips(&result);
            return result;
        }
        let added = songs.len();
        let first = songs.first().cloned();
        self.queue.append_block(songs, self.shuffle_mode);
        let focus = self.queue.songs.len().saturating_sub(1);
        self.focus_queue_selection(focus);
        let result = QueueAddResult {
            added,
            skipped,
            focus: Some(focus),
        };
        self.note_queue_add(first.as_ref(), &result, false);
        result
    }

    /// Prepend a block, shuffling play order when shuffle mode is on.
    fn enqueue_prepend(&mut self, songs: Vec<ratune_subsonic::Song>) -> QueueAddResult {
        let (songs, skipped, first_existing) = self
            .queue
            .filter_duplicate_adds(songs, self.config.queue_skip_duplicates);
        if songs.is_empty() {
            if let Some(idx) = first_existing {
                self.focus_queue_selection(idx);
            }
            let result = QueueAddResult {
                added: 0,
                skipped,
                focus: first_existing,
            };
            self.note_duplicate_skips(&result);
            return result;
        }
        let added = songs.len();
        let first = songs.first().cloned();
        if self.shuffle_mode {
            self.queue.prepend_block(songs, true);
        } else {
            self.queue.prepend_songs(songs);
        }
        self.focus_queue_selection(0);
        let result = QueueAddResult {
            added,
            skipped,
            focus: Some(0),
        };
        self.note_queue_add(first.as_ref(), &result, true);
        result
    }

    /// Replace the queue contents (caller handles stop/clear playback as needed).
    fn enqueue_replace(&mut self, songs: Vec<ratune_subsonic::Song>) -> QueueAddResult {
        // Collapse repeated ids inside the replacement only. The previous queue is discarded.
        let (songs, skipped, _) =
            QueueState::default().filter_duplicate_adds(songs, self.config.queue_skip_duplicates);
        let added = songs.len();
        self.queue.replace_with_block(songs, self.shuffle_mode);
        let focus = if added > 0 {
            self.focus_queue_selection(0);
            self.flash_queue_replaced(added);
            Some(0)
        } else {
            None
        };
        QueueAddResult {
            added,
            skipped,
            focus,
        }
    }

    fn enqueue_one(&mut self, song: ratune_subsonic::Song) -> QueueAddResult {
        self.enqueue_append(vec![song])
    }

    /// Apply the current search: move selection to the first filtered result.
    fn handle_search_confirm(&mut self) {
        let q = self.search_mode.query.to_lowercase();
        if q.is_empty() {
            return;
        }
        match self.active_tab {
            Tab::Home => {} // no search targets yet
            Tab::Browser => {
                if self.browse_files() {
                    match self.browser_focus {
                        BrowserColumn::Artists | BrowserColumn::Albums => {
                            if self.folders.path.is_empty() {
                                if let LoadingState::Loaded(roots) = &self.folders.roots {
                                    if let Some(visible_pos) = roots
                                        .iter()
                                        .position(|r| r.name.to_lowercase().contains(&q))
                                    {
                                        self.folders.selected_dir = Some(visible_pos);
                                    }
                                }
                            } else if let Some(LoadingState::Loaded(listing)) =
                                self.folders.current_listing()
                            {
                                if let Some(dp) = listing
                                    .directories
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, (_, n))| n.to_lowercase().contains(&q))
                                    .map(|(i, _)| i)
                                    .enumerate()
                                    .map(|(visible, _)| visible)
                                    .next()
                                {
                                    self.folders.selected_dir = Some(1 + dp);
                                }
                            }
                            self.folders.folder_default_row_pending = false;
                            self.folders.preview_selected_row = 0;
                            self.sync_folder_preview_from_left();
                        }
                        BrowserColumn::Tracks => {
                            if let Some(ref pid) = self.folders.preview_dir_id.clone() {
                                if let Some(LoadingState::Loaded(listing)) =
                                    self.folders.listings.get(pid)
                                {
                                    let rows = folder_preview_rows(
                                        listing,
                                        self.browser_column_filter(BrowserColumn::Tracks),
                                    );
                                    if let Some(ix) = rows.iter().position(|row| match row {
                                        FolderPreviewRow::Dir(i) => {
                                            listing.directories[*i].1.to_lowercase().contains(&q)
                                        }
                                        FolderPreviewRow::Track(i) => {
                                            listing.tracks[*i].title.to_lowercase().contains(&q)
                                        }
                                    }) {
                                        self.folders.preview_selected_row = ix;
                                    }
                                }
                            }
                        }
                    }
                } else {
                    match self.browser_focus {
                        BrowserColumn::Artists => {
                            if let crate::state::LoadingState::Loaded(artists) =
                                &self.library.artists
                            {
                                if let Some(idx) = artists
                                    .iter()
                                    .position(|a| a.name.to_lowercase().contains(&q))
                                {
                                    self.library.selected_artist = Some(idx);
                                    self.library.selected_album = Some(0);
                                    self.library.selected_track = Some(0);
                                    let artist_id = artists[idx].id.clone();
                                    if !self.library.albums.contains_key(&artist_id) {
                                        self.library
                                            .albums
                                            .insert(artist_id.clone(), LoadingState::Loading);
                                        self.fetch_albums(artist_id);
                                    }
                                }
                            }
                        }
                        BrowserColumn::Albums => {
                            let artist_id = match self.library.current_artist() {
                                Some(a) => a.id.clone(),
                                None => return,
                            };
                            if let Some(crate::state::LoadingState::Loaded(albums)) =
                                self.library.albums.get(&artist_id)
                            {
                                if let Some(idx) = albums
                                    .iter()
                                    .position(|a| a.name.to_lowercase().contains(&q))
                                {
                                    self.library.selected_album = Some(idx);
                                    self.library.selected_track = Some(0);
                                    let album_id = albums[idx].id.clone();
                                    if !self.library.tracks.contains_key(&album_id) {
                                        self.library
                                            .tracks
                                            .insert(album_id.clone(), LoadingState::Loading);
                                        self.fetch_tracks(album_id);
                                    }
                                }
                            }
                        }
                        BrowserColumn::Tracks => {
                            let album_id = match self.library.current_album() {
                                Some(a) => a.id.clone(),
                                None => return,
                            };
                            if let Some(crate::state::LoadingState::Loaded(songs)) =
                                self.library.tracks.get(&album_id)
                            {
                                if let Some(idx) = songs
                                    .iter()
                                    .position(|s| s.title.to_lowercase().contains(&q))
                                {
                                    self.library.selected_track = Some(idx);
                                }
                            }
                        }
                    }
                }
            }
            Tab::NowPlaying => {
                if let Some(idx) = self
                    .queue
                    .songs
                    .iter()
                    .position(|s| s.title.to_lowercase().contains(&q))
                {
                    self.focus_queue_selection(idx);
                }
            }
        }
    }

    fn handle_clear_queue(&mut self) {
        self.queue.songs.clear();
        self.queue.zero_position();
        self.queue.clear_shuffle_state();
        self.send_player(PlayerCommand::Stop);
        self.playback.current_song = None;
        self.playback.elapsed = std::time::Duration::ZERO;
        self.playback.paused = false;
        self.playback.player_loaded = false;
    }

    fn handle_remove_from_queue(&mut self) {
        if self.queue.songs.is_empty() {
            return;
        }
        let idx = self.queue.selection;
        let removed_playing = self.playback.current_song.is_some() && idx == self.queue.cursor;
        let was_active = self.playback.player_loaded && !self.playback.paused;

        if self.queue.remove_at(idx).is_none() {
            return;
        }
        self.queue
            .scroll_clamp_selection_visible(self.queue_viewport_rows.max(1));

        if self.queue.songs.is_empty() {
            self.handle_clear_queue();
            return;
        }

        if removed_playing {
            if was_active {
                self.play_current();
            } else {
                self.sync_playback_display_to_queue_cursor();
            }
        }
    }

    /// Update now-playing display to match the queue cursor without starting playback.
    fn sync_playback_display_to_queue_cursor(&mut self) {
        let Some(song) = self.queue.current().cloned() else {
            return;
        };
        let duration = song
            .duration
            .map(|s| std::time::Duration::from_secs(u64::from(s)));
        if let Some(cover_id) = &song.cover_art {
            self.fetch_cover_art(cover_id.clone());
        }
        self.playback.current_song = Some(song);
        self.playback.total = duration;
        self.playback.elapsed = std::time::Duration::ZERO;
        if self.playback.player_loaded {
            self.send_player(PlayerCommand::Stop);
            self.playback.player_loaded = false;
        }
    }

    fn handle_unshuffle(&mut self) {
        if !self.queue.shuffle_active {
            return;
        }
        let original = match &self.queue.pre_shuffle_order {
            Some(o) => o.clone(),
            None => return,
        };
        let current_id = self.queue.current().map(|s| s.id.clone());
        let was_following = self.queue.selection_follows_playhead();
        let selected_id = self
            .queue
            .songs
            .get(self.queue.selection)
            .map(|s| s.id.clone());
        self.queue.songs = original;
        self.queue.shuffle_active = false;
        if let Some(id) = current_id {
            if let Some(idx) = self.queue.songs.iter().position(|s| s.id == id) {
                self.queue.cursor = idx;
            }
        }
        if was_following {
            self.queue.selection = self.queue.cursor;
        } else if let Some(id) = selected_id {
            if let Some(idx) = self.queue.songs.iter().position(|s| s.id == id) {
                self.queue.selection = idx;
            }
        }
        self.queue.clamp_indices();
        self.focus_queue_selection(self.queue.selection);
    }

    fn handle_toggle_queue_loop(&mut self) {
        self.queue.loop_enabled = !self.queue.loop_enabled;
        let state = if self.queue.loop_enabled { "on" } else { "off" };
        self.flash_status_secs(format!("Queue loop {state}"), 2);
    }

    fn handle_toggle_queue_consume(&mut self) {
        self.queue.consume = !self.queue.consume;
        let state = if self.queue.consume { "on" } else { "off" };
        self.flash_status_secs(format!("Queue consume {state}"), 2);
    }

    /// Move the playhead past the current track, removing it when `consume` is set.
    fn advance_queue(&mut self, consume: bool) -> bool {
        if consume {
            self.queue.advance_consuming()
        } else {
            self.queue.next()
        }
    }

    // ── Mouse-click helpers (called from main.rs event handler) ──────────────

    pub fn navigate_browser_wheel(&mut self, dir: Direction) {
        let steps = self.config.browse_mouse_wheel_scroll_lines.max(1);
        self.handle_navigate_browser(dir, steps);
    }

    /// Mouse wheel over the Now Playing sidebar (library queue or radio station list).
    pub fn navigate_np_sidebar_wheel(&mut self, dir: Direction) {
        let steps = self.config.browse_mouse_wheel_scroll_lines.max(1);
        for _ in 0..steps {
            if self.np_radio_pane_available() {
                match self.np_pane_focus {
                    NowPlayingPaneFocus::Radio => self.handle_navigate_radio(dir),
                    NowPlayingPaneFocus::Queue if !self.queue.songs.is_empty() => {
                        self.handle_navigate_queue(dir);
                    }
                    NowPlayingPaneFocus::Queue => {}
                }
            } else if !self.queue.songs.is_empty() {
                self.handle_navigate_queue(dir);
            }
        }
    }

    pub fn navigate_playlist_wheel(&mut self, dir: Direction) {
        let steps = self.config.browse_mouse_wheel_scroll_lines.max(1);
        for _ in 0..steps {
            self.handle_playlist_action(Action::PlaylistNavigate(dir));
        }
    }

    pub fn navigate_favorites_wheel(&mut self, dir: Direction) {
        let steps = self.config.browse_mouse_wheel_scroll_lines.max(1);
        for _ in 0..steps {
            self.handle_favorites_action(Action::FavoritesNavigate(dir));
        }
    }

    pub fn navigate_playlist_picker_wheel(&mut self, dir: Direction) {
        let steps = self.config.browse_mouse_wheel_scroll_lines.max(1);
        for _ in 0..steps {
            self.handle_playlist_mutation(Action::PlaylistPickerNavigate(dir));
        }
    }

    pub fn click_browser_artist(&mut self, orig_idx: usize) {
        if let LoadingState::Loaded(artists) = &self.library.artists {
            if orig_idx >= artists.len() {
                return;
            }
        } else {
            return;
        }
        self.library.selected_artist = Some(orig_idx);
        self.library.selected_album = Some(0);
        self.library.selected_track = Some(0);
        let artist_id = if let LoadingState::Loaded(artists) = &self.library.artists {
            artists[orig_idx].id.clone()
        } else {
            return;
        };
        if !self.library.albums.contains_key(&artist_id) {
            self.library
                .albums
                .insert(artist_id.clone(), LoadingState::Loading);
            self.fetch_albums(artist_id);
        }
    }

    pub fn double_click_browser_artist(&mut self, orig_idx: usize) {
        self.click_browser_artist(orig_idx);
        self.browser_focus = BrowserColumn::Artists;
        if let Some(artist) = self.library.current_artist() {
            let artist_id = artist.id.clone();
            self.fetch_all_tracks_for_artist(
                artist_id,
                self.queue.songs.is_empty(),
                QueueInsert::Append,
            );
        }
    }

    pub fn click_browser_album(&mut self, orig_idx: usize) {
        let artist_id = match self.library.current_artist() {
            Some(a) => a.id.clone(),
            None => return,
        };
        let album_id = {
            let albums = match self.library.albums.get(&artist_id) {
                Some(LoadingState::Loaded(a)) => a,
                _ => return,
            };
            if orig_idx >= albums.len() {
                return;
            }
            albums[orig_idx].id.clone()
        };
        self.library.selected_album = Some(orig_idx);
        self.library.selected_track = Some(0);
        if !self.library.tracks.contains_key(&album_id) {
            self.library
                .tracks
                .insert(album_id.clone(), LoadingState::Loading);
            self.fetch_tracks(album_id);
        }
    }

    pub fn double_click_browser_album(&mut self, orig_idx: usize) {
        let album_id = match self.library.current_artist() {
            Some(artist) => match self.library.albums.get(&artist.id) {
                Some(LoadingState::Loaded(albums)) => albums.get(orig_idx).map(|a| a.id.clone()),
                _ => None,
            },
            None => None,
        };
        self.click_browser_album(orig_idx);
        if let Some(album_id) = album_id {
            self.browser_focus = BrowserColumn::Albums;
            self.fetch_and_append_album_to_queue(album_id);
        }
    }

    pub fn click_folder_dir(&mut self, visible_pos: usize) {
        self.folders.folder_default_row_pending = false;
        self.folders.selected_dir = Some(visible_pos);
        self.folder_activate_selected_dir();
    }

    pub fn double_click_folder_dir(&mut self, visible_pos: usize) {
        self.click_folder_dir(visible_pos);
        self.browser_focus = BrowserColumn::Tracks;
        self.handle_add_all_to_queue(AddAllMode::Append);
    }

    pub fn folder_preview_row_index(&self, visible_row: usize) -> Option<usize> {
        let pid = self.folders.preview_dir_id.clone()?;
        let listing = match self.folders.listings.get(&pid) {
            Some(LoadingState::Loaded(l)) => l,
            _ => return None,
        };
        let rows = folder_preview_rows(listing, self.browser_column_filter(BrowserColumn::Tracks));
        if rows.is_empty() {
            return None;
        }
        let vh = self.browser_list_viewport_rows.max(1);
        let sel_pos = self
            .folders
            .preview_selected_row
            .min(rows.len().saturating_sub(1));
        let mut scroll = self.folders.tracks_scroll;
        FolderBrowseState::clamp_scroll(&mut scroll, sel_pos, rows.len(), vh);
        let clicked = scroll + visible_row;
        (clicked < rows.len()).then_some(clicked)
    }

    pub fn click_folder_preview_row(&mut self, visible_row: usize) {
        let Some(clicked) = self.folder_preview_row_index(visible_row) else {
            return;
        };
        self.folders.preview_selected_row = clicked;
    }

    pub fn double_click_folder_preview_row(&mut self, visible_row: usize) {
        let Some(clicked) = self.folder_preview_row_index(visible_row) else {
            return;
        };
        let Some(pid) = self.folders.preview_dir_id.clone() else {
            return;
        };
        let listing = match self.folders.listings.get(&pid) {
            Some(LoadingState::Loaded(l)) => l,
            _ => return,
        };
        let rows = folder_preview_rows(listing, self.browser_column_filter(BrowserColumn::Tracks));
        self.folders.preview_selected_row = clicked;
        match rows[clicked] {
            FolderPreviewRow::Track(_) => {
                self.browser_focus = BrowserColumn::Tracks;
                self.handle_add_to_queue();
            }
            FolderPreviewRow::Dir(_) => {
                self.folder_activate_preview_selection();
            }
        }
    }

    pub fn click_browser_track(&mut self, orig_idx: usize) {
        let album_id = match self.library.current_album() {
            Some(a) => a.id.clone(),
            None => return,
        };
        let valid = match self.library.tracks.get(&album_id) {
            Some(LoadingState::Loaded(songs)) => orig_idx < songs.len(),
            _ => false,
        };
        if valid {
            self.library.selected_track = Some(orig_idx);
        }
    }

    pub fn double_click_browser_track(&mut self, orig_idx: usize) {
        self.click_browser_track(orig_idx);
        self.browser_focus = BrowserColumn::Tracks;
        self.handle_add_to_queue();
    }

    /// Mouse click on a visible queue row in the Now Playing tab.
    pub fn click_queue_row(&mut self, idx: usize) {
        self.set_queue_selection(idx);
    }

    pub fn double_click_queue_row(&mut self, idx: usize) {
        self.set_queue_selection(idx);
        self.play_queue_from_np();
    }

    /// Highlight a queue row without moving the playhead.
    pub fn set_queue_selection(&mut self, idx: usize) {
        if idx < self.queue.songs.len() {
            self.queue.selection = idx;
            self.queue
                .scroll_clamp_selection_visible(self.queue_viewport_rows.max(1));
        }
    }

    /// Clear an expired status flash (call once per frame in the main loop).
    /// Returns true when a flash expired (the status bar needs a redraw).
    pub fn tick_status_flash(&mut self) -> bool {
        let now = Instant::now();
        let mut changed = false;
        if self.status_flash.as_ref().is_some_and(|(_, d)| now >= *d) {
            self.status_flash = None;
            changed = true;
        }
        if take_expired(&mut self.scrobble_ok_until, now) {
            changed = true;
        }
        changed
    }

    /// True briefly after a scrobble succeeds (status bar shows ✓).
    pub fn scrobble_recently_ok(&self) -> bool {
        self.scrobble_ok_until
            .is_some_and(|deadline| Instant::now() < deadline)
    }

    // ── Playlist overlay ──────────────────────────────────────────────────────

    /// Spawn a background task to fetch all playlists from the server.
    pub fn fetch_playlists(&self) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            match client.get_playlists().await {
                Ok(playlists) => {
                    let _ = tx.send(LibraryUpdate::Playlists(playlists)).await;
                }
                Err(e) => eprintln!("ratune: get_playlists failed — {e}"),
            }
        });
    }

    /// Load tracks for the highlighted playlist (browse-style preview in the right column).
    fn sync_playlist_tracks_for_selection(&mut self) {
        self.playlist_tracks_fetch_deadline = None;
        self.sync_playlist_tracks_for_selection_now();
    }

    /// Debounce track preview fetches while scrolling the playlist list.
    fn schedule_playlist_tracks_for_selection(&mut self) {
        if !self.playlist_overlay.visible {
            return;
        }
        let playlist_id = match &self.playlist_overlay.playlists {
            LoadingState::Loaded(playlists) => playlists
                .get(self.playlist_overlay.selected_playlist_index)
                .map(|p| p.id.clone()),
            _ => None,
        };
        let Some(playlist_id) = playlist_id else {
            return;
        };
        if self.playlist_overlay.loaded_playlist_id.as_deref() == Some(&playlist_id) {
            return;
        }
        if self
            .playlist_overlay
            .tracks_cache
            .contains_key(&playlist_id)
        {
            self.playlist_overlay.loaded_playlist_id = Some(playlist_id.clone());
            self.playlist_overlay.selected_track_index = 0;
            self.playlist_overlay.tracks = LoadingState::Loaded(
                self.playlist_overlay
                    .tracks_cache
                    .get(&playlist_id)
                    .cloned()
                    .unwrap_or_default(),
            );
            return;
        }
        self.playlist_tracks_fetch_deadline = Some(Instant::now() + Duration::from_millis(250));
        let _ = playlist_id;
    }

    /// Returns true when the debounced fetch fired (a redraw is needed).
    pub fn tick_playlist_tracks_fetch(&mut self) -> bool {
        if !take_expired(&mut self.playlist_tracks_fetch_deadline, Instant::now()) {
            return false;
        }
        self.sync_playlist_tracks_for_selection_now();
        true
    }

    fn sync_playlist_tracks_for_selection_now(&mut self) {
        if !self.playlist_overlay.visible {
            return;
        }
        let playlist_id = match &self.playlist_overlay.playlists {
            LoadingState::Loaded(playlists) => playlists
                .get(self.playlist_overlay.selected_playlist_index)
                .map(|p| p.id.clone()),
            _ => None,
        };
        let Some(playlist_id) = playlist_id else {
            return;
        };
        if self.playlist_overlay.loaded_playlist_id.as_deref() == Some(&playlist_id) {
            return;
        }
        if let Some(cached) = self.playlist_overlay.tracks_cache.get(&playlist_id) {
            self.playlist_overlay.loaded_playlist_id = Some(playlist_id);
            self.playlist_overlay.selected_track_index = 0;
            self.playlist_overlay.tracks_scroll = 0;
            self.playlist_overlay.tracks = LoadingState::Loaded(cached.clone());
            return;
        }
        self.playlist_overlay.selected_track_index = 0;
        self.playlist_overlay.tracks_scroll = 0;
        self.playlist_overlay.tracks = LoadingState::Loading;
        self.playlist_overlay.loaded_playlist_id = Some(playlist_id.clone());
        self.fetch_playlist_tracks(playlist_id);
    }

    /// Spawn a background task to fetch the track list for `playlist_id`.
    pub fn fetch_playlist_tracks(&self, playlist_id: String) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            match client.get_playlist(&playlist_id).await {
                Ok(detail) => {
                    let _ = tx
                        .send(LibraryUpdate::PlaylistTracks {
                            playlist_id,
                            songs: detail.songs,
                        })
                        .await;
                }
                Err(e) => {
                    let _ = tx
                        .send(LibraryUpdate::PlaylistTracksError {
                            playlist_id,
                            error: e.to_string(),
                        })
                        .await;
                }
            }
        });
    }

    /// Handle an action directed at the playlist overlay.
    ///
    /// Called both from `dispatch()` (for `TogglePlaylistOverlay` when overlay is
    /// closed) and directly from the event loop (for all keys when overlay is open).
    pub fn handle_playlist_action(&mut self, action: Action) {
        match action {
            Action::TogglePlaylistOverlay => {
                if self.playlist_overlay.visible {
                    self.playlist_overlay.visible = false;
                } else {
                    self.favorites_overlay.visible = false;
                    self.server_search_overlay.visible = false;
                    self.playlist_overlay.visible = true;
                    if matches!(self.playlist_overlay.playlists, LoadingState::NotLoaded) {
                        if self.remote_available() {
                            self.playlist_overlay.playlists = LoadingState::Loading;
                            self.fetch_playlists();
                        } else {
                            self.playlist_overlay.playlists =
                                LoadingState::Error("Server unreachable".into());
                        }
                    } else if matches!(self.playlist_overlay.playlists, LoadingState::Loaded(_)) {
                        self.sync_playlist_tracks_for_selection();
                    }
                }
            }
            Action::PlaylistNavigate(dir) => match self.playlist_overlay.focus {
                PlaylistFocus::List => {
                    let len = match &self.playlist_overlay.playlists {
                        LoadingState::Loaded(playlists) => playlists.len(),
                        _ => 0,
                    };
                    if len == 0 {
                        return;
                    }
                    let page = self.playlist_overlay.list_viewport_rows.max(1);
                    let next = move_list_index(
                        self.playlist_overlay.selected_playlist_index,
                        len,
                        page,
                        dir,
                    );
                    if next != self.playlist_overlay.selected_playlist_index {
                        self.playlist_overlay.selected_playlist_index = next;
                        self.playlist_overlay.selected_track_index = 0;
                        self.schedule_playlist_tracks_for_selection();
                    }
                }
                PlaylistFocus::Tracks => {
                    let len = match &self.playlist_overlay.tracks {
                        LoadingState::Loaded(songs) => songs.len(),
                        _ => 0,
                    };
                    if len == 0 {
                        return;
                    }
                    let page = self.playlist_overlay.tracks_viewport_rows.max(1);
                    self.playlist_overlay.selected_track_index =
                        move_list_index(self.playlist_overlay.selected_track_index, len, page, dir);
                }
            },
            Action::PlaylistFocusTracks => {
                self.playlist_overlay.focus = PlaylistFocus::Tracks;
                self.sync_playlist_tracks_for_selection();
            }
            Action::PlaylistFocusList => {
                self.playlist_overlay.focus = PlaylistFocus::List;
            }
            Action::PlaylistPlayAll => {
                if let LoadingState::Loaded(ref songs) = self.playlist_overlay.tracks {
                    let songs = songs.clone();
                    self.send_player(PlayerCommand::Stop);
                    self.playback.current_song = None;
                    self.playback.elapsed = std::time::Duration::ZERO;
                    self.playback.paused = false;
                    self.playback.player_loaded = false;
                    self.enqueue_replace(songs);
                    if !self.queue.songs.is_empty() {
                        self.play_current();
                    }
                }
                self.playlist_overlay.visible = false;
            }
            Action::PlaylistAppendAll => {
                if let LoadingState::Loaded(ref songs) = self.playlist_overlay.tracks {
                    let was_empty = self.queue.songs.is_empty();
                    self.enqueue_append(songs.clone());
                    self.play_if_queue_was_empty(was_empty);
                }
            }
            Action::PlaylistPlayTrack => {
                if let LoadingState::Loaded(ref songs) = self.playlist_overlay.tracks {
                    if let Some(song) = songs
                        .get(self.playlist_overlay.selected_track_index)
                        .cloned()
                    {
                        self.send_player(PlayerCommand::Stop);
                        self.playback.current_song = None;
                        self.playback.elapsed = std::time::Duration::ZERO;
                        self.playback.paused = false;
                        self.playback.player_loaded = false;
                        self.enqueue_replace(vec![song]);
                        self.play_current();
                    }
                }
                self.playlist_overlay.visible = false;
            }
            Action::PlaylistAppendTrack => {
                if let LoadingState::Loaded(ref songs) = self.playlist_overlay.tracks {
                    if let Some(song) = songs
                        .get(self.playlist_overlay.selected_track_index)
                        .cloned()
                    {
                        let was_empty = self.queue.songs.is_empty();
                        self.enqueue_one(song);
                        self.play_if_queue_was_empty(was_empty);
                    }
                }
            }
            _ => {}
        }
    }

    // ── Favorites overlay ─────────────────────────────────────────────────────

    pub fn fetch_starred(&self) {
        if self.is_player_daemon() || !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let result = client.get_starred2().await.map_err(|e| e.to_string());
            let _ = tx.send(LibraryUpdate::StarredFetched(result)).await;
        });
    }

    fn apply_server_search_results(
        &mut self,
        query: String,
        result: Result<ratune_subsonic::SearchResult3, String>,
    ) {
        self.server_search_overlay.loading = false;
        self.server_search_overlay.last_query = Some(query);
        match result {
            Ok(sr) => {
                self.server_search_overlay.error = None;
                self.server_search_overlay.songs = sr.song;
                self.server_search_overlay.albums = sr.album;
                self.server_search_overlay.artists = sr.artist;
                self.server_search_overlay.selected_item_index = 0;
                self.server_search_overlay.items_scroll = 0;
                // Prefer the first non-empty category.
                let prefer = [
                    FavoritesCategory::Songs,
                    FavoritesCategory::Albums,
                    FavoritesCategory::Artists,
                ];
                for (i, cat) in prefer.iter().enumerate() {
                    let n = match cat {
                        FavoritesCategory::Songs => self.server_search_overlay.songs.len(),
                        FavoritesCategory::Albums => self.server_search_overlay.albums.len(),
                        FavoritesCategory::Artists => self.server_search_overlay.artists.len(),
                    };
                    if n > 0 {
                        self.server_search_overlay.selected_category_index = i;
                        self.server_search_overlay.category = *cat;
                        break;
                    }
                }
                self.server_search_overlay.sync_category_from_index();
                if self.server_search_overlay.focus == ServerSearchFocus::Query {
                    self.server_search_overlay.focus = ServerSearchFocus::Items;
                }
            }
            Err(e) => {
                self.server_search_overlay.error = Some(e);
            }
        }
    }

    fn fetch_server_search(&self, query: String) {
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let result = client
                .search3(&query, 20, 20, 40)
                .await
                .map_err(|e| e.to_string());
            let _ = tx
                .send(LibraryUpdate::ServerSearchResults { query, result })
                .await;
        });
    }

    pub fn handle_server_search_action(&mut self, action: Action) {
        if !self.config.server_search_enabled {
            if self.server_search_overlay.visible {
                self.server_search_overlay.visible = false;
            }
            if matches!(action, Action::ToggleServerSearch) {
                self.flash_status_secs(
                    "Server search is disabled — set [server_search] enabled = true",
                    6,
                );
            }
            return;
        }
        match action {
            Action::ToggleServerSearch => {
                if self.server_search_overlay.visible {
                    self.server_search_overlay.visible = false;
                } else {
                    if !self.remote_available() {
                        self.flash_status_secs("Server search needs a connection", 5);
                        return;
                    }
                    self.playlist_overlay.visible = false;
                    self.favorites_overlay.visible = false;
                    self.server_search_overlay.reset_for_open();
                }
            }
            Action::ServerSearchFocusQuery => {
                self.server_search_overlay.focus = ServerSearchFocus::Query;
            }
            Action::ServerSearchFocusCategories => {
                self.server_search_overlay.focus = ServerSearchFocus::Categories;
            }
            Action::ServerSearchFocusItems => {
                self.server_search_overlay.focus = ServerSearchFocus::Items;
            }
            Action::ServerSearchInput(c) => {
                self.server_search_overlay.focus = ServerSearchFocus::Query;
                self.server_search_overlay.query.push(c);
            }
            Action::ServerSearchBackspace => {
                self.server_search_overlay.focus = ServerSearchFocus::Query;
                self.server_search_overlay.query.pop();
            }
            Action::ServerSearchConfirm => {
                let q = self.server_search_overlay.query.trim().to_string();
                if q.is_empty() {
                    self.flash_status("Enter a search query");
                    return;
                }
                if !self.remote_available() {
                    self.flash_status_secs("Server search needs a connection", 5);
                    return;
                }
                self.server_search_overlay.loading = true;
                self.server_search_overlay.error = None;
                self.server_search_overlay.last_query = Some(q.clone());
                self.fetch_server_search(q);
            }
            Action::ServerSearchNavigate(dir) => match self.server_search_overlay.focus {
                ServerSearchFocus::Query => {
                    if matches!(dir, Direction::Down | Direction::PageDown) {
                        self.server_search_overlay.focus = ServerSearchFocus::Categories;
                    }
                }
                ServerSearchFocus::Categories => {
                    if matches!(dir, Direction::Up | Direction::PageUp)
                        && self.server_search_overlay.selected_category_index == 0
                    {
                        self.server_search_overlay.focus = ServerSearchFocus::Query;
                        return;
                    }
                    let len = FavoritesCategory::ALL.len();
                    let page = self.server_search_overlay.categories_viewport_rows.max(1);
                    let next = move_list_index(
                        self.server_search_overlay.selected_category_index,
                        len,
                        page,
                        dir,
                    );
                    if next != self.server_search_overlay.selected_category_index {
                        self.server_search_overlay.selected_category_index = next;
                        self.server_search_overlay.sync_category_from_index();
                    }
                }
                ServerSearchFocus::Items => {
                    if matches!(dir, Direction::Up | Direction::PageUp)
                        && self.server_search_overlay.selected_item_index == 0
                    {
                        self.server_search_overlay.focus = ServerSearchFocus::Query;
                        return;
                    }
                    let len = self.server_search_overlay.item_count();
                    if len == 0 {
                        return;
                    }
                    let page = self.server_search_overlay.items_viewport_rows.max(1);
                    let next = move_list_index(
                        self.server_search_overlay.selected_item_index,
                        len,
                        page,
                        dir,
                    );
                    self.server_search_overlay.selected_item_index = next;
                }
            },
            Action::ServerSearchPlay => self.server_search_queue_action(true),
            Action::ServerSearchAppend => self.server_search_queue_action(false),
            _ => {}
        }
    }

    fn server_search_queue_action(&mut self, replace: bool) {
        let idx = self.server_search_overlay.selected_item_index;
        match self.server_search_overlay.category {
            FavoritesCategory::Songs => {
                let songs = if self.server_search_overlay.focus == ServerSearchFocus::Categories {
                    self.server_search_overlay.songs.clone()
                } else if let Some(song) = self.server_search_overlay.songs.get(idx) {
                    vec![song.clone()]
                } else {
                    return;
                };
                self.favorites_apply_songs(&songs, replace);
            }
            FavoritesCategory::Albums => {
                if let Some(album) = self.server_search_overlay.albums.get(idx) {
                    if replace {
                        self.queue.songs.clear();
                        self.queue.zero_position();
                        self.queue.clear_shuffle_state();
                        self.fetch_and_replace_queue_with_album(album.id.clone());
                    } else {
                        self.fetch_and_append_album_to_queue(album.id.clone());
                    }
                }
            }
            FavoritesCategory::Artists => {
                if let Some(artist) = self.server_search_overlay.artists.get(idx) {
                    if replace {
                        self.queue.songs.clear();
                        self.queue.zero_position();
                        self.queue.clear_shuffle_state();
                        self.fetch_all_tracks_for_artist(
                            artist.id.clone(),
                            true,
                            QueueInsert::Replace,
                        );
                    } else {
                        self.fetch_all_tracks_for_artist(
                            artist.id.clone(),
                            false,
                            QueueInsert::Append,
                        );
                    }
                }
            }
        }
    }

    pub fn handle_favorites_action(&mut self, action: Action) {
        match action {
            Action::ToggleFavoritesOverlay => {
                if self.favorites_overlay.visible {
                    self.favorites_overlay.visible = false;
                } else {
                    self.playlist_overlay.visible = false;
                    self.server_search_overlay.visible = false;
                    self.favorites_overlay.visible = true;
                    self.favorites_overlay.selected_category_index = 0;
                    self.favorites_overlay.selected_item_index = 0;
                    self.favorites_overlay.category = FavoritesCategory::Songs;
                    self.favorites_overlay.focus = FavoritesFocus::Categories;
                    self.favorites_overlay.loading = true;
                    self.favorites_overlay.error = None;
                    self.favorites_overlay.offline_snapshot = false;
                    if self.remote_available() {
                        self.fetch_starred();
                    } else if self.open_offline_favorites_snapshot() {
                        self.favorites_overlay.loading = false;
                    } else {
                        self.favorites_overlay.loading = false;
                        self.favorites_overlay.error =
                            Some("Server offline — no favorites snapshot".to_string());
                    }
                }
            }
            Action::FavoritesNavigate(dir) => match self.favorites_overlay.focus {
                FavoritesFocus::Categories => {
                    let len = FavoritesCategory::ALL.len();
                    let page = self.favorites_overlay.categories_viewport_rows.max(1);
                    let next = move_list_index(
                        self.favorites_overlay.selected_category_index,
                        len,
                        page,
                        dir,
                    );
                    if next != self.favorites_overlay.selected_category_index {
                        self.favorites_overlay.selected_category_index = next;
                        self.favorites_overlay.selected_item_index = 0;
                        self.favorites_overlay.sync_category_from_index();
                    }
                }
                FavoritesFocus::Items => {
                    let len = self.favorites_overlay.item_count();
                    if len == 0 {
                        return;
                    }
                    let page = self.favorites_overlay.items_viewport_rows.max(1);
                    self.favorites_overlay.selected_item_index =
                        move_list_index(self.favorites_overlay.selected_item_index, len, page, dir);
                }
            },
            Action::FavoritesFocusCategories => {
                self.favorites_overlay.focus = FavoritesFocus::Categories;
            }
            Action::FavoritesFocusItems => {
                self.favorites_overlay.focus = FavoritesFocus::Items;
            }
            Action::FavoritesPlay => {
                self.favorites_queue_action(true, self.favorites_focus_scope());
            }
            Action::FavoritesAddAndClose => {
                self.favorites_queue_action(false, self.favorites_focus_scope());
                self.favorites_overlay.visible = false;
            }
            Action::FavoritesAppend => {
                self.favorites_queue_action(false, self.favorites_focus_scope());
            }
            Action::FavoritesAppendAll => {
                self.favorites_queue_action(false, FavoritesScope::All);
            }
            _ => {}
        }
    }

    /// The category pane targets the whole section; the items pane targets the highlighted row.
    fn favorites_focus_scope(&self) -> FavoritesScope {
        match self.favorites_overlay.focus {
            FavoritesFocus::Categories => FavoritesScope::All,
            FavoritesFocus::Items => FavoritesScope::Selected,
        }
    }

    fn favorites_queue_action(&mut self, replace: bool, scope: FavoritesScope) {
        let idx = self.favorites_overlay.selected_item_index;
        match self.favorites_overlay.category {
            FavoritesCategory::Songs => {
                let songs = match scope {
                    FavoritesScope::All => self.favorites_overlay.songs.clone(),
                    FavoritesScope::Selected => {
                        let Some(song) = self.favorites_overlay.songs.get(idx) else {
                            return;
                        };
                        vec![song.clone()]
                    }
                };
                self.favorites_apply_songs(&songs, replace);
            }
            FavoritesCategory::Albums => {
                if self.favorites_overlay.offline_snapshot && !self.remote_available() {
                    self.flash_status_secs(
                        "Album favorites need a server connection to load tracks",
                        5,
                    );
                    return;
                }
                let ids: Vec<String> = match scope {
                    FavoritesScope::All => self
                        .favorites_overlay
                        .albums
                        .iter()
                        .map(|a| a.id.clone())
                        .collect(),
                    FavoritesScope::Selected => self
                        .favorites_overlay
                        .albums
                        .get(idx)
                        .map(|a| a.id.clone())
                        .into_iter()
                        .collect(),
                };
                if ids.is_empty() {
                    return;
                }
                if ids.len() > 1 {
                    self.flash_status_secs(format!("Loading {} favorite albums…", ids.len()), 3);
                }
                if replace {
                    self.clear_queue_for_replace();
                }
                self.fetch_albums_into_queue(ids, replace);
            }
            FavoritesCategory::Artists => {
                if self.favorites_overlay.offline_snapshot && !self.remote_available() {
                    self.flash_status_secs(
                        "Artist favorites need a server connection to load tracks",
                        5,
                    );
                    return;
                }
                let ids: Vec<String> = match scope {
                    FavoritesScope::All => self
                        .favorites_overlay
                        .artists
                        .iter()
                        .map(|a| a.id.clone())
                        .collect(),
                    FavoritesScope::Selected => self
                        .favorites_overlay
                        .artists
                        .get(idx)
                        .map(|a| a.id.clone())
                        .into_iter()
                        .collect(),
                };
                if ids.is_empty() {
                    return;
                }
                if ids.len() > 1 {
                    self.flash_status_secs(format!("Loading {} favorite artists…", ids.len()), 3);
                }
                if replace {
                    self.clear_queue_for_replace();
                }
                let insert = if replace {
                    QueueInsert::Replace
                } else {
                    QueueInsert::Append
                };
                self.fetch_all_tracks_for_artists(ids, replace, insert);
            }
        }
    }

    fn clear_queue_for_replace(&mut self) {
        self.queue.songs.clear();
        self.queue.zero_position();
        self.queue.clear_shuffle_state();
    }

    fn favorites_apply_songs(&mut self, songs: &[ratune_subsonic::Song], replace: bool) {
        if songs.is_empty() {
            return;
        }
        let mut songs: Vec<ratune_subsonic::Song> = songs.to_vec();
        let mut offline_note = None;
        if self.favorites_overlay.offline_snapshot && !self.remote_available() {
            let before = songs.len();
            songs.retain(|s| self.cache.get_const(&s.id));
            if songs.is_empty() {
                self.flash_status_secs(
                    if before == 0 {
                        "No favorite tracks selected"
                    } else {
                        "No cached favorite tracks available offline"
                    },
                    5,
                );
                return;
            }
            if songs.len() < before {
                offline_note = Some(format!(
                    "Queued {} cached track(s) ({} not downloaded)",
                    songs.len(),
                    before - songs.len()
                ));
            }
        }
        if replace {
            self.send_player(PlayerCommand::Stop);
            self.playback.current_song = None;
            self.playback.elapsed = std::time::Duration::ZERO;
            self.playback.paused = false;
            self.playback.player_loaded = false;
            self.enqueue_replace(songs);
            if !self.queue.songs.is_empty() {
                self.play_current();
            }
        } else {
            let was_empty = self.queue.songs.is_empty();
            self.enqueue_append(songs);
            self.play_if_queue_was_empty(was_empty);
        }
        if let Some(note) = offline_note {
            self.flash_status_secs(note, 4);
        }
    }

    // ── Playlist mutation actions (Phase 8.2) ─────────────────────────────────

    pub fn handle_playlist_mutation(&mut self, action: Action) {
        match action {
            Action::PlaylistCreate => {
                self.playlist_overlay.input_mode = PlaylistInputMode::Creating {
                    buffer: String::new(),
                };
            }
            Action::PlaylistRename => {
                if let LoadingState::Loaded(ref playlists) = self.playlist_overlay.playlists {
                    if let Some(p) = playlists.get(self.playlist_overlay.selected_playlist_index) {
                        self.playlist_overlay.input_mode = PlaylistInputMode::Renaming {
                            buffer: p.name.clone(),
                            playlist_id: p.id.clone(),
                        };
                    }
                }
            }
            Action::PlaylistDelete => {
                if let LoadingState::Loaded(ref playlists) = self.playlist_overlay.playlists {
                    if let Some(p) = playlists.get(self.playlist_overlay.selected_playlist_index) {
                        self.playlist_overlay.input_mode = PlaylistInputMode::Confirming {
                            action: ConfirmAction::DeletePlaylist {
                                id: p.id.clone(),
                                name: p.name.clone(),
                            },
                        };
                    }
                }
            }
            Action::PlaylistInputChar(c) => match &mut self.playlist_overlay.input_mode {
                PlaylistInputMode::Creating { buffer }
                | PlaylistInputMode::Renaming { buffer, .. } => {
                    if c == '\x08' {
                        buffer.pop();
                    } else {
                        buffer.push(c);
                    }
                }
                _ => {}
            },
            Action::PlaylistInputConfirm => {
                match self.playlist_overlay.input_mode.clone() {
                    PlaylistInputMode::Creating { buffer } if !buffer.is_empty() => {
                        self.spawn_create_playlist(buffer);
                    }
                    PlaylistInputMode::Renaming {
                        buffer,
                        playlist_id,
                    } if !buffer.is_empty() => {
                        self.spawn_rename_playlist(playlist_id, buffer);
                    }
                    _ => {}
                }
                self.playlist_overlay.input_mode = PlaylistInputMode::Normal;
            }
            Action::PlaylistInputCancel => {
                self.playlist_overlay.input_mode = PlaylistInputMode::Normal;
            }
            Action::PlaylistConfirmYes => {
                if let PlaylistInputMode::Confirming {
                    action: ConfirmAction::DeletePlaylist { id, .. },
                } = self.playlist_overlay.input_mode.clone()
                {
                    self.spawn_delete_playlist(id);
                    self.playlist_overlay.input_mode = PlaylistInputMode::Normal;
                }
            }
            Action::PlaylistConfirmNo => {
                self.playlist_overlay.input_mode = PlaylistInputMode::Normal;
            }
            Action::PlaylistRemoveTrack => {
                if let (Some(playlist_id), LoadingState::Loaded(ref songs)) = (
                    self.playlist_overlay.loaded_playlist_id.clone(),
                    &self.playlist_overlay.tracks,
                ) {
                    if !songs.is_empty() {
                        let index = self.playlist_overlay.selected_track_index;
                        self.spawn_remove_track(playlist_id, index);
                    }
                }
            }
            Action::BrowserAddToPlaylist => {
                let (song_ids, album_id) = self.playlist_add_selection();
                if let Some(ref album_id) = album_id {
                    if !self.library.tracks.contains_key(album_id) {
                        self.library
                            .tracks
                            .insert(album_id.clone(), LoadingState::Loading);
                        self.fetch_tracks(album_id.clone());
                    }
                }
                if !song_ids.is_empty() || album_id.is_some() {
                    self.open_playlist_picker(song_ids, album_id);
                }
            }
            Action::PlaylistPickerSelect => {
                if let Some(ref picker) = self.playlist_picker {
                    if let Some(playlist) = picker.playlists.get(picker.selected_index) {
                        let playlist_id = playlist.id.clone();
                        let playlist_name = playlist.name.clone();
                        let mut song_ids = picker.song_ids.clone();
                        let album_id = picker.album_id.clone();
                        // Tracks may have finished loading while the picker was open.
                        if song_ids.is_empty() {
                            if let Some(ref aid) = album_id {
                                if let Some(LoadingState::Loaded(songs)) =
                                    self.library.tracks.get(aid)
                                {
                                    song_ids = sorted_album_song_ids(songs);
                                }
                            }
                        }
                        if !song_ids.is_empty() {
                            self.spawn_add_tracks_to_playlist(playlist_id, playlist_name, song_ids);
                        } else if let Some(album_id) = album_id {
                            self.spawn_add_album_to_playlist(playlist_id, playlist_name, album_id);
                        }
                    }
                }
                self.playlist_picker = None;
            }
            Action::PlaylistPickerCancel => {
                self.playlist_picker = None;
            }
            Action::PlaylistPickerNavigate(dir) => {
                if let Some(ref mut picker) = self.playlist_picker {
                    let len = picker.playlists.len();
                    if len == 0 {
                        return;
                    }
                    let page = picker.viewport_rows.max(1);
                    picker.selected_index = move_list_index(picker.selected_index, len, page, dir);
                }
            }
            _ => {}
        }
    }

    fn spawn_create_playlist(&self, name: String) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            match client.create_playlist(&name).await {
                Ok(p) => {
                    let _ = tx.send(LibraryUpdate::PlaylistCreated(p)).await;
                }
                Err(e) => eprintln!("create_playlist failed: {e}"),
            }
        });
    }

    fn spawn_rename_playlist(&self, playlist_id: String, new_name: String) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            match client.rename_playlist(&playlist_id, &new_name).await {
                Ok(()) => {
                    let _ = tx
                        .send(LibraryUpdate::PlaylistRenamed {
                            id: playlist_id,
                            new_name,
                        })
                        .await;
                }
                Err(e) => eprintln!("rename_playlist failed: {e}"),
            }
        });
    }

    fn spawn_delete_playlist(&self, id: String) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            match client.delete_playlist(&id).await {
                Ok(()) => {
                    let _ = tx.send(LibraryUpdate::PlaylistDeleted(id)).await;
                }
                Err(e) => eprintln!("delete_playlist failed: {e}"),
            }
        });
    }

    fn spawn_remove_track(&self, playlist_id: String, index: usize) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            match client.remove_track_from_playlist(&playlist_id, index).await {
                Ok(()) => {
                    let _ = tx
                        .send(LibraryUpdate::PlaylistTrackRemoved {
                            _playlist_id: playlist_id,
                            index,
                        })
                        .await;
                }
                Err(e) => eprintln!("remove_track_from_playlist failed: {e}"),
            }
        });
    }

    fn spawn_fetch_playlists_for_picker(&self) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            match client.get_playlists().await {
                Ok(list) => {
                    let _ = tx.send(LibraryUpdate::PlaylistsForPicker(list)).await;
                }
                Err(e) => eprintln!("get_playlists for picker failed: {e}"),
            }
        });
    }

    /// Resolve what `BrowserAddToPlaylist` should append: a single track, or
    /// every track of the focused album (as song IDs and/or an album id to fetch).
    fn playlist_add_selection(&self) -> (Vec<String>, Option<String>) {
        if self.browse_files() {
            let song_ids = self
                .folders
                .current_preview_track(self.browser_column_filter(BrowserColumn::Tracks))
                .map(|s| vec![s.id.clone()])
                .unwrap_or_default();
            return (song_ids, None);
        }
        if self.browser_focus == BrowserColumn::Albums {
            let Some(album) = self.library.current_album() else {
                return (Vec::new(), None);
            };
            let album_id = album.id.clone();
            if let Some(LoadingState::Loaded(songs)) = self.library.tracks.get(&album_id) {
                return (sorted_album_song_ids(songs), None);
            }
            return (Vec::new(), Some(album_id));
        }
        let song_ids = self
            .library
            .current_track()
            .map(|s| vec![s.id.clone()])
            .unwrap_or_default();
        (song_ids, None)
    }

    fn open_playlist_picker(&mut self, song_ids: Vec<String>, album_id: Option<String>) {
        match &self.playlist_overlay.playlists {
            LoadingState::Loaded(playlists) => {
                self.playlist_picker = Some(PlaylistPicker {
                    playlists: playlists.clone(),
                    selected_index: 0,
                    song_ids,
                    album_id,
                    loading: false,
                    scroll: 0,
                    viewport_rows: 8,
                });
            }
            _ => {
                self.playlist_picker = Some(PlaylistPicker {
                    playlists: vec![],
                    selected_index: 0,
                    song_ids,
                    album_id,
                    loading: true,
                    scroll: 0,
                    viewport_rows: 8,
                });
                self.spawn_fetch_playlists_for_picker();
            }
        }
    }

    fn spawn_add_tracks_to_playlist(
        &self,
        playlist_id: String,
        playlist_name: String,
        song_ids: Vec<String>,
    ) {
        if !self.remote_available() || song_ids.is_empty() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let refs: Vec<&str> = song_ids.iter().map(|s| s.as_str()).collect();
            match client.add_tracks_to_playlist(&playlist_id, &refs).await {
                Ok(()) => {
                    let _ = tx
                        .send(LibraryUpdate::PlaylistTrackAdded {
                            _playlist_id: playlist_id,
                            playlist_name,
                        })
                        .await;
                }
                Err(e) => eprintln!("add_tracks_to_playlist failed: {e}"),
            }
        });
    }

    /// Fetch an album's tracks, then append them all to the playlist.
    fn spawn_add_album_to_playlist(
        &self,
        playlist_id: String,
        playlist_name: String,
        album_id: String,
    ) {
        if !self.remote_available() {
            return;
        }
        let client = self.subsonic.clone();
        let tx = self.library_tx.clone();
        tokio::spawn(async move {
            let mut songs = match client.get_album(&album_id).await {
                Ok(album) => album.song,
                Err(e) => {
                    eprintln!("add_album_to_playlist get_album({album_id}): {e}");
                    return;
                }
            };
            songs.sort_by_key(|s| (s.disc_number.unwrap_or(1), s.track.unwrap_or(0)));
            let song_ids: Vec<String> = songs.into_iter().map(|s| s.id).collect();
            if song_ids.is_empty() {
                return;
            }
            let refs: Vec<&str> = song_ids.iter().map(|s| s.as_str()).collect();
            match client.add_tracks_to_playlist(&playlist_id, &refs).await {
                Ok(()) => {
                    let _ = tx
                        .send(LibraryUpdate::PlaylistTrackAdded {
                            _playlist_id: playlist_id,
                            playlist_name,
                        })
                        .await;
                }
                Err(e) => eprintln!("add_album_to_playlist failed: {e}"),
            }
        });
    }
}

fn sorted_album_song_ids(songs: &[ratune_subsonic::Song]) -> Vec<String> {
    let mut indexed: Vec<(u32, u32, &str)> = songs
        .iter()
        .map(|s| {
            (
                s.disc_number.unwrap_or(1),
                s.track.unwrap_or(0),
                s.id.as_str(),
            )
        })
        .collect();
    indexed.sort_by_key(|&(disc, track, _)| (disc, track));
    indexed
        .into_iter()
        .map(|(_, _, id)| id.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{redraw_due, take_expired, LyricsRequest};
    use std::time::{Duration, Instant};

    #[test]
    fn take_expired_clears_past_deadline() {
        let now = Instant::now();
        let mut slot = Some(now - Duration::from_millis(1));
        assert!(take_expired(&mut slot, now));
        assert!(slot.is_none());
    }

    #[test]
    fn take_expired_keeps_future_deadline() {
        let now = Instant::now();
        let mut slot = Some(now + Duration::from_secs(1));
        assert!(!take_expired(&mut slot, now));
        assert!(slot.is_some());
    }

    #[test]
    fn take_expired_on_empty_slot_is_false() {
        assert!(!take_expired(&mut None, Instant::now()));
    }

    #[test]
    fn redraw_due_after_idle_interval() {
        let t = Instant::now();
        let idle = Duration::from_secs(1);
        assert!(!redraw_due(false, t, t + Duration::from_millis(999), idle));
        assert!(redraw_due(false, t, t + idle, idle));
        assert!(redraw_due(true, t, t, idle));
    }

    #[test]
    fn lyrics_request_suppresses_only_the_same_song() {
        let request = LyricsRequest {
            id: 7,
            song_id: "song-a".into(),
        };
        assert!(request.is_for_song("song-a"));
        assert!(!request.is_for_song("song-b"));
    }

    #[test]
    fn lyrics_request_accepts_only_matching_completions() {
        let request = LyricsRequest {
            id: 7,
            song_id: "song-a".into(),
        };
        assert!(request.matches_completion(7, "song-a"));
        assert!(!request.matches_completion(6, "song-a"));
        assert!(!request.matches_completion(7, "song-b"));
    }

    fn album_json(json: &str) -> ratune_subsonic::Album {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn release_sort_key_prefers_release_date_over_year() {
        let a = album_json(
            r#"{"id":"a","name":"A","year":1999,"releaseDate":{"year":2020,"month":5,"day":1}}"#,
        );
        let key = super::release_sort_key(&a);
        assert_eq!(key.year, Some(2020));
        assert_eq!(key.month, Some(5));
    }

    #[test]
    fn release_sort_key_falls_back_to_year() {
        let empty = album_json(r#"{"id":"a","name":"A","year":1999,"releaseDate":{}}"#);
        assert_eq!(super::release_sort_key(&empty).year, Some(1999));
        let zero = album_json(r#"{"id":"a","name":"A","year":1999,"releaseDate":{"year":0}}"#);
        assert_eq!(super::release_sort_key(&zero).year, Some(1999));
        let none = album_json(r#"{"id":"a","name":"A"}"#);
        assert_eq!(super::release_sort_key(&none).year, None);
    }
}

#[cfg(all(test, unix))]
mod playback_tests {
    use super::{App, PlayerMode, RADIO_SONG_ID_PREFIX};
    use crate::config::Config;
    use ratune_player::PlayerEvent;
    use ratune_subsonic::Song;
    use std::time::Duration;

    fn song(id: &str) -> Song {
        serde_json::from_str(&format!(r#"{{"id":"{id}","title":"{id}"}}"#)).expect("song")
    }

    /// App playing `current`, with tracks "a" and "b" queued and an unreachable server.
    fn app_playing(current: Song) -> App {
        let config = Config::from_toml_for_test(
            r#"
[server]
url = "http://127.0.0.1:9"
username = "user"

[cache]
enabled = false
"#,
        );
        let mut app = App::new_with_mode(config, PlayerMode::Daemon, None).expect("app");
        app.queue.songs = vec![song("a"), song("b")];
        app.playback.current_song = Some(current);
        app.playback.player_loaded = true;
        app.playback.elapsed = Duration::from_secs(5);
        app.playback.total = Some(Duration::from_secs(60));
        app
    }

    #[tokio::test]
    async fn queue_advances_after_failed_gapless_load() {
        let mut app = app_playing(song("a"));
        app.handle_player_event(PlayerEvent::Error("enqueue error: no route".into()));
        app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(app.queue.cursor, 1);
    }

    #[tokio::test]
    async fn stop_keeps_library_track_selected() {
        let mut app = app_playing(song("a"));
        app.mark_stopped();
        assert_eq!(
            app.playback.current_song.as_ref().map(|s| s.id.as_str()),
            Some("a")
        );
        assert_eq!(app.queue.cursor, 0);
        assert_eq!(app.playback.elapsed, Duration::ZERO);
        assert!(app.playback.paused && !app.playback.player_loaded);
    }

    #[tokio::test]
    async fn stopped_radio_is_not_buffering() {
        let mut app = app_playing(song(&format!("{RADIO_SONG_ID_PREFIX}1")));
        app.mark_stopped();
        assert!(app.playback.current_song.is_none());
        assert!(!app.radio_buffering());
    }
}
