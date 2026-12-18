//! Suisho — a crystal-clear desktop music player.
//!
//! The player is the Figma Now Playing frame: a blurred artwork stage, a 440 px
//! player on the left, and a seven-line lyrics column on the right. The frame is
//! authored at 1440×900 and scaled to the window as a whole.
//!
//! The design has no search chrome, so search lives one step behind it: the X
//! at the top-left (or Ctrl/⌘ K) opens the brand-led library, where the hero
//! title, YouTube search and settings are.

use crate::audio::AudioEngine;
use crate::config::{self, Config, PlaybackState, SavedTrack};
use crate::net::{self, Lyrics, Video};
use crate::theme::{self, black, white, Icon, Weight};
use egui::text::{LayoutJob, TextFormat};
use egui::{
    Align2, Color32, CornerRadius, FontId, Id, Margin, Mesh, Pos2, Rect, RichText, Sense, Shape,
    Stroke, TextureHandle, TextureOptions, Ui, Vec2,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

const DESIGN_W: f32 = 1440.0;
const DESIGN_H: f32 = 900.0;
pub const MIN_WINDOW_SIZE: [f32; 2] = [960.0, 600.0];
const SEARCH_ID: &str = "suisho-search";
const MAX_THUMBS_INFLIGHT: usize = 6;
const HISTORY_LIMIT: usize = 50;
/// Upper bound for a single backend seek. `HttpStream::seek` itself times out
/// after 8 s, so this only fires when rodio is truly wedged (e.g. its source
/// ended between the last periodic check and the queue reaching zero). The
/// timed-out request is retired here; the blocked worker is never waited on.
const SEEK_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(20);

/// `SUISHO_DEBUG=1` makes the app explain its timing on stderr.
fn debug(args: std::fmt::Arguments<'_>) {
    if std::env::var_os("SUISHO_DEBUG").is_some() {
        eprintln!("suisho: {args}");
    }
}

/// The decoder knows a file's real length; a cached hint can be stale. Use the
/// same resolved duration for playback bounds and lyric timing so they agree.
fn resolved_duration(reported: f64, decoded: f64) -> f64 {
    if decoded > 0.0 {
        decoded
    } else {
        reported
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Player,
    Library,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LibTab {
    Search,
    Favorites,
}

struct SearchState {
    query: String,
    results: Vec<Video>,
    busy: bool,
    error: Option<String>,
    /// The query whose search has finished, so an empty result list can be
    /// told apart from a search that was never run.
    completed: Option<String>,
    /// The query currently in flight, moved to `completed` only when results
    /// actually arrive.
    pending: Option<String>,
}

/// The inputs needed to run a play request again after it failed.
#[derive(Clone)]
struct PlayRequest {
    id: String,
    raw_title: String,
    channel: String,
    known: Option<SavedTrack>,
    resume: Option<(f64, bool)>,
}

/// An initial resume seek still in flight. The request that started it is kept
/// so a later play request cannot change the identity of its retry.
struct ResumeSeek {
    should_play: bool,
    request: PlayRequest,
}

/// A playback failure that stays on screen until the user retries or dismisses
/// it, instead of disappearing with a four-second toast.
#[derive(Clone)]
struct PlaybackFailure {
    message: String,
    retry: Option<PlayRequest>,
    /// True when the failure came from a seek. A later successful seek on the
    /// same player resolves it; a load failure for another track does not.
    seek_failure: bool,
}

#[derive(Clone)]
struct Track {
    id: String,
    title: String,
    artist: String,
    album: String,
    duration: f64,
}

impl Track {
    fn from_saved(t: &SavedTrack) -> Self {
        Self {
            id: t.id.clone(),
            title: t.title.clone(),
            artist: t.artist.clone(),
            album: t.album.clone(),
            duration: t.duration,
        }
    }

    fn saved(&self) -> SavedTrack {
        SavedTrack {
            id: self.id.clone(),
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            duration: self.duration,
        }
    }
}

struct ReadyTrack {
    id: String,
    title: String,
    artist: String,
    album: String,
    duration: f64,
    source: TrackSource,
    /// `(position_secs, should_play)` when restoring the last session.
    resume: Option<(f64, bool)>,
    /// The request this track was opened for, captured before a newer play
    /// request can replace `last_play` while the resume seek is still running.
    request: PlayRequest,
}

/// Where the audio for a ready track comes from: a finished cache file, or a
/// decoded network stream that keeps downloading in the background while it
/// plays.
enum TrackSource {
    File(PathBuf),
    Stream {
        source: Box<dyn rodio::Source<Item = f32> + Send>,
        error: net::StreamErrorHandle,
    },
}

enum Msg {
    Results(Vec<Video>),
    Track(Box<ReadyTrack>),
    /// Artwork arrived for a track (may come after the audio has started).
    Art {
        id: String,
        bytes: Vec<u8>,
    },
    /// Lyrics arrived for a track (may come after the audio has started).
    Lyrics {
        id: String,
        lyrics: Lyrics,
    },
    SearchError(String),
    PlayError(String),
    Ytdlp(Option<String>),
    Progress {
        id: String,
        done: u64,
        total: u64,
        stage: String,
    },
    Thumb {
        id: String,
        bytes: Option<Vec<u8>>,
    },
    SeekDone {
        generation: u64,
        position: f64,
    },
    SeekError {
        generation: u64,
        target: f64,
        message: String,
        /// True when the coordinator retired a seek whose backend order may
        /// still be pending. The player must be retired so a late byte delivery
        /// cannot apply that order and move active playback to the abandoned
        /// target after the UI already restored the previous position.
        retire: bool,
    },
}

#[derive(Clone, Copy)]
struct Canvas {
    ox: f32,
    oy: f32,
    s: f32,
}

impl Canvas {
    fn new(screen: Rect) -> Self {
        let s = (screen.width() / DESIGN_W)
            .min(screen.height() / DESIGN_H)
            .max(0.1);
        let ox = screen.left() + (screen.width() - DESIGN_W * s) * 0.5;
        let oy = screen.top() + (screen.height() - DESIGN_H * s) * 0.5;
        Self { ox, oy, s }
    }

    fn f(&self, v: f32) -> f32 {
        v * self.s
    }

    fn p(&self, x: f32, y: f32) -> Pos2 {
        Pos2::new(self.ox + x * self.s, self.oy + y * self.s)
    }

    fn r(&self, x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect::from_min_size(self.p(x, y), Vec2::new(w * self.s, h * self.s))
    }

    fn center(&self, x: f32, y: f32) -> Pos2 {
        self.p(x, y)
    }
}

pub struct SuishoApp {
    cfg: Config,
    audio: AudioEngine,
    view: View,
    lib_tab: LibTab,

    search: SearchState,
    track: Option<Track>,
    lyrics: Lyrics,
    /// True while the lyrics lookup for the current track is still running.
    lyrics_pending: bool,
    art_tex: Option<TextureHandle>,
    backdrop_tex: Option<TextureHandle>,
    mark_tex: Option<TextureHandle>,

    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    loading: Option<String>,
    loading_status: String,
    thumbs: HashMap<String, Option<TextureHandle>>,
    thumb_pending: HashSet<String>,
    thumb_queue: VecDeque<String>,
    toast: Option<(String, f64)>,
    /// The last play request, kept so a failure can offer “Try again”.
    last_play: Option<PlayRequest>,
    playback_error: Option<PlaybackFailure>,

    settings_open: bool,
    /// Set when settings opens, so the opening click cannot also dismiss the
    /// modal through its backdrop.
    settings_just_opened: bool,
    key_input: String,
    /// A just-removed API key, kept for a few seconds so Remove is undoable.
    undo_key: Option<(String, f64)>,
    ytdlp: Option<String>,
    ytdlp_checked: bool,

    shuffle: bool,
    repeat: bool,
    lyrics_visible: bool,

    history: Vec<SavedTrack>,
    restore_pending: Option<PlaybackState>,
    /// True while the saved session is being restored but has not loaded yet.
    /// Exit must not overwrite that saved session with a placeholder track.
    restore_in_flight: bool,
    last_persist: f64,
    /// A restored position that rodio has not reported yet because the sink is
    /// paused. Displayed (and persisted) until playback actually reaches it.
    seek_hint: f64,
    /// The target shown while a seek slider is held, before the seek is
    /// dispatched on release. Kept separately so dragging backwards previews
    /// the new position without persisting it.
    drag_preview: Option<f64>,
    /// A seek dispatched to the audio worker; the displayed position follows
    /// `seek_hint` until the worker reports success or failure.
    seek_pending: bool,
    /// The confirmed position before the active seek, restored if it fails
    /// because rodio can report the failed target as the current position.
    seek_fallback: f64,
    /// A seek target rodio reported even though the seek failed. The backend
    /// position is not trusted again until it moves away from this value.
    seek_failed_target: Option<f64>,
    /// The newest seek requested while another was still in flight. Backend
    /// seeks run one at a time so they cannot land out of user order.
    queued_seek: Option<f64>,
    /// An initial resume seek still in flight. Playback starts once the
    /// off-thread seek reaches the requested offset, if that was the intent.
    resume_seek: Option<ResumeSeek>,
    /// Signals the in-flight seek's watchdog to release a worker blocked in
    /// rodio's `try_seek` (e.g. when the player is replaced or stopped).
    seek_cancel: Arc<AtomicBool>,
    /// Last target sent to the backend, kept separate from the drag preview so
    /// repeated keyboard steps build on it even if the backend reports late.
    active_seek_target: Option<f64>,
    /// Bumped whenever the player is replaced or stopped, so a late seek
    /// completion from an earlier player is ignored.
    playback_generation: u64,
    /// The track id whose natural end already triggered a failed auto-advance,
    /// so we don't retry the same transition on every frame.
    auto_advance_blocked_id: Option<String>,

    lyrics_offset: f32,
    lyrics_manual_until: f64,
    splash_start: Option<std::time::Instant>,
    /// Wall-clock fallback for playback position when the audio backend reports 0.
    clock_base: f64,
    clock_started: Option<std::time::Instant>,
}

impl SuishoApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::install(&cc.egui_ctx);

        let cfg = Config::load();
        let (tx, rx) = channel();
        let mark_tex = texture_from_bytes(
            &cc.egui_ctx,
            "brand-mark",
            include_bytes!("../assets/mark.png"),
        );
        let key_input = String::new();

        // Checking `yt-dlp --version` spawns a process; never block the first
        // frame on it.
        {
            let tx = tx.clone();
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                let version = net::ytdlp_version();
                let _ = tx.send(Msg::Ytdlp(version));
                ctx.request_repaint();
            });
        }
        // Resolve the IPv4 probe once, off the UI and search threads.
        std::thread::spawn(net::warm);

        let restored_track = cfg.last.as_ref().map(|l| Track::from_saved(&l.track));
        let restore_pending = cfg.last.clone();
        let view = if restore_pending.is_some() {
            View::Player
        } else {
            View::Library
        };
        let restore_in_flight = restore_pending.is_some();

        Self {
            audio: AudioEngine::new(cfg.volume),
            view,
            lib_tab: LibTab::Search,
            cfg,
            search: SearchState {
                query: String::new(),
                results: Vec::new(),
                busy: false,
                error: None,
                completed: None,
                pending: None,
            },
            track: restored_track,
            lyrics: Lyrics::default(),
            lyrics_pending: false,
            art_tex: None,
            backdrop_tex: None,
            mark_tex,
            tx,
            rx,
            loading: None,
            loading_status: String::new(),
            thumbs: HashMap::new(),
            thumb_pending: HashSet::new(),
            thumb_queue: VecDeque::new(),
            toast: None,
            last_play: None,
            playback_error: None,
            settings_open: false,
            settings_just_opened: false,
            key_input,
            undo_key: None,
            ytdlp: None,
            ytdlp_checked: false,
            shuffle: false,
            repeat: false,
            lyrics_visible: true,
            history: Vec::new(),
            restore_pending,
            restore_in_flight,
            last_persist: -100.0,
            seek_hint: 0.0,
            drag_preview: None,
            seek_pending: false,
            seek_fallback: 0.0,
            seek_failed_target: None,
            queued_seek: None,
            resume_seek: None,
            seek_cancel: Arc::new(AtomicBool::new(false)),
            active_seek_target: None,
            playback_generation: 0,
            auto_advance_blocked_id: None,
            lyrics_offset: 3.0,
            lyrics_manual_until: 0.0,
            splash_start: None,
            clock_base: 0.0,
            clock_started: None,
        }
    }

    // -----------------------------------------------------------------------
    // Messaging
    // -----------------------------------------------------------------------

    fn toast(&mut self, msg: impl Into<String>, now: f64) {
        self.toast = Some((msg.into(), now + 4.0));
    }

    fn poll(&mut self, ctx: &egui::Context, now: f64) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Results(v) => {
                    self.search.results = v;
                    self.search.busy = false;
                    let pending = self.search.pending.take();
                    // Only call it a finished query if the field still holds it;
                    // otherwise the user typed something new while this ran.
                    self.search.completed = pending.filter(|q| q == self.search.query.trim());

                    // Artwork is fetched separately so results appear instantly
                    // and the title cards fill in as thumbnails arrive. A small
                    // queue keeps the number of in-flight requests bounded.
                    for video in &self.search.results {
                        if !self.thumbs.contains_key(&video.id)
                            && !self.thumb_pending.contains(&video.id)
                            && !self.thumb_queue.contains(&video.id)
                        {
                            self.thumb_queue.push_back(video.id.clone());
                        }
                    }
                    self.pump_thumbs(ctx);
                }
                Msg::SearchError(e) => {
                    self.search.busy = false;
                    self.search.error = Some(e);
                    self.search.pending = None;
                    self.search.completed = None;
                }
                Msg::Ytdlp(version) => {
                    self.ytdlp = version;
                    self.ytdlp_checked = true;
                }
                Msg::Thumb { id, bytes } => {
                    self.thumb_pending.remove(&id);
                    let tex = bytes
                        .as_deref()
                        .and_then(|b| texture_from_bytes(ctx, &format!("thumb-{id}"), b));
                    self.thumbs.insert(id, tex);
                    self.pump_thumbs(ctx);
                }
                Msg::Track(rt) => {
                    let ReadyTrack {
                        id,
                        title,
                        artist,
                        album,
                        duration,
                        source,
                        resume,
                        request,
                    } = *rt;
                    let (start, should_play) = resume.unwrap_or((0.0, true));
                    // Start paused for a resume: the seek runs on a worker
                    // thread, and nothing from offset zero should be heard
                    // while it waits for the target bytes. Small saved offsets
                    // are not seeked; start the clock at zero so they are not
                    // reported as already played.
                    let initial_play = if start > 0.5 { false } else { should_play };
                    let loaded = match source {
                        TrackSource::File(path) => {
                            self.audio.load_at(&path, duration, initial_play)
                        }
                        TrackSource::Stream { source, error } => {
                            let err = std::sync::Arc::new(move || error.error());
                            self.audio
                                .load_source(source, duration, initial_play, Some(err))
                        }
                    };
                    match loaded {
                        Ok(()) => {
                            // A new player invalidates any seek still running on
                            // the previous one. A restoration is only complete
                            // once its initial seek confirms the saved offset.
                            self.invalidate_seek();
                            if start <= 0.5 {
                                self.restore_in_flight = false;
                            }
                            // Commit the new track only after audio is actually ready.
                            if let Some(prev) = &self.track {
                                if prev.id != id {
                                    let saved = prev.saved();
                                    self.history.push(saved);
                                    if self.history.len() > HISTORY_LIMIT {
                                        self.history.remove(0);
                                    }
                                }
                            }
                            let initial_pos = if start > 0.5 { start } else { 0.0 };
                            self.seek_hint = initial_pos;
                            self.seek_fallback = initial_pos;
                            self.seek_failed_target = None;
                            self.queued_seek = None;
                            self.active_seek_target = None;
                            self.resume_seek = None;
                            self.seek_pending = false;
                            self.auto_advance_blocked_id = None;
                            self.drag_preview = None;
                            self.clock_base = initial_pos;
                            self.clock_started = if self.audio.is_paused() {
                                None
                            } else {
                                Some(std::time::Instant::now())
                            };
                            if start > 0.5 {
                                // Seek to the resume offset on a worker thread.
                                // The HTTP seek can wait for the target bytes,
                                // so it must never run on the UI thread.
                                self.resume_seek = Some(ResumeSeek {
                                    should_play,
                                    request,
                                });
                                self.dispatch_seek(start, ctx);
                            }
                            self.track = Some(Track {
                                id: id.clone(),
                                title,
                                artist,
                                album,
                                duration,
                            });
                            // Artwork and lyrics arrive separately; never show the
                            // previous track's cover or words in the meantime.
                            self.art_tex = None;
                            self.backdrop_tex = None;
                            self.lyrics = Lyrics::default();
                            self.lyrics_pending = true;
                            self.lyrics_offset = 3.0;
                            self.lyrics_manual_until = 0.0;
                            self.loading_status.clear();
                            self.loading = None;
                            self.playback_error = None;
                            debug(format_args!(
                                "{id}: playing from {start:.1}s (stream={})",
                                self.audio.is_streaming()
                            ));
                            self.save_last();
                            self.view = View::Player;
                        }
                        Err(e) => {
                            self.loading = None;
                            self.loading_status.clear();
                            // No player was installed, so this load never
                            // replaced the saved session. Keep `restore_in_flight`
                            // set until a successful load commits a new session;
                            // otherwise exit would overwrite the saved track and
                            // offset with a paused, zero-position placeholder.
                            // Keep the current track intact if one was playing,
                            // and keep the failure visible until it is handled.
                            self.playback_error = Some(PlaybackFailure {
                                message: format!("Audio error: {e}"),
                                retry: self.failure_retry(),
                                seek_failure: false,
                            });
                        }
                    }
                }
                Msg::Art { id, bytes } => {
                    if self.track.as_ref().map(|t| t.id.as_str()) == Some(id.as_str()) {
                        self.art_tex = texture_from_bytes(ctx, "cover", &bytes);
                        self.backdrop_tex = blurred_texture(ctx, "backdrop", &bytes);
                    }
                }
                Msg::Lyrics { id, lyrics } => {
                    if self.track.as_ref().map(|t| t.id.as_str()) == Some(id.as_str()) {
                        self.lyrics = lyrics;
                        self.lyrics_pending = false;
                        self.lyrics_offset = 3.0;
                        self.lyrics_manual_until = 0.0;
                    }
                }
                Msg::PlayError(e) => {
                    self.loading = None;
                    self.loading_status.clear();
                    self.playback_error = Some(PlaybackFailure {
                        message: e,
                        retry: self.failure_retry(),
                        seek_failure: false,
                    });
                }
                Msg::SeekDone {
                    generation,
                    position,
                } => {
                    if generation != self.playback_generation {
                        continue;
                    }
                    self.seek_pending = false;
                    self.seek_hint = position;
                    self.seek_fallback = position;
                    self.seek_failed_target = None;
                    self.clock_base = position;
                    if let Some(resume) = self.resume_seek.take() {
                        // The initial resume seek reached its offset; the
                        // saved session is now safe to overwrite.
                        self.restore_in_flight = false;
                        if resume.should_play {
                            self.audio.play();
                        }
                    }
                    if !self.audio.is_paused() {
                        self.clock_started = Some(std::time::Instant::now());
                    }
                    // A successful seek resolves a previous seek failure for this
                    // same player. Do not clear a load failure for another track.
                    if self.playback_error.as_ref().is_some_and(|f| f.seek_failure) {
                        self.playback_error = None;
                    }
                    self.save_last();
                    if let Some(next) = self.queued_seek.take() {
                        self.dispatch_seek(next, ctx);
                    }
                }
                Msg::SeekError {
                    generation,
                    target,
                    message: e,
                    retire,
                } => {
                    if generation != self.playback_generation {
                        continue;
                    }
                    self.seek_pending = false;
                    let retire_was_playing = retire && self.playing();
                    if retire {
                        // The backend order is still pending on this player.
                        // Drop the active handle so a late byte delivery cannot
                        // apply it and jump playback to the abandoned target;
                        // the retry below rebuilds from the confirmed position.
                        self.audio.stop();
                    }
                    // Rodio can report the failed target as the current
                    // position, so recover to the last confirmed position
                    // instead of trusting `audio.position()` here.
                    self.seek_failed_target = Some(target);
                    self.seek_hint = self.seek_fallback;
                    self.clock_base = self.seek_fallback;
                    self.clock_started = if self.audio.is_paused() {
                        None
                    } else {
                        Some(std::time::Instant::now())
                    };
                    if let Some(resume) = self.resume_seek.take() {
                        // The saved offset was never reached. Keep it out of
                        // the runtime fallback and the next persisted session.
                        self.restore_in_flight = false;
                        self.seek_hint = 0.0;
                        self.seek_fallback = 0.0;
                        self.clock_base = 0.0;
                        // Keep the failed-target marker: rodio can still read
                        // the rejected offset, and `confirmed_position` must go
                        // on rejecting it until the backend moves away.
                        // Do not overwrite a newer explicit load failure (e.g. a
                        // failed replacement request) that is still on screen.
                        if self.playback_error.as_ref().is_none_or(|f| f.seek_failure) {
                            self.playback_error = Some(PlaybackFailure {
                                message: format!("Could not resume playback: {e}"),
                                // Retry the track this seek belonged to. A newer
                                // play request may have replaced `last_play`.
                                retry: Self::retry_from(&resume.request, 0.0, resume.should_play),
                                seek_failure: true,
                            });
                        }
                    }
                    if retire && self.playback_error.is_none() {
                        // The player was dropped while a backend seek was still
                        // pending. Give the user a retry that resumes from the
                        // confirmed position instead of leaving a stopped track
                        // whose Play button would restart at zero.
                        let fallback = self.seek_fallback;
                        let retry = self.track.as_ref().map(|t| PlayRequest {
                            id: t.id.clone(),
                            raw_title: String::new(),
                            channel: t.artist.clone(),
                            known: Some(t.saved()),
                            resume: Some((fallback, retire_was_playing)),
                        });
                        self.playback_error = Some(PlaybackFailure {
                            message: format!("Playback interrupted: {e}"),
                            retry,
                            seek_failure: true,
                        });
                    }
                    self.toast(format!("Seek failed: {e}"), now);
                    if let Some(next) = self.queued_seek.take() {
                        self.dispatch_seek(next, ctx);
                    }
                }
                Msg::Progress {
                    id,
                    done,
                    total,
                    stage,
                } => {
                    if self.loading.as_deref() == Some(id.as_str()) {
                        self.loading_status = match stage.as_str() {
                            "resolving" => "Resolving audio…".to_owned(),
                            "signin" => "Signing in with your browser…".to_owned(),
                            "cached" => "Loading cached audio…".to_owned(),
                            "streaming" => "Buffering stream…".to_owned(),
                            "downloading" if total > 0 => {
                                let pct = (done as f64 / total as f64 * 100.0).clamp(0.0, 100.0);
                                format!(
                                    "Downloading… {pct:.0}% ({}/{})",
                                    fmt_bytes(done),
                                    fmt_bytes(total)
                                )
                            }
                            "downloading" => format!("Downloading… {}", fmt_bytes(done)),
                            _ => "Fetching…".to_owned(),
                        };
                    }
                }
            }
        }

        // Once playback actually reaches a restored seek, the hint is obsolete.
        // Don't clear while a seek is pending (backward seeks would be wiped early).
        if self.audio.is_loaded()
            && !self.audio.is_paused()
            && !self.seek_pending
            && self.seek_hint > 0.0
            && self.audio.position() >= self.seek_hint
        {
            self.seek_hint = 0.0;
        }
    }

    fn pump_thumbs(&mut self, ctx: &egui::Context) {
        while self.thumb_pending.len() < MAX_THUMBS_INFLIGHT {
            let Some(id) = self.thumb_queue.pop_front() else {
                break;
            };
            if self.thumbs.contains_key(&id) || self.thumb_pending.contains(&id) {
                continue;
            }
            self.thumb_pending.insert(id.clone());
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let bytes = net::fetch_thumb(&id);
                let _ = tx.send(Msg::Thumb { id, bytes });
                ctx.request_repaint();
            });
        }
    }

    fn start_search(&mut self, ctx: &egui::Context) {
        let query = self.search.query.trim().to_owned();
        if query.is_empty() || self.search.busy {
            return;
        }
        let key = match net::require_key(self.cfg.key()) {
            Ok(k) => k,
            Err(e) => {
                self.search.error = Some(format!("{e:#}"));
                self.settings_open = true;
                return;
            }
        };
        self.search.busy = true;
        self.search.error = None;
        self.search.completed = None;
        self.search.pending = Some(query.clone());
        self.view = View::Library;
        self.lib_tab = LibTab::Search;

        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let msg = match net::search(&key, &query) {
                Ok(v) => Msg::Results(v),
                Err(e) => Msg::SearchError(format!("{e:#}")),
            };
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
    }

    fn start_play(&mut self, video: Video, ctx: &egui::Context) {
        self.dispatch_play(ctx, video.id, video.title, video.channel, None, None);
    }

    fn play_saved(&mut self, saved: SavedTrack, resume: Option<(f64, bool)>, ctx: &egui::Context) {
        let channel = saved.artist.clone();
        self.dispatch_play(
            ctx,
            saved.id.clone(),
            String::new(),
            channel,
            Some(saved),
            resume,
        );
    }

    /// Download (or reuse the cache), fetch artwork and lyrics in parallel, then
    /// hand the finished track back to the UI thread. `known` carries cleaned
    /// metadata for favourites/history/restore, so a restored song keeps the
    /// exact title and artist the user last saw.
    fn dispatch_play(
        &mut self,
        ctx: &egui::Context,
        id: String,
        raw_title: String,
        channel: String,
        known: Option<SavedTrack>,
        resume: Option<(f64, bool)>,
    ) {
        if self.loading.is_some() {
            return;
        }
        let request = PlayRequest {
            id: id.clone(),
            raw_title: raw_title.clone(),
            channel: channel.clone(),
            known: known.clone(),
            resume,
        };
        self.last_play = Some(request.clone());
        self.playback_error = None;
        self.auto_advance_blocked_id = None;
        self.loading = Some(id.clone());
        self.loading_status = "Resolving audio…".to_owned();
        let label = known
            .as_ref()
            .map(|k| k.title.clone())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| raw_title.clone());
        if !label.is_empty() {
            self.toast(format!("Fetching “{label}”…"), ctx.input(|i| i.time));
        }

        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        let cache = config::cache_dir();
        let duration_hint = known.as_ref().map(|k| k.duration).unwrap_or(0.0);
        let id_for_progress = id.clone();
        let request_for_track = request.clone();
        std::thread::spawn(move || {
            // Resolve cleaned metadata before the network work so lyrics can be
            // looked up in parallel with the download.
            let (title, artist, album) = match &known {
                Some(k) if !k.title.trim().is_empty() => {
                    (k.title.clone(), k.artist.clone(), k.album.clone())
                }
                _ => {
                    let (mut artist, track) = net::split_title(&raw_title);
                    let channel = net::clean_artist(&channel);
                    if artist == "YouTube" || artist.trim().is_empty() {
                        artist = channel.clone();
                    }
                    let album = if channel.is_empty() || channel.eq_ignore_ascii_case(&artist) {
                        String::new()
                    } else {
                        channel
                    };
                    (track, artist, album)
                }
            };

            let tx_progress = tx.clone();
            let ctx_progress = ctx2.clone();
            let progress_id = id_for_progress.clone();
            let dl_id = id.clone();
            let lyr_title = title.clone();
            let lyr_artist = artist.clone();

            let report = |done: u64, total: u64, stage: &str| {
                let _ = tx_progress.send(Msg::Progress {
                    id: progress_id.clone(),
                    done,
                    total,
                    stage: stage.to_owned(),
                });
                ctx_progress.request_repaint();
            };

            // Audio first: playback should start as soon as the first chunk is
            // buffered, without waiting on artwork, lyrics or a full download.
            let dispatch_started = std::time::Instant::now();
            let open = || -> anyhow::Result<(TrackSource, f64)> {
                // A song that was downloaded before starts instantly, even
                // offline, so keep that fast path.
                if let Some((path, len)) = net::cached_audio(&cache, &dl_id) {
                    let decoded = std::fs::File::open(&path)
                        .ok()
                        .and_then(|f| rodio::Decoder::try_from(f).ok());
                    if let Some(decoder) = decoded {
                        // The decoder knows the cached file's real duration even
                        // when the caller had no hint, so plain lyrics can still
                        // be estimated against it.
                        let decoded_dur = rodio::Source::total_duration(&decoder)
                            .map(|d| d.as_secs_f64())
                            .unwrap_or(0.0);
                        report(len, len, "cached");
                        return Ok((
                            TrackSource::File(path),
                            resolved_duration(duration_hint, decoded_dur),
                        ));
                    }
                    let _ = std::fs::remove_file(&path);
                }
                let (http, duration) =
                    net::open_stream(&dl_id, duration_hint, |stage| report(0, 0, stage))?;
                let stream_error = http.error_handle();
                let total = http.byte_len();
                if total == 0 {
                    // Symphonia's MP4 reader treats a seekable source with no
                    // byte length as a fatal init error, which Rodio turns into
                    // a panic. A buffered prefix is not a length. Let the full
                    // download fallback below provide a seekable local file.
                    anyhow::bail!("the audio stream did not report its length");
                }
                let decoder = rodio::Decoder::builder()
                    .with_data(http)
                    .with_hint("m4a")
                    .with_coarse_seek(true)
                    .with_byte_len(total)
                    .build()
                    .map_err(|e| anyhow::anyhow!("decode audio stream: {e}"))?;
                let decoded = rodio::Source::total_duration(&decoder)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                Ok((
                    TrackSource::Stream {
                        source: Box::new(decoder),
                        error: stream_error,
                    },
                    resolved_duration(duration, decoded),
                ))
            };

            // A remembered URL may have expired: drop it and resolve once more
            // before falling back to a full download.
            let attempt = match open() {
                Ok(v) => Ok(v),
                Err(first) => {
                    net::forget_resolved(&dl_id);
                    open().map_err(|second| anyhow::anyhow!("{first:#}; retry: {second:#}"))
                }
            };

            // If the CDN refuses to stream (a negotiated URL that only answers
            // whole-file requests, a dropped connection), fall back once to the
            // proven full download instead of failing the play.
            let attempt = attempt.or_else(|stream_err| {
                report(0, 0, "downloading");
                net::download_audio(&cache, &dl_id, duration_hint, |done, total, stage| {
                    report(done, total, stage)
                })
                .map(|(path, duration)| {
                    // The downloader may have no duration from yt-dlp. Probe the
                    // file so plain lyrics still get estimated against it.
                    let decoded = std::fs::File::open(&path)
                        .ok()
                        .and_then(|f| rodio::Decoder::try_from(f).ok())
                        .and_then(|d| rodio::Source::total_duration(&d))
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0);
                    (
                        TrackSource::File(path),
                        resolved_duration(duration, decoded),
                    )
                })
                .map_err(|e| anyhow::anyhow!("{stream_err:#}; full download also failed: {e:#}"))
            });

            let ready = attempt.and_then(|(source, duration)| {
                let resume = resume.map(|(position, should_play)| {
                    if duration > 2.0 && position >= duration - 1.0 {
                        (0.0, should_play)
                    } else {
                        (position.max(0.0), should_play)
                    }
                });
                let mut request = request_for_track;
                request.resume = resume;
                Ok(ReadyTrack {
                    id,
                    title,
                    artist,
                    album,
                    duration,
                    source,
                    resume,
                    request,
                })
            });

            match ready {
                Ok(track) => {
                    let kind = match &track.source {
                        TrackSource::File(_) => "file",
                        TrackSource::Stream { .. } => "stream",
                    };
                    debug(format_args!(
                        "{}: audio ready as {kind} in {:?}",
                        track.id,
                        dispatch_started.elapsed()
                    ));
                    let lyric_duration = track.duration;
                    let tid = track.id.clone();
                    let _ = tx.send(Msg::Track(Box::new(track)));
                    ctx2.request_repaint();

                    // Artwork and lyrics fill in on their own threads once the
                    // audio message is already on its way to the UI.
                    std::thread::scope(|scope| {
                        let art_tx = tx.clone();
                        let art_ctx = ctx2.clone();
                        let art_id = tid.clone();
                        scope.spawn(move || {
                            if let Some(bytes) = net::fetch_art(&art_id) {
                                let _ = art_tx.send(Msg::Art { id: art_id, bytes });
                                art_ctx.request_repaint();
                            }
                        });

                        let lyr_tx = tx.clone();
                        let lyr_ctx = ctx2.clone();
                        let lyr_id = tid.clone();
                        scope.spawn(move || {
                            let lyrics =
                                net::fetch_lyrics(&lyr_id, &lyr_title, &lyr_artist, lyric_duration);
                            let _ = lyr_tx.send(Msg::Lyrics { id: lyr_id, lyrics });
                            lyr_ctx.request_repaint();
                        });
                    });
                }
                Err(e) => {
                    let _ = tx.send(Msg::PlayError(format!("{e:#}")));
                    ctx2.request_repaint();
                }
            }
        });
    }

    fn next_video(&self) -> Option<Video> {
        if self.search.results.is_empty() {
            return None;
        }
        let current = self.track.as_ref().map(|t| t.id.as_str());
        if self.shuffle && self.search.results.len() > 1 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as usize)
                .unwrap_or(0);
            let len = self.search.results.len();
            let mut i = nanos % len;
            if Some(self.search.results[i].id.as_str()) == current {
                i = (i + 1) % len;
            }
            return Some(self.search.results[i].clone());
        }
        match current {
            Some(idx) => self
                .search
                .results
                .iter()
                .position(|v| v.id == idx)
                .map(|i| (i + 1) % self.search.results.len())
                .map(|i| self.search.results[i].clone()),
            None => Some(self.search.results[0].clone()),
        }
    }

    fn previous_track(&mut self, ctx: &egui::Context, _now: f64) {
        if let Some(prev) = self.history.pop() {
            self.play_saved(prev, None, ctx);
        } else if self.audio.is_loaded() {
            self.seek_to(0.0, ctx);
        }
    }

    fn toggle_play(&mut self, ctx: &egui::Context, now: f64) {
        if self.track.is_none() {
            self.toast("Choose a song to play.", now);
            self.open_library();
            return;
        }
        if self.audio.is_loaded() {
            if let Some(pending) = self.resume_seek.as_mut() {
                // The source is paused only until the initial seek lands.
                // Toggle the intent without starting playback from offset zero.
                pending.should_play = !pending.should_play;
            } else if self.audio.is_paused() {
                let base = self.confirmed_position();
                self.audio.play();
                self.clock_base = base;
                self.clock_started = Some(std::time::Instant::now());
            } else {
                let base = self.confirmed_position();
                self.audio.pause();
                self.clock_base = base;
                self.clock_started = None;
            }
            self.save_last();
        } else if self.loading.is_none() {
            // The track is known but the audio file was not loaded yet (for
            // example a restored session whose cache was evicted). Fetch it.
            if let Some(track) = self.track.clone() {
                self.play_saved(track.saved(), Some((0.0, true)), ctx);
            }
        }
    }

    fn open_library(&mut self) {
        self.drag_preview = None;
        self.view = View::Library;
    }

    fn open_settings(&mut self) {
        // Never expose the saved key in the UI.
        self.key_input.clear();
        self.settings_open = true;
        self.settings_just_opened = true;
    }

    fn seek_to(&mut self, target: f64, ctx: &egui::Context) {
        // Rodio silently no-ops a seek on a player whose source already ended;
        // accepting it would save a position playback never reached.
        if !self.audio.is_loaded() || !self.audio.has_source() {
            return;
        }
        let target = target.max(0.0);
        // Only one backend seek may be in flight: rodio keeps a single pending
        // seek slot, so two quick requests could otherwise apply out of order.
        // A newer request replaces any queued one.
        if self.seek_pending {
            self.queued_seek = Some(target);
            return;
        }
        self.dispatch_seek(target, ctx);
    }

    /// Invalidate a seek on the current player. Bumping the generation makes a
    /// late result ignorable; signalling the cancel flag also releases a worker
    /// that rodio left blocked in `try_seek` when the source ended or the
    /// player was replaced.
    fn invalidate_seek(&mut self) {
        self.seek_cancel.store(true, Ordering::SeqCst);
        self.playback_generation = self.playback_generation.wrapping_add(1);
    }

    fn dispatch_seek(&mut self, target: f64, ctx: &egui::Context) {
        let Some(player) = self.audio.player_handle() else {
            return;
        };
        // Capture the position before clearing the failed-target marker: if a
        // previous seek failed, rodio may still report its target, and the
        // fallback must not be that value.
        self.seek_hint = target;
        self.active_seek_target = Some(target);
        self.seek_fallback = self.confirmed_position();
        self.seek_failed_target = None;
        self.seek_pending = true;
        self.lyrics_manual_until = 0.0;
        let generation = self.playback_generation;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        // One cancel flag per seek. Replacing or stopping the player retires
        // this request before its deadline without touching the blocked API.
        let cancel = Arc::new(AtomicBool::new(false));
        self.seek_cancel = cancel.clone();
        std::thread::spawn(move || {
            let (result_tx, result_rx) = channel::<Msg>();

            // Rodio keeps a single pending seek order and blocks in `try_seek`
            // until the audio thread consumes it. If the source ends first, no
            // periodic access runs to consume it and `try_seek` never returns.
            // Run it on a worker whose result is only delivered by the
            // coordinator below; a late result from a retired request goes to
            // a closed channel and is discarded.
            let coordinator_player = player.clone();
            let worker_tx = result_tx.clone();
            std::thread::spawn(move || {
                let msg = match crate::audio::seek_player(&player, target) {
                    Ok(()) if player.len() == 0 => {
                        // The source ended while the seek was in flight. Rodio
                        // no-ops seeks on an empty player, so do not publish a
                        // target that playback never actually reached.
                        Msg::SeekError {
                            generation,
                            target,
                            message: "track ended before the seek completed".to_owned(),
                            retire: false,
                        }
                    }
                    Ok(()) => Msg::SeekDone {
                        generation,
                        position: target,
                    },
                    Err(e) => Msg::SeekError {
                        generation,
                        target,
                        message: format!("{e:#}"),
                        retire: false,
                    },
                };
                let _ = worker_tx.send(msg);
            });
            drop(result_tx);

            // Enforce the deadline here, outside the blocked backend call.
            // Calling `try_seek` from this thread would wait on the same mutex
            // the audio thread holds while the source is stalled, and rodio
            // reports `Ok` when a replacement closes the feedback channel —
            // neither is a confirmation that the target was reached.
            let started = std::time::Instant::now();
            let mut cancelled = false;
            let mut timed_out_reported = false;
            let msg = loop {
                match result_rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(msg) => break Some(msg),
                    Err(RecvTimeoutError::Disconnected) => break None,
                    Err(RecvTimeoutError::Timeout) => {
                        let ended = coordinator_player.len() == 0;
                        cancelled = cancelled || cancel.load(Ordering::SeqCst);
                        if ended {
                            // Rodio will never consume the worker's pending
                            // order now that its source is gone. Installing a
                            // replacement on this *ended* player returns
                            // immediately and drops the old order, closing the
                            // feedback channel so the worker is released.
                            let _ = coordinator_player
                                .try_seek(std::time::Duration::from_secs_f64(target.max(0.0)));
                            if cancelled || timed_out_reported {
                                break None;
                            }
                            break Some(Msg::SeekError {
                                generation,
                                target,
                                message: "track ended before the seek completed".to_owned(),
                                retire: true,
                            });
                        }
                        if cancelled || timed_out_reported {
                            // The seek was superseded or already timed out, but
                            // the old player may still be live. Keep cleanup
                            // active until the worker returns or the player
                            // becomes empty; do not issue a replacement seek on
                            // a live player.
                            continue;
                        }
                        if started.elapsed() >= SEEK_WATCHDOG_TIMEOUT {
                            // A still-live player may apply its pending order when
                            // bytes arrive. Report the timeout once so the UI can
                            // retire the player, then keep cleanup active until the
                            // worker returns or the player becomes empty.
                            timed_out_reported = true;
                            let _ = tx.send(Msg::SeekError {
                                generation,
                                target,
                                message: "seek timed out".to_owned(),
                                retire: true,
                            });
                            ctx.request_repaint();
                            continue;
                        }
                    }
                }
            };
            if let Some(msg) = msg {
                let _ = tx.send(msg);
            }
            ctx.request_repaint();
        });
    }

    fn confirmed_position(&self) -> f64 {
        let pos = self.audio.position();
        let wall = match self.clock_started {
            Some(at) => self.clock_base + at.elapsed().as_secs_f64(),
            None => self.clock_base,
        };
        // Rodio writes the requested target into its position even when the
        // seek fails; don't trust a reading that is still sitting on it.
        if let Some(target) = self.seek_failed_target {
            if (pos - target).abs() <= 1.0 {
                return wall;
            }
        }
        // Trust backend position when it reports progress; fall back to wall clock
        // only when backend stays at 0 (some streaming sources report no position).
        if pos > 0.05 {
            pos
        } else {
            wall
        }
    }

    fn position(&self) -> f64 {
        if let Some(preview) = self.drag_preview {
            return preview;
        }
        let effective = self.confirmed_position();
        // During an active seek, show the requested target (including backward seeks).
        // For restore hints (not pending), only use hint while backend is behind.
        if self.seek_pending {
            return self.seek_hint;
        }
        if self.seek_hint > effective + 0.5 {
            self.seek_hint
        } else {
            effective
        }
    }

    fn duration(&self) -> f64 {
        match &self.track {
            Some(track) => self.audio.duration.max(track.duration),
            None => 0.0,
        }
    }

    fn playing(&self) -> bool {
        self.audio.is_loaded() && !self.audio.is_paused()
    }

    /// The state a play/pause control should show. During a restore the backend
    /// is paused only until the initial seek lands, and activating the control
    /// toggles the saved intent rather than the backend — so the icon, tooltip,
    /// and accessible label must follow that intent. The clock and periodic
    /// saves keep using `playing()`, the real backend state.
    fn wants_play(&self) -> bool {
        self.resume_seek
            .as_ref()
            .map(|r| r.should_play)
            .unwrap_or_else(|| self.playing())
    }

    /// The position to use when a track ends mid-seek. Rodio can report the
    /// requested target before the coordinator confirms or rejects the seek;
    /// an interruption retry or a stopped session must keep the pre-seek
    /// position instead. Once the seek is settled, use the confirmed position.
    fn end_position(&self) -> f64 {
        if self.seek_pending {
            self.seek_fallback
        } else {
            self.confirmed_position()
        }
    }

    /// Write the current track and position into the config. Called on track
    /// changes, play/pause, and every few seconds while playing.
    fn save_last(&mut self) {
        // A restoration that has not confirmed its initial seek must not
        // replace the saved session with a paused, pre-seek placeholder.
        if self.restore_in_flight {
            return;
        }
        let Some(track) = &self.track else {
            return;
        };
        let position = if self.seek_pending {
            // A seek still in flight may fail and leave the target in the
            // backend; save the position playing before it instead.
            self.seek_fallback
        } else {
            // `position()` includes the live drag preview. A periodic save or
            // exit while the pointer is held must not persist a target the
            // user has not committed.
            self.confirmed_position()
        };
        let playing = self.audio.is_loaded() && !self.audio.is_paused();
        self.cfg.last = Some(PlaybackState {
            track: track.saved(),
            position,
            playing,
        });
        let _ = self.cfg.save();
    }

    fn maybe_save_last(&mut self, now: f64) {
        if self.track.is_some() && self.playing() && now - self.last_persist > 4.0 {
            self.last_persist = now;
            self.save_last();
        }
    }

    // -----------------------------------------------------------------------
    // Background
    // -----------------------------------------------------------------------

    fn paint_backdrop(&self, ctx: &egui::Context, screen: Rect) {
        let p = ctx.layer_painter(egui::LayerId::background());
        p.rect_filled(screen, CornerRadius::ZERO, theme::BG);

        let tex = self.backdrop_tex.as_ref();
        if let Some(tex) = tex {
            // The Figma backdrop is 1900×1300 over a 1440×900 frame: overscan.
            let side = screen.width().max(screen.height()) * 1.32;
            let rect = Rect::from_center_size(screen.center(), Vec2::splat(side));
            p.image(
                tex.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }

        // Backdrop / shade: black 52% at the top to 68% at the bottom. A light
        // cover under the old 18–42% shade dropped small white text to about
        // 2:1, so the stage is scrimmed enough for AA contrast while the
        // blurred artwork still shows through.
        theme::vgrad(&p, screen, black(0.52), black(0.68));
        // Extra calm at the very top so the window controls read cleanly.
        let top = Rect::from_min_size(
            screen.min,
            Vec2::new(screen.width(), screen.height() * 0.16),
        );
        theme::vgrad(&p, top, black(0.30), black(0.0));
    }

    // -----------------------------------------------------------------------
    // Window chrome
    // -----------------------------------------------------------------------

    fn chrome(&mut self, ui: &mut Ui, ctx: &egui::Context, c: Canvas) {
        // Drag strip across the top, clear of the traffic lights.
        let strip = Rect::from_min_max(c.p(96.0, 0.0), c.p(1440.0, 36.0));
        let drag = ui.interact(strip, Id::unique("window-drag"), Sense::click_and_drag());
        if drag.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if drag.double_clicked() {
            let maxed = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maxed));
        }

        let dots = [
            (
                26.0f32,
                theme::TRAFFIC_RED,
                "close",
                "Close window",
                Icon::Close,
            ),
            (
                46.0,
                theme::TRAFFIC_YELLOW,
                "min",
                "Minimise",
                Icon::Minimize,
            ),
            (
                66.0,
                theme::TRAFFIC_GREEN,
                "max",
                "Maximise",
                Icon::Maximize,
            ),
        ];
        for (x, color, id, label, glyph) in dots {
            let center = c.p(x, 24.0);
            let hit = Rect::from_center_size(center, Vec2::splat(c.f(26.0)));
            let resp = ui
                .interact(hit, Id::unique(("traffic", id)), Sense::click())
                .on_hover_text(label);
            resp.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label)
            });
            let radius = c.f(if resp.hovered() { 6.5 } else { 6.0 });
            ui.painter().circle_filled(center, radius, color);
            if resp.has_focus() {
                theme::focus_ring(ui.painter(), hit, hit.width() * 0.5);
            }
            if resp.hovered() {
                theme::icon(
                    ui.painter(),
                    Rect::from_center_size(center, Vec2::splat(c.f(14.0))),
                    glyph,
                    black(0.55),
                    3.0,
                );
            }
            if resp.clicked() {
                match id {
                    "close" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                    "min" => ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true)),
                    _ => {
                        let maxed = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maxed));
                    }
                }
            }
        }

        // Resize grip in the bottom-right corner.
        let grip = Rect::from_min_max(c.p(1418.0, 878.0), c.p(1436.0, 896.0));
        let g = ui
            .interact(grip, Id::unique("resize-grip"), Sense::drag())
            .on_hover_text("Resize window — drag or use the arrow keys");
        g.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Resize window"));
        if g.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeNwSe);
        }
        if g.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(
                egui::viewport::ResizeDirection::SouthEast,
            ));
        }
        if g.has_focus() {
            // Arrow keys resize the window instead of moving focus away; Tab
            // still leaves the grip.
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    g.id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        ..Default::default()
                    },
                )
            });
            let delta = ui.input(|i| {
                let mut delta = Vec2::ZERO;
                if i.key_pressed(egui::Key::ArrowRight) {
                    delta.x += 32.0;
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    delta.x -= 32.0;
                }
                if i.key_pressed(egui::Key::ArrowDown) {
                    delta.y += 32.0;
                }
                if i.key_pressed(egui::Key::ArrowUp) {
                    delta.y -= 32.0;
                }
                delta
            });
            if delta != Vec2::ZERO {
                // The filter above only takes effect from the next frame, so
                // cancel navigation now or the same arrow also moves focus.
                ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
                let size = ctx.content_rect().size() + delta;
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                    size.max(Vec2::new(MIN_WINDOW_SIZE[0], MIN_WINDOW_SIZE[1])),
                ));
            }
        }
        let gp = ui.painter();
        if g.has_focus() {
            theme::focus_ring(gp, grip, c.f(4.0));
        }
        for i in 0..3 {
            let off = c.f(4.0 + i as f32 * 4.0);
            theme::line(
                gp,
                Pos2::new(grip.right() - off, grip.bottom()),
                Pos2::new(grip.right(), grip.bottom() - off),
                white(0.22),
                c.f(1.0).max(1.0),
            );
        }
    }

    // -----------------------------------------------------------------------
    // Now Playing (the Figma frame)
    // -----------------------------------------------------------------------

    fn player_view(&mut self, ui: &mut Ui, ctx: &egui::Context, c: Canvas, now: f64) {
        // Dismiss the player, back to the library.
        let close = c.r(36.0, 64.0, 36.0, 36.0);
        if theme::glass_button(
            ui,
            close,
            Icon::Close,
            "Back to library",
            c.f(24.0),
            0.16,
            0.26,
            false,
            "dismiss",
        )
        .clicked()
        {
            self.open_library();
        }

        self.cover(ui, c);
        self.track_info(ui, ctx, c, now);
        self.progress(ui, c);
        self.transport(ui, ctx, c, now);
        self.volume(ui, c);
        self.lyrics_panel(ui, ctx, c, now);
        self.lyrics_toggle(ui, c, now);
    }

    fn cover_rect(&self, c: Canvas, x: f32, y: f32, size: f32) -> Rect {
        c.r(x, y, size, size)
    }

    fn paint_cover(&self, ui: &mut Ui, rect: Rect, radius: f32) {
        if let Some(tex) = self.art_tex.as_ref() {
            egui::Image::new(egui::load::SizedTexture::new(tex.id(), rect.size()))
                .corner_radius(CornerRadius::same(radius as u8))
                .paint_at(ui, rect);
        } else {
            brand_panel(ui.painter(), rect);
            if let Some(mark) = &self.mark_tex {
                let m = Rect::from_center_size(rect.center(), Vec2::splat(rect.width() * 0.42));
                egui::Image::new(egui::load::SizedTexture::new(mark.id(), m.size()))
                    .paint_at(ui, m);
            }
        }
    }

    fn cover(&mut self, ui: &mut Ui, c: Canvas) {
        let art = self.cover_rect(c, 160.0, 112.0, 440.0);
        let radius = c.f(16.0);
        theme::drop_shadow(ui.painter(), art, radius, c.f(56.0), c.f(24.0), 0.55);
        self.paint_cover(ui, art, radius);
        theme::outline(ui.painter(), art, radius, white(0.10), c.f(1.0).max(1.0));

        if self.loading.is_some() {
            let p = ui.painter();
            p.rect_filled(art, CornerRadius::same(radius as u8), black(0.55));

            let t = ui.input(|i| i.time) as f32;
            let spinner = art.center() - Vec2::new(0.0, c.f(32.0));
            for i in 0..8 {
                let a = t * 2.6 + i as f32 * std::f32::consts::TAU / 8.0;
                let alpha = 0.10 + 0.80 * (i as f32 / 8.0);
                p.circle_filled(
                    spinner + Vec2::new(a.cos(), a.sin()) * c.f(17.0),
                    c.f(2.4).max(1.0),
                    white(alpha),
                );
            }

            let status = if self.loading_status.is_empty() {
                "Fetching audio…".to_owned()
            } else {
                self.loading_status.clone()
            };
            p.text(
                art.center() + Vec2::new(0.0, c.f(8.0)),
                Align2::CENTER_CENTER,
                status,
                theme::font(c.f(15.0), Weight::Medium),
                theme::WHITE,
            );
        }
    }

    fn track_info(&mut self, ui: &mut Ui, _ctx: &egui::Context, c: Canvas, now: f64) {
        let p = ui.painter().clone();
        let title_x = 160.0;
        let title_y = 576.0;
        let max_w = 350.0;

        let (title, artist) = match &self.track {
            Some(track) => {
                let artist = if track.album.trim().is_empty() {
                    track.artist.clone()
                } else {
                    format!("{} — {}", track.artist, track.album)
                };
                (track.title.clone(), artist)
            }
            None => (
                "Nothing playing".to_owned(),
                "Search to choose a song".to_owned(),
            ),
        };
        let idle = self.track.is_none();

        let title_font = theme::font(c.f(22.0), Weight::Semi);
        p.text(
            c.p(title_x, title_y),
            Align2::LEFT_TOP,
            theme::truncate(&p, &title, title_font.clone(), c.f(max_w)),
            title_font,
            if idle { white(0.70) } else { theme::WHITE },
        );

        let artist_font = theme::font(c.f(20.0), Weight::Regular);
        p.text(
            c.p(title_x, 605.0),
            Align2::LEFT_TOP,
            theme::truncate(&p, &artist, artist_font.clone(), c.f(max_w)),
            artist_font,
            white(if idle { 0.62 } else { 0.72 }),
        );

        // Favourite — reflects the persisted list for the current track.
        if let Some(track) = self.track.clone() {
            let liked = self.cfg.is_favorite(&track.id);
            let fav = c.r(522.0, 586.0, 34.0, 34.0);
            let like_icon = if liked { Icon::StarFilled } else { Icon::Star };
            if theme::glass_button(
                ui,
                fav,
                like_icon,
                if liked {
                    "Remove from favourites"
                } else {
                    "Add to favourites"
                },
                c.f(19.0),
                0.20,
                0.30,
                liked,
                "favorite",
            )
            .clicked()
            {
                let saved = track.saved();
                let liked = self.cfg.toggle_favorite(&saved);
                let _ = self.cfg.save();
                self.toast(
                    if liked {
                        "Added to favourites."
                    } else {
                        "Removed from favourites."
                    },
                    now,
                );
            }
        }
    }

    fn progress(&mut self, ui: &mut Ui, c: Canvas) {
        let ctx = ui.ctx().clone();
        let p = ui.painter().clone();
        let duration = self.duration();
        let pos = self.position().clamp(0.0, duration.max(0.0));
        let ratio = if duration > 0.0 {
            (pos / duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };

        let bar = c.r(160.0, 653.0, 440.0, 6.0);
        let round = CornerRadius::same(c.f(3.0).max(1.0) as u8);
        p.rect_filled(bar, round, white(0.28));
        p.rect_filled(
            Rect::from_min_size(bar.min, Vec2::new(bar.width() * ratio, bar.height())),
            round,
            white(0.92),
        );

        let knob = Pos2::new(bar.left() + bar.width() * ratio, bar.center().y);
        p.circle_filled(knob + Vec2::new(0.0, c.f(1.0)), c.f(6.0), black(0.30));
        p.circle_filled(knob, c.f(6.0), theme::WHITE);

        let hit = Rect::from_min_max(
            Pos2::new(bar.left(), bar.top() - c.f(10.0)),
            Pos2::new(bar.right(), bar.bottom() + c.f(10.0)),
        );
        let resp = ui
            .interact(hit, Id::unique("seek"), Sense::click_and_drag())
            .on_hover_text("Seek");
        resp.widget_info(|| {
            egui::WidgetInfo::slider(true, (ratio as f64) * 100.0, "Playback position")
        });
        if resp.has_focus() {
            theme::focus_ring(&p, hit, c.f(6.0));
            let step = ui.input(|i| {
                let mut d = 0.0;
                if i.key_pressed(egui::Key::ArrowRight) {
                    d += 5.0;
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    d -= 5.0;
                }
                d
            });
            if step != 0.0 && duration > 0.0 && self.audio.is_loaded() {
                let confirmed = self.confirmed_position();
                let active = self
                    .active_seek_target
                    .filter(|t| self.seek_pending || (confirmed - *t).abs() <= 1.0);
                let base = self.queued_seek.or(active).unwrap_or(confirmed);
                let target = (base + step).clamp(0.0, duration);
                self.seek_to(target, &ctx);
            }
        }
        if let Some(pointer) = resp.interact_pointer_pos() {
            if resp.dragged() {
                let r = ((pointer.x - bar.left()) / bar.width()).clamp(0.0, 1.0);
                if self.audio.is_loaded() {
                    let target = r as f64 * duration;
                    // Preview only; actual seek happens on release. Keep it
                    // separate so a backward drag shows immediately and is never
                    // persisted as playback position.
                    self.drag_preview = Some(target);
                    self.lyrics_manual_until = 0.0;
                }
            } else if resp.clicked() && !resp.dragged() {
                let r = ((pointer.x - bar.left()) / bar.width()).clamp(0.0, 1.0);
                if self.audio.is_loaded() {
                    let target = r as f64 * duration;
                    self.drag_preview = None;
                    self.seek_to(target, &ctx);
                }
            }
        }
        if resp.drag_stopped() && self.audio.is_loaded() && duration > 0.0 {
            let target = resp
                .interact_pointer_pos()
                .map(|p| ((p.x - bar.left()) / bar.width()).clamp(0.0, 1.0) as f64 * duration)
                .or(self.drag_preview)
                .unwrap_or_else(|| self.seek_hint.clamp(0.0, duration));
            self.drag_preview = None;
            self.seek_hint = target;
            self.seek_to(target, &ctx);
        }

        p.text(
            c.p(160.0, 669.0),
            Align2::LEFT_TOP,
            fmt_time(pos),
            theme::font(c.f(13.0), Weight::Medium),
            white(0.72),
        );
        p.text(
            c.p(600.0, 669.0),
            Align2::RIGHT_TOP,
            format!("-{}", fmt_time((duration - pos).max(0.0))),
            theme::font(c.f(13.0), Weight::Medium),
            white(0.72),
        );
    }

    fn transport(&mut self, ui: &mut Ui, ctx: &egui::Context, c: Canvas, now: f64) {
        let p = ui.painter().clone();

        let shuffle_c = c.center(183.0, 733.0);
        if self.transport_button(
            ui,
            shuffle_c,
            Icon::Shuffle,
            "Shuffle",
            c.f(24.0),
            self.shuffle,
            "shuffle",
        ) {
            self.shuffle = !self.shuffle;
        }

        let prev_c = c.center(275.0, 733.0);
        if self.transport_button(
            ui,
            prev_c,
            Icon::Next,
            "Previous track",
            c.f(42.0),
            false,
            "prev",
        ) {
            self.previous_track(ctx, now);
        }

        let play_c = c.center(380.0, 733.0);
        let play_hit = Rect::from_center_size(play_c, Vec2::splat(c.f(58.0)));
        let play_resp = ui
            .interact(play_hit, Id::unique("play"), Sense::click())
            .on_hover_text(if self.wants_play() { "Pause" } else { "Play" });
        play_resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Button,
                true,
                if self.wants_play() { "Pause" } else { "Play" },
            )
        });
        if play_resp.hovered() {
            ui.painter().circle_filled(play_c, c.f(29.0), white(0.12));
        }
        if play_resp.has_focus() {
            theme::focus_ring(ui.painter(), play_hit, play_hit.width() * 0.5);
        }
        theme::icon(
            &p,
            Rect::from_center_size(play_c, Vec2::splat(c.f(48.0))),
            if self.wants_play() {
                Icon::Pause
            } else {
                Icon::Play
            },
            theme::WHITE,
            2.4,
        );
        if play_resp.clicked() {
            self.toggle_play(ctx, now);
        }

        let next_c = c.center(485.0, 733.0);
        if self.transport_button(
            ui,
            next_c,
            Icon::Prev,
            "Next track",
            c.f(42.0),
            false,
            "next",
        ) {
            if let Some(v) = self.next_video() {
                self.start_play(v, ctx);
            } else {
                self.toast("Search for songs to build a queue.", now);
                self.open_library();
            }
        }

        let repeat_c = c.center(577.0, 733.0);
        if self.transport_button(
            ui,
            repeat_c,
            Icon::Repeat,
            "Repeat",
            c.f(24.0),
            self.repeat,
            "repeat",
        ) {
            self.repeat = !self.repeat;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn transport_button(
        &self,
        ui: &mut Ui,
        center: Pos2,
        kind: Icon,
        label: &str,
        size: f32,
        active: bool,
        id: &'static str,
    ) -> bool {
        let hit = Rect::from_center_size(center, Vec2::splat(size.max(40.0)));
        let resp = ui
            .interact(hit, Id::unique(("transport", id)), Sense::click())
            .on_hover_text(label);
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, active, label));
        // Active transport controls get the same visible fill as glass_button,
        // so shuffle and repeat are readable without hovering.
        let fill = if active {
            0.28
        } else if resp.hovered() {
            0.10
        } else {
            0.0
        };
        if fill > 0.0 {
            ui.painter().circle_filled(center, size * 0.62, white(fill));
        }
        if resp.has_focus() {
            theme::focus_ring(ui.painter(), hit, hit.width() * 0.5);
        }
        let color = if active { theme::WHITE } else { white(0.92) };
        theme::icon(
            ui.painter(),
            Rect::from_center_size(center, Vec2::splat(size)),
            kind,
            color,
            2.0,
        );
        resp.clicked()
    }

    fn volume(&mut self, ui: &mut Ui, c: Canvas) {
        let p = ui.painter().clone();
        theme::icon(
            &p,
            Rect::from_center_size(c.p(168.0, 791.0), Vec2::splat(c.f(16.0))),
            Icon::VolumeLow,
            white(0.85),
            1.6,
        );
        theme::icon(
            &p,
            Rect::from_center_size(c.p(586.0, 791.0), Vec2::splat(c.f(20.0))),
            Icon::VolumeHigh,
            white(0.85),
            1.6,
        );

        let bar = c.r(188.0, 788.0, 376.0, 6.0);
        let round = CornerRadius::same(c.f(3.0).max(1.0) as u8);
        p.rect_filled(bar, round, white(0.28));
        let v = self.cfg.volume.clamp(0.0, 1.0);
        p.rect_filled(
            Rect::from_min_size(bar.min, Vec2::new(bar.width() * v, bar.height())),
            round,
            white(0.92),
        );
        let knob = Pos2::new(bar.left() + bar.width() * v, bar.center().y);
        p.circle_filled(knob + Vec2::new(0.0, c.f(1.0)), c.f(6.0), black(0.30));
        p.circle_filled(knob, c.f(6.0), theme::WHITE);

        let hit = Rect::from_min_max(
            Pos2::new(bar.left(), bar.top() - c.f(10.0)),
            Pos2::new(bar.right(), bar.bottom() + c.f(10.0)),
        );
        let resp = ui
            .interact(hit, Id::unique("volume"), Sense::click_and_drag())
            .on_hover_text("Volume");
        resp.widget_info(|| egui::WidgetInfo::slider(true, (v as f64) * 100.0, "Volume"));
        if resp.has_focus() {
            theme::focus_ring(&p, hit, c.f(6.0));
            let step = ui.input(|i| {
                let mut d = 0.0;
                if i.key_pressed(egui::Key::ArrowRight) {
                    d += 0.05;
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    d -= 0.05;
                }
                d
            });
            if step != 0.0 {
                let nv = (self.cfg.volume + step).clamp(0.0, 1.0);
                self.cfg.volume = nv;
                self.audio.set_volume(nv);
                let _ = self.cfg.save();
            }
        }
        if let Some(pointer) = resp.interact_pointer_pos() {
            if resp.clicked() || resp.dragged() {
                let nv = ((pointer.x - bar.left()) / bar.width()).clamp(0.0, 1.0);
                self.cfg.volume = nv;
                self.audio.set_volume(nv);
            }
        }
        if resp.drag_stopped() || resp.clicked() {
            let _ = self.cfg.save();
        }
    }

    fn active_line(&self, pos: f64) -> Option<usize> {
        if self.lyrics.lines.is_empty() || !self.lyrics.synced {
            return None;
        }
        self.lyrics
            .lines
            .iter()
            .rposition(|l| l.at.unwrap_or(0.0) <= pos + 0.12)
    }

    fn lyrics_panel(&mut self, ui: &mut Ui, _ctx: &egui::Context, c: Canvas, now: f64) {
        if !self.lyrics_visible {
            return;
        }
        let panel = c.r(720.0, 192.0, 620.0, 516.0);
        if self.lyrics.lines.is_empty() {
            let p = ui.painter();
            if self.lyrics_pending {
                let dots = ".".repeat((now * 2.0) as usize % 4);
                p.text(
                    panel.center(),
                    Align2::CENTER_CENTER,
                    format!("Looking up lyrics{dots}"),
                    theme::font(c.f(20.0), Weight::Medium),
                    white(0.62),
                );
                return;
            }
            p.text(
                panel.center() - Vec2::new(0.0, c.f(12.0)),
                Align2::CENTER_CENTER,
                "No lyrics found",
                theme::font(c.f(26.0), Weight::Semi),
                white(0.72),
            );
            p.text(
                panel.center() + Vec2::new(0.0, c.f(22.0)),
                Align2::CENTER_CENTER,
                if self.track.is_some() {
                    "No lyrics to show for this track."
                } else {
                    "Search a song and Suisho will look it up on LRCLIB."
                },
                theme::font(c.f(15.0), Weight::Regular),
                white(0.60),
            );
            return;
        }

        let pos = self.position();
        let active = self.active_line(pos);
        let target = active.map(|i| i as f32).unwrap_or(self.lyrics_offset);
        let max_index = self.lyrics.lines.len().saturating_sub(1) as f32;

        if now > self.lyrics_manual_until {
            let d = target - self.lyrics_offset;
            self.lyrics_offset += d * 0.14;
            if d.abs() < 0.002 {
                self.lyrics_offset = target;
            }
        }
        self.lyrics_offset = self.lyrics_offset.clamp(-0.5, max_index + 0.5);

        // Manual scroll over the lyrics.
        let resp = ui.interact(panel, Id::unique("lyrics-scroll"), Sense::hover());
        if resp.hovered() {
            let delta = ui.input(|i| i.smooth_scroll_delta.y);
            if delta.abs() > 0.1 {
                self.lyrics_offset = (self.lyrics_offset - delta * 0.02).clamp(0.0, max_index);
                self.lyrics_manual_until = now + 4.0;
            }
        }

        let pitch = c.f(78.0);
        let center_y = panel.center().y;
        let p = ui.painter().clone();
        let base = 38.0f32;
        let max_w = panel.width();
        let ls = c.f(-0.456);

        let first = (self.lyrics_offset.floor() as i32 - 4).max(0);
        let last = (self.lyrics_offset.ceil() as i32 + 4).min(max_index as i32);
        for i in first..=last {
            let line = &self.lyrics.lines[i as usize];
            if line.text.trim().is_empty() {
                continue;
            }
            let d = (i as f32 - self.lyrics_offset).abs();
            let (opacity, blur_units) = depth(d);
            let blur = c.f(blur_units);

            // Long lines shrink a little so the column stays inside 620 px.
            let mut size = c.f(base);
            let mut galley = lyric_galley(&p, &line.text, size, ls, f32::INFINITY);
            if galley.rect.width() > max_w && galley.rect.width() > 1.0 {
                size = (size * max_w / galley.rect.width()).max(c.f(20.0));
                galley = lyric_galley(&p, &line.text, size, ls, f32::INFINITY);
            }

            let y = center_y + (i as f32 - self.lyrics_offset) * pitch - galley.rect.height() * 0.5;
            let x = panel.left();
            draw_lyric_line(&p, Pos2::new(x, y), &galley, opacity, blur);
        }

        let _ = pos;
    }

    fn lyrics_toggle(&mut self, ui: &mut Ui, c: Canvas, _now: f64) {
        let rect = c.r(1360.0, 836.0, 40.0, 40.0);
        let resp = theme::glass_button(
            ui,
            rect,
            Icon::Lyrics,
            if self.lyrics_visible {
                "Hide lyrics"
            } else {
                "Show lyrics"
            },
            c.f(22.0),
            0.30,
            0.42,
            self.lyrics_visible,
            "lyrics-toggle",
        );
        if resp.clicked() {
            self.lyrics_visible = !self.lyrics_visible;
        }
    }

    // -----------------------------------------------------------------------
    // Library / search — the frame behind the player
    // -----------------------------------------------------------------------

    fn library_view(&mut self, ui: &mut Ui, ctx: &egui::Context, c: Canvas, now: f64) {
        self.library_header(ui, c);
        self.library_hero(ui, c);
        self.library_tabs(ui, c);
        self.library_search(ui, ctx, c);
        self.library_results(ui, ctx, c, now);
        self.library_player_card(ui, ctx, c, now);
    }

    fn library_header(&mut self, ui: &mut Ui, c: Canvas) {
        let p = ui.painter().clone();
        let mark = c.r(72.0, 48.0, 34.0, 34.0);
        if let Some(tex) = &self.mark_tex {
            egui::Image::new(egui::load::SizedTexture::new(tex.id(), mark.size()))
                .paint_at(ui, mark);
        }
        p.text(
            c.p(116.0, 51.0),
            Align2::LEFT_TOP,
            "Suisho",
            theme::font(c.f(24.0), Weight::Semi),
            theme::WHITE,
        );

        let settings = c.r(1328.0, 44.0, 40.0, 40.0);
        if theme::glass_button(
            ui,
            settings,
            Icon::Sliders,
            "Settings",
            c.f(22.0),
            0.10,
            0.20,
            false,
            "library-settings",
        )
        .clicked()
        {
            self.open_settings();
        }

        let key_ok = self.cfg.key().is_some();
        let label = if key_ok {
            "API key configured"
        } else {
            "Add API key"
        };
        let w = 176.0;
        let chip = c.r(1328.0 - 14.0 - w, 47.0, w, 34.0);
        let resp = ui
            .interact(chip, Id::unique("key-chip"), Sense::click())
            .on_hover_text(if key_ok {
                "YouTube Data API key configured — open settings"
            } else {
                "Add a YouTube Data API key to search"
            });
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
        if resp.has_focus() {
            theme::focus_ring(ui.painter(), chip, c.f(17.0));
        }
        ui.painter().rect_filled(
            chip,
            CornerRadius::same(c.f(17.0) as u8),
            white(if resp.hovered() { 0.12 } else { 0.07 }),
        );
        ui.painter().circle_filled(
            Pos2::new(chip.left() + c.f(16.0), chip.center().y),
            c.f(3.5),
            if key_ok {
                theme::TRAFFIC_GREEN
            } else {
                theme::TRAFFIC_YELLOW
            },
        );
        ui.painter().text(
            Pos2::new(chip.left() + c.f(28.0), chip.center().y),
            Align2::LEFT_CENTER,
            label,
            theme::font(c.f(13.0), Weight::Medium),
            white(0.82),
        );
        if resp.clicked() {
            self.open_settings();
        }
    }

    fn library_hero(&self, ui: &mut Ui, c: Canvas) {
        let p = ui.painter();
        p.text(
            c.p(74.0, 128.0),
            Align2::LEFT_TOP,
            "S U I S H O",
            theme::font(c.f(11.0), Weight::Semi),
            white(0.80),
        );

        let hero_font = theme::font(c.f(84.0), Weight::Bold);
        let galley = lyric_galley(p, "Music, clearly.", c.f(84.0), c.f(-2.4), f32::INFINITY);
        draw_lyric_line(
            p,
            Pos2::new(c.p(72.0, 148.0).x, c.p(72.0, 148.0).y),
            &galley,
            1.0,
            0.0,
        );
        let _ = hero_font;

        p.text(
            c.p(74.0, 258.0),
            Align2::LEFT_TOP,
            "Search YouTube, play instantly, and read every word.",
            theme::font(c.f(20.0), Weight::Regular),
            white(0.70),
        );
    }

    fn library_tabs(&mut self, ui: &mut Ui, c: Canvas) {
        let fav_count = self.cfg.favorites.len();
        let tabs = [
            (LibTab::Search, "Search".to_owned(), 96.0),
            (
                LibTab::Favorites,
                if fav_count > 0 {
                    format!("Favourites ({fav_count})")
                } else {
                    "Favourites".to_owned()
                },
                160.0,
            ),
        ];
        let mut x = 72.0;
        for (tab, label, width) in tabs {
            let rect = c.r(x, 284.0, width, 28.0);
            let selected = self.lib_tab == tab;
            let resp = ui.interact(rect, Id::unique(("lib-tab", x as i32)), Sense::click());
            resp.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::Button, true, selected, label.clone())
            });
            let bg = if selected {
                white(0.14)
            } else if resp.hovered() {
                white(0.09)
            } else {
                white(0.05)
            };
            ui.painter()
                .rect_filled(rect, CornerRadius::same(c.f(14.0) as u8), bg);
            if selected {
                theme::outline(
                    ui.painter(),
                    rect,
                    c.f(14.0),
                    white(0.18),
                    c.f(1.0).max(1.0),
                );
            }
            if resp.has_focus() {
                theme::focus_ring(ui.painter(), rect, c.f(14.0));
            }
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                label,
                theme::font(c.f(12.0), Weight::Medium),
                white(if selected { 0.92 } else { 0.68 }),
            );
            if resp.clicked() {
                self.lib_tab = tab;
            }
            x += width + 10.0;
        }
    }

    fn library_search(&mut self, ui: &mut Ui, ctx: &egui::Context, c: Canvas) {
        let rect = c.r(72.0, 318.0, 836.0, 58.0);
        let p = ui.painter().clone();
        p.rect_filled(rect, CornerRadius::same(c.f(29.0) as u8), white(0.07));
        theme::outline(&p, rect, c.f(29.0), white(0.12), c.f(1.0).max(1.0));
        theme::icon(
            &p,
            Rect::from_center_size(
                Pos2::new(rect.left() + c.f(30.0), rect.center().y),
                Vec2::splat(c.f(22.0)),
            ),
            Icon::Search,
            white(0.68),
            1.8,
        );

        let text_rect = Rect::from_min_max(
            Pos2::new(rect.left() + c.f(52.0), rect.center().y - c.f(15.0)),
            Pos2::new(rect.right() - c.f(24.0), rect.center().y + c.f(15.0)),
        );
        let resp = ui.put(
            text_rect,
            egui::TextEdit::singleline(&mut self.search.query)
                .id(Id::unique(SEARCH_ID))
                .hint_text(RichText::new("Search YouTube — song, artist, album").color(white(0.72)))
                .frame(egui::Frame::NONE)
                .text_color(theme::WHITE)
                .desired_width(text_rect.width())
                .font(theme::font(c.f(17.0), Weight::Regular)),
        );
        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            self.start_search(ctx);
        }
        if resp.changed() {
            // A new query has not run yet: don't keep the previous query's
            // “No results” copy on screen. Trimming means whitespace-only edits
            // still refer to the same search. Keep the completed query when it
            // still identifies the results currently shown.
            if self.search.completed.as_deref() != Some(self.search.query.trim())
                && self.search.results.is_empty()
            {
                self.search.completed = None;
            }
        }
        if resp.gained_focus() {
            self.search.error = None;
        }
        if resp.has_focus() {
            theme::focus_ring(&p, rect, c.f(29.0));
        }
    }

    fn library_results(&mut self, ui: &mut Ui, ctx: &egui::Context, c: Canvas, now: f64) {
        let list = c.r(72.0, 402.0, 836.0, 426.0);
        let p = ui.painter().clone();

        if self.lib_tab == LibTab::Favorites {
            self.favorites_results(ui, ctx, c, list, now);
            return;
        }

        if self.search.busy {
            let dots = ".".repeat((now * 2.0) as usize % 4);
            p.text(
                c.p(72.0, 404.0),
                Align2::LEFT_TOP,
                format!("Searching YouTube{dots}"),
                theme::font(c.f(16.0), Weight::Medium),
                white(0.66),
            );
            return;
        }

        if let Some(err) = self.search.error.clone().or_else(|| {
            if self.cfg.key().is_none() {
                Some("Add your YouTube Data API key to start searching.".to_owned())
            } else {
                None
            }
        }) {
            let has_key = self.cfg.key().is_some();
            let card = c.r(72.0, 402.0, 836.0, 108.0);
            p.rect_filled(card, CornerRadius::same(c.f(18.0) as u8), white(0.06));
            theme::outline(&p, card, c.f(18.0), white(0.10), c.f(1.0).max(1.0));
            // The detail line is cut to fit; hovering the card reveals the full
            // API or network error instead of losing it.
            ui.interact(card, Id::unique("search-error-detail"), Sense::hover())
                .on_hover_text(err.clone());
            p.text(
                c.p(96.0, 426.0),
                Align2::LEFT_TOP,
                if has_key {
                    "Search didn’t work"
                } else {
                    "YouTube needs an API key"
                },
                theme::font(c.f(17.0), Weight::Semi),
                theme::WHITE,
            );
            p.text(
                c.p(96.0, 452.0),
                Align2::LEFT_TOP,
                theme::truncate(
                    &p,
                    &err,
                    theme::font(c.f(13.0), Weight::Regular),
                    c.f(560.0),
                ),
                theme::font(c.f(13.0), Weight::Regular),
                white(0.78),
            );
            let btn = c.r(772.0, 436.0, 112.0, 40.0);
            let r = ui
                .interact(btn, Id::unique("key-cta"), Sense::click())
                .on_hover_text(if has_key {
                    "Search again"
                } else {
                    "Open settings"
                });
            r.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::Role::Button,
                    true,
                    if has_key { "Try again" } else { "Add key" },
                )
            });
            if r.has_focus() {
                theme::focus_ring(&p, btn, c.f(20.0));
            }
            p.rect_filled(
                btn,
                CornerRadius::same(c.f(20.0) as u8),
                white(if r.hovered() { 1.0 } else { 0.92 }),
            );
            p.text(
                btn.center(),
                Align2::CENTER_CENTER,
                if has_key { "Try again" } else { "Add key" },
                theme::font(c.f(13.0), Weight::Semi),
                black(0.9),
            );
            if r.clicked() {
                if has_key {
                    self.start_search(ctx);
                } else {
                    self.open_settings();
                }
            }
            return;
        }

        if self.search.results.is_empty() {
            let (line, hint) = match &self.search.completed {
                Some(query) => (
                    format!("No results for “{query}”."),
                    "Check the spelling or try a different search.".to_owned(),
                ),
                None if self.search.query.trim().is_empty() => {
                    ("Search for a song to begin.".to_owned(), String::new())
                }
                None => ("Press Enter to search.".to_owned(), String::new()),
            };
            let font = theme::font(c.f(15.0), Weight::Regular);
            p.text(
                c.p(72.0, 404.0),
                Align2::LEFT_TOP,
                theme::truncate(&p, &line, font.clone(), c.f(760.0)),
                font,
                white(0.80),
            );
            if !hint.is_empty() {
                p.text(
                    c.p(72.0, 430.0),
                    Align2::LEFT_TOP,
                    hint,
                    theme::font(c.f(13.0), Weight::Regular),
                    white(0.72),
                );
            }
            return;
        }

        let mut play: Option<Video> = None;
        ui.scope_builder(egui::UiBuilder::new().max_rect(list), |ui| {
            egui::ScrollArea::vertical()
                .id_salt("results")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let gap = 16.0;
                    let card_w = (list.width() - gap) * 0.5;
                    let card_h = c.f(96.0);
                    let rows = self.search.results.len().div_ceil(2);
                    for row in 0..rows {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for col in 0..2 {
                                let idx = row * 2 + col;
                                let Some(v) = self.search.results.get(idx).cloned() else {
                                    break;
                                };
                                if self.result_card(ui, &v, card_w, card_h, c) {
                                    play = Some(v);
                                }
                            }
                        });
                        ui.add_space(c.f(12.0));
                    }
                    ui.add_space(c.f(8.0));
                });
        });

        if let Some(v) = play {
            self.start_play(v, ctx);
        }
    }

    fn favorites_results(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        c: Canvas,
        list: Rect,
        now: f64,
    ) {
        if self.cfg.favorites.is_empty() {
            let p = ui.painter();
            p.text(
                c.p(72.0, 404.0),
                Align2::LEFT_TOP,
                "No favourites yet.",
                theme::font(c.f(16.0), Weight::Medium),
                white(0.72),
            );
            p.text(
                c.p(72.0, 430.0),
                Align2::LEFT_TOP,
                "Play a song and tap the star to keep it here.",
                theme::font(c.f(14.0), Weight::Regular),
                white(0.60),
            );
            return;
        }

        // Favourites get the same artwork as search results; queue any covers
        // that were never fetched while browsing.
        let mut queued = false;
        for track in &self.cfg.favorites {
            if !self.thumbs.contains_key(&track.id)
                && !self.thumb_pending.contains(&track.id)
                && !self.thumb_queue.contains(&track.id)
            {
                self.thumb_queue.push_back(track.id.clone());
                queued = true;
            }
        }
        if queued {
            self.pump_thumbs(ctx);
        }
        let favorites = self.cfg.favorites.clone();
        let mut play: Option<SavedTrack> = None;
        let mut remove: Option<SavedTrack> = None;

        ui.scope_builder(egui::UiBuilder::new().max_rect(list), |ui| {
            egui::ScrollArea::vertical()
                .id_salt("favorites")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let row_h = c.f(64.0);
                    for track in &favorites {
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(list.width(), row_h), Sense::click());
                        let resp =
                            resp.on_hover_text(format!("Play {} — {}", track.title, track.artist));
                        resp.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::Role::Button,
                                true,
                                format!("Play {}", track.title),
                            )
                        });
                        let hovered = resp.hovered();
                        let p = ui.painter();
                        p.rect_filled(
                            rect,
                            CornerRadius::same(c.f(16.0) as u8),
                            white(if hovered { 0.11 } else { 0.055 }),
                        );
                        theme::outline(
                            p,
                            rect,
                            c.f(16.0),
                            white(if hovered { 0.18 } else { 0.08 }),
                            c.f(1.0).max(1.0),
                        );
                        if resp.has_focus() {
                            theme::focus_ring(p, rect, c.f(16.0));
                        }

                        // The song's own artwork, exactly as in search results.
                        let tile = Rect::from_min_size(
                            Pos2::new(rect.left() + c.f(12.0), rect.top() + c.f(12.0)),
                            Vec2::splat(row_h - c.f(24.0)),
                        );
                        if let Some(tex) = self.thumbs.get(&track.id).and_then(|t| t.as_ref()) {
                            let uv = Rect::from_min_max(
                                Pos2::new(0.21875, 0.0),
                                Pos2::new(0.78125, 1.0),
                            );
                            egui::Image::new(egui::load::SizedTexture::new(tex.id(), tile.size()))
                                .uv(uv)
                                .corner_radius(CornerRadius::same(c.f(10.0) as u8))
                                .paint_at(ui, tile);
                        } else {
                            brand_panel(p, tile);
                            theme::icon(
                                p,
                                Rect::from_center_size(tile.center(), Vec2::splat(c.f(18.0))),
                                Icon::Play,
                                theme::WHITE,
                                2.0,
                            );
                        }
                        if hovered {
                            ui.painter()
                                .circle_filled(tile.center(), c.f(13.0), black(0.42));
                            theme::icon(
                                ui.painter(),
                                Rect::from_center_size(tile.center(), Vec2::splat(c.f(14.0))),
                                Icon::Play,
                                theme::WHITE,
                                2.4,
                            );
                        }

                        let text_x = tile.right() + c.f(14.0);
                        let text_w = rect.right() - text_x - c.f(118.0);
                        let title_font = theme::font(c.f(15.0), Weight::Medium);
                        p.text(
                            Pos2::new(text_x, rect.top() + c.f(13.0)),
                            Align2::LEFT_TOP,
                            theme::truncate(p, &track.title, title_font.clone(), text_w),
                            title_font,
                            theme::WHITE,
                        );
                        p.text(
                            Pos2::new(text_x, rect.top() + c.f(36.0)),
                            Align2::LEFT_TOP,
                            theme::truncate(
                                p,
                                &track.artist,
                                theme::font(c.f(12.0), Weight::Regular),
                                text_w,
                            ),
                            theme::font(c.f(12.0), Weight::Regular),
                            white(0.72),
                        );
                        if track.duration > 0.0 {
                            p.text(
                                Pos2::new(rect.right() - c.f(62.0), rect.top() + c.f(36.0)),
                                Align2::RIGHT_TOP,
                                fmt_time(track.duration),
                                theme::font(c.f(11.0), Weight::Medium),
                                white(0.80),
                            );
                        }

                        // Remove from favourites without playing.
                        let star = Rect::from_center_size(
                            Pos2::new(rect.right() - c.f(30.0), rect.center().y),
                            Vec2::splat(c.f(36.0)),
                        );
                        let star_resp = ui
                            .interact(
                                star,
                                Id::unique(("fav-remove", track.id.clone())),
                                Sense::click(),
                            )
                            .on_hover_text("Remove from favourites");
                        star_resp.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::Role::Button,
                                true,
                                "Remove from favourites",
                            )
                        });
                        if star_resp.hovered() {
                            ui.painter()
                                .circle_filled(star.center(), c.f(16.0), white(0.10));
                        }
                        if star_resp.has_focus() {
                            theme::focus_ring(ui.painter(), star, star.width() * 0.5);
                        }
                        theme::icon(
                            ui.painter(),
                            Rect::from_center_size(star.center(), Vec2::splat(c.f(18.0))),
                            Icon::StarFilled,
                            theme::WHITE,
                            1.8,
                        );

                        if star_resp.clicked() {
                            remove = Some(track.clone());
                        } else if resp.clicked() {
                            play = Some(track.clone());
                        }
                        ui.add_space(c.f(8.0));
                    }
                    ui.add_space(c.f(8.0));
                });
        });

        if let Some(track) = remove {
            self.cfg.toggle_favorite(&track);
            let _ = self.cfg.save();
            self.toast("Removed from favourites.", now);
        }
        if let Some(track) = play {
            self.play_saved(track, None, ctx);
        }
    }

    fn result_card(&self, ui: &mut Ui, v: &Video, width: f32, height: f32, c: Canvas) -> bool {
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
        let resp = resp.on_hover_text(format!("{} — {}", v.title, v.channel));
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Play {}", v.title))
        });
        let hovered = resp.hovered();
        {
            let p = ui.painter();
            p.rect_filled(
                rect,
                CornerRadius::same(c.f(18.0) as u8),
                white(if hovered { 0.11 } else { 0.055 }),
            );
            theme::outline(
                p,
                rect,
                c.f(18.0),
                white(if hovered { 0.18 } else { 0.08 }),
                c.f(1.0).max(1.0),
            );
            if resp.has_focus() {
                theme::focus_ring(p, rect, c.f(18.0));
            }
        }

        let tile = Rect::from_min_size(
            Pos2::new(rect.left() + c.f(12.0), rect.top() + c.f(12.0)),
            Vec2::splat(height - c.f(24.0)),
        );
        let thumb_radius = CornerRadius::same(c.f(12.0) as u8);
        if let Some(tex) = self.thumbs.get(&v.id).and_then(|t| t.as_ref()) {
            // mqdefault is 16:9; crop to the centre square without stretching.
            let uv = Rect::from_min_max(Pos2::new(0.21875, 0.0), Pos2::new(0.78125, 1.0));
            egui::Image::new(egui::load::SizedTexture::new(tex.id(), tile.size()))
                .uv(uv)
                .corner_radius(thumb_radius)
                .paint_at(ui, tile);
        } else {
            let p = ui.painter();
            brand_panel(p, tile);
            theme::icon(
                p,
                Rect::from_center_size(tile.center(), Vec2::splat(c.f(24.0))),
                Icon::Play,
                theme::WHITE,
                2.0,
            );
        }
        if hovered {
            let p = ui.painter();
            p.circle_filled(tile.center(), c.f(17.0), black(0.42));
            theme::icon(
                p,
                Rect::from_center_size(tile.center(), Vec2::splat(c.f(20.0))),
                Icon::Play,
                theme::WHITE,
                2.0,
            );
        }

        let p = ui.painter();
        let loading = self.loading.as_deref() == Some(v.id.as_str());
        let text_x = tile.right() + c.f(14.0);
        let text_w = rect.right() - text_x - c.f(16.0);
        let title_font = theme::font(c.f(15.0), Weight::Medium);
        p.text(
            Pos2::new(text_x, rect.top() + c.f(20.0)),
            Align2::LEFT_TOP,
            theme::truncate(p, &v.title, title_font.clone(), text_w),
            title_font,
            theme::WHITE,
        );
        p.text(
            Pos2::new(text_x, rect.top() + c.f(46.0)),
            Align2::LEFT_TOP,
            theme::truncate(
                p,
                &v.channel,
                theme::font(c.f(12.0), Weight::Regular),
                text_w,
            ),
            theme::font(c.f(12.0), Weight::Regular),
            white(0.72),
        );
        let status_font = theme::font(c.f(10.0), Weight::Medium);
        if loading {
            let status = if self.loading_status.is_empty() {
                "Fetching…"
            } else {
                self.loading_status.as_str()
            };
            p.text(
                Pos2::new(rect.right() - c.f(16.0), rect.bottom() - c.f(20.0)),
                Align2::RIGHT_BOTTOM,
                theme::truncate(p, status, status_font.clone(), text_w),
                status_font,
                white(0.75),
            );
        }

        resp.clicked() && !loading
    }

    fn library_player_card(&mut self, ui: &mut Ui, ctx: &egui::Context, c: Canvas, now: f64) {
        let card = c.r(952.0, 128.0, 416.0, 610.0);
        let p = ui.painter().clone();
        theme::liquid_glass(&p, card, c.f(28.0));

        p.text(
            c.p(984.0, 160.0),
            Align2::LEFT_TOP,
            "N O W   P L A Y I N G",
            theme::font(c.f(10.0), Weight::Semi),
            white(0.62),
        );

        let art = c.r(980.0, 190.0, 360.0, 360.0);
        theme::drop_shadow(&p, art, c.f(18.0), c.f(30.0), c.f(14.0), 0.45);
        self.paint_cover(ui, art, c.f(18.0));
        // Pointer shortcut only: the “Open player” button below is the single
        // keyboard and screen-reader stop for this action.
        let art_resp = ui
            .interact(art, Id::unique("library-cover-open"), Sense::CLICK)
            .on_hover_text("Open player");
        if art_resp.hovered() {
            ui.painter()
                .rect_filled(art, CornerRadius::same(c.f(18.0) as u8), white(0.05));
        }
        if art_resp.clicked() {
            self.view = View::Player;
        }

        let (title, artist) = match &self.track {
            Some(track) => {
                let artist = if track.album.trim().is_empty() {
                    track.artist.clone()
                } else {
                    format!("{} — {}", track.artist, track.album)
                };
                (track.title.clone(), artist)
            }
            None => (
                "Nothing playing".to_owned(),
                "Search for a song to begin".to_owned(),
            ),
        };
        let idle = self.track.is_none();
        let title_font = theme::font(c.f(26.0), Weight::Semi);
        let title_hit = c.r(980.0, 568.0, 360.0, 56.0);
        let title_resp = ui
            .interact(title_hit, Id::unique("library-title-open"), Sense::CLICK)
            .on_hover_text("Open player");
        p.text(
            c.p(984.0, 574.0),
            Align2::LEFT_TOP,
            theme::truncate(&p, &title, title_font.clone(), c.f(352.0)),
            title_font,
            if idle {
                white(0.70)
            } else if title_resp.hovered() {
                white(0.92)
            } else {
                theme::WHITE
            },
        );
        p.text(
            c.p(984.0, 608.0),
            Align2::LEFT_TOP,
            theme::truncate(
                &p,
                &artist,
                theme::font(c.f(15.0), Weight::Regular),
                c.f(352.0),
            ),
            theme::font(c.f(15.0), Weight::Regular),
            white(if idle { 0.62 } else { 0.72 }),
        );
        if title_resp.clicked() {
            self.view = View::Player;
        }

        // Play / pause
        let play = c.r(984.0, 632.0, 54.0, 54.0);
        let pr = ui
            .interact(play, Id::unique("library-play"), Sense::click())
            .on_hover_text(if self.wants_play() { "Pause" } else { "Play" });
        pr.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Button,
                true,
                if self.wants_play() { "Pause" } else { "Play" },
            )
        });
        if pr.has_focus() {
            theme::focus_ring(&p, play, play.width() * 0.5);
        }
        p.circle_filled(
            play.center(),
            play.width() * 0.5,
            white(if pr.hovered() { 1.0 } else { 0.92 }),
        );
        theme::icon(
            &p,
            Rect::from_center_size(play.center(), Vec2::splat(c.f(26.0))),
            if self.wants_play() {
                Icon::Pause
            } else {
                Icon::Play
            },
            black(0.9),
            2.2,
        );
        if pr.clicked() {
            self.toggle_play(ctx, now);
        }

        let lyr = c.r(1050.0, 639.0, 40.0, 40.0);
        if theme::glass_button(
            ui,
            lyr,
            Icon::Lyrics,
            if self.lyrics_visible {
                "Hide lyrics"
            } else {
                "Show lyrics"
            },
            c.f(20.0),
            0.12,
            0.22,
            self.lyrics_visible,
            "library-lyrics",
        )
        .clicked()
        {
            self.lyrics_visible = !self.lyrics_visible;
        }

        let open = c.r(1120.0, 639.0, 112.0, 40.0);
        let or = ui
            .interact(open, Id::unique("open-player"), Sense::click())
            .on_hover_text("Open the full player");
        or.widget_info(|| {
            let label = match &self.track {
                Some(track) => format!("Open player for {} — {}", track.title, track.artist),
                None => "Open player".to_owned(),
            };
            egui::WidgetInfo::labeled(egui::Role::Button, true, label)
        });
        if or.has_focus() {
            theme::focus_ring(&p, open, c.f(20.0));
        }
        p.rect_filled(
            open,
            CornerRadius::same(c.f(20.0) as u8),
            white(if or.hovered() { 0.14 } else { 0.08 }),
        );
        p.text(
            open.center(),
            Align2::CENTER_CENTER,
            "Open player",
            theme::font(c.f(12.0), Weight::Medium),
            white(0.82),
        );
        if or.clicked() {
            self.view = View::Player;
        }

        // Favourite toggle for the current track.
        if let Some(track) = self.track.clone() {
            let liked = self.cfg.is_favorite(&track.id);
            let star = c.r(1290.0, 639.0, 40.0, 40.0);
            if theme::glass_button(
                ui,
                star,
                if liked { Icon::StarFilled } else { Icon::Star },
                if liked {
                    "Remove from favourites"
                } else {
                    "Add to favourites"
                },
                c.f(19.0),
                0.12,
                0.22,
                liked,
                "library-favorite",
            )
            .clicked()
            {
                self.cfg.toggle_favorite(&track.saved());
                let _ = self.cfg.save();
                self.toast(
                    if liked {
                        "Removed from favourites."
                    } else {
                        "Added to favourites."
                    },
                    now,
                );
            }
        }

        // Position / duration at the bottom of the card.
        let duration = self.duration();
        let pos = self.position().clamp(0.0, duration.max(0.0));
        let bar = c.r(984.0, 638.0 + 70.0, 352.0, 4.0);
        let ratio = if duration > 0.0 {
            (pos / duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        p.rect_filled(bar, CornerRadius::same(c.f(2.0) as u8), white(0.22));
        p.rect_filled(
            Rect::from_min_size(bar.min, Vec2::new(bar.width() * ratio, bar.height())),
            CornerRadius::same(c.f(2.0) as u8),
            white(0.88),
        );
        p.text(
            c.p(984.0, 646.0 + 78.0),
            Align2::LEFT_TOP,
            fmt_time(pos),
            theme::font(c.f(11.0), Weight::Medium),
            white(0.80),
        );
        p.text(
            c.p(1336.0, 646.0 + 78.0),
            Align2::RIGHT_TOP,
            fmt_time(duration),
            theme::font(c.f(11.0), Weight::Medium),
            white(0.80),
        );
    }

    // -----------------------------------------------------------------------
    // Settings and toast
    // -----------------------------------------------------------------------

    fn settings_ui(&mut self, ctx: &egui::Context, now: f64) {
        if !self.settings_open {
            return;
        }
        let just_opened = std::mem::take(&mut self.settings_just_opened);
        let mut close_now = false;
        let modal = egui::Modal::new(Id::unique("settings-modal"))
            .backdrop_color(black(0.62))
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(0x11, 0x17, 0x21))
                    .stroke(Stroke::new(1.0, white(0.14)))
                    .corner_radius(20)
                    .inner_margin(Margin::same(24)),
            )
            .show(ctx, |ui| {
                ui.set_width(460.0);
                ui.spacing_mut().item_spacing.y = 8.0;

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Settings")
                            .font(theme::font(19.0, Weight::Semi))
                            .color(theme::WHITE),
                    );
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if ui
                                .button(RichText::new("Close").font(theme::font(12.0, Weight::Medium)))
                                .clicked()
                            {
                                close_now = true;
                            }
                        },
                    );
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new("YouTube Data API")
                        .font(theme::font(13.0, Weight::Semi))
                        .color(white(0.72)),
                );
                ui.label(
                    RichText::new(
                        "Suisho searches with YouTube Data API v3. Audio plays through yt-dlp; lyrics come from LRCLIB.",
                    )
                    .font(theme::font(12.5, Weight::Regular))
                    .color(white(0.68)),
                );
                ui.add_space(8.0);
                let has_key = self.cfg.key().is_some();
                ui.label(
                    RichText::new(if has_key {
                        "API key (saved, hidden)"
                    } else {
                        "API key"
                    })
                    .font(theme::font(11.0, Weight::Semi))
                    .color(white(0.62)),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.key_input)
                        .password(true)
                        .hint_text(if has_key {
                            "••••••••  (enter a new key to replace)"
                        } else {
                            "AIza…"
                        })
                        .desired_width(f32::INFINITY)
                        .font(theme::font(13.0, Weight::Regular)),
                );
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Save key").font(theme::font(13.0, Weight::Medium)))
                        .clicked()
                    {
                        let trimmed = self.key_input.trim().to_owned();
                        if trimmed.is_empty() {
                            self.toast("Paste a new key to save, or use Remove key.", now);
                        } else {
                            self.cfg.youtube_api_key = Some(trimmed);
                            self.key_input.clear();
                            self.undo_key = None;
                            match self.cfg.save() {
                                Ok(()) => self.toast("API key saved.", now),
                                Err(e) => self.toast(format!("Could not save: {e}"), now),
                            }
                        }
                    }
                    if has_key
                        && ui
                            .button(RichText::new("Remove key").font(theme::font(13.0, Weight::Medium)))
                            .clicked()
                    {
                        if let Some(old) = self.cfg.youtube_api_key.take() {
                            self.key_input.clear();
                            match self.cfg.save() {
                                Ok(()) => {
                                    self.undo_key = Some((old, now + 8.0));
                                    self.toast("API key removed — Undo for 8 seconds.", now);
                                }
                                Err(e) => {
                                    self.cfg.youtube_api_key = Some(old);
                                    self.toast(format!("Could not save: {e}"), now);
                                }
                            }
                        }
                    }
                    if ui
                        .button(
                            RichText::new("Get a key ↗")
                                .font(theme::font(13.0, Weight::Medium)),
                        )
                        .clicked()
                    {
                        ctx.open_url(egui::OpenUrl::new_tab(
                            "https://console.cloud.google.com/apis/library/youtube.googleapis.com",
                        ));
                    }
                });

                // Removing the key clears it; offer a short undo.
                if let Some((key, until)) = self.undo_key.clone() {
                    if now < until {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Key removed.")
                                    .font(theme::font(12.0, Weight::Regular))
                                    .color(white(0.68)),
                            );
                            if ui
                                .button(RichText::new("Undo").font(theme::font(12.0, Weight::Medium)))
                                .clicked()
                            {
                                self.cfg.youtube_api_key = Some(key);
                                self.undo_key = None;
                                match self.cfg.save() {
                                    Ok(()) => self.toast("API key restored.", now),
                                    Err(e) => self.toast(format!("Could not save: {e}"), now),
                                }
                            }
                        });
                    } else {
                        self.undo_key = None;
                    }
                }

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Playback")
                        .font(theme::font(15.0, Weight::Semi))
                        .color(theme::WHITE),
                );
                if !self.ytdlp_checked {
                    ui.label(
                        RichText::new("Checking yt-dlp…")
                            .font(theme::font(12.5, Weight::Regular))
                            .color(white(0.68)),
                    );
                } else {
                    match &self.ytdlp {
                        Some(v) => {
                            ui.label(
                                RichText::new(format!("yt-dlp {v}"))
                                    .font(theme::font(12.5, Weight::Regular))
                                    .color(theme::TRAFFIC_GREEN),
                            );
                        }
                        None => {
                            ui.label(
                                RichText::new("yt-dlp not found — install it to play YouTube audio")
                                    .font(theme::font(12.5, Weight::Medium))
                                    .color(theme::DANGER),
                            );
                            ui.label(
                                RichText::new("sudo pacman -S yt-dlp ffmpeg")
                                    .font(FontId::monospace(12.0))
                                    .color(white(0.60)),
                            );
                            if ui.button("Re-check").clicked() {
                                self.ytdlp = net::ytdlp_version();
                                self.ytdlp_checked = true;
                            }
                        }
                    }
                }
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format!("Cache: {}", config::cache_dir().display()))
                        .font(theme::font(11.0, Weight::Regular))
                        .color(white(0.62)),
                );
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(2.0);
                ui.label(
                    RichText::new("Suisho 0.1 · Music, clearly.")
                        .font(theme::font(11.0, Weight::Regular))
                        .color(white(0.62)),
                );
            });

        if close_now || (!just_opened && modal.should_close()) {
            self.settings_open = false;
        }
    }

    fn draw_splash(&self, p: &egui::Painter, t: f64, screen: Rect) {
        fn ease_out(x: f32) -> f32 {
            1.0 - (1.0 - x).powi(3)
        }
        fn mix_color(a: Color32, b: Color32, t: f32) -> Color32 {
            let t = t.clamp(0.0, 1.0);
            Color32::from_rgb(
                (a.r() as f32 + (b.r() as f32 - a.r() as f32) * t) as u8,
                (a.g() as f32 + (b.g() as f32 - a.g() as f32) * t) as u8,
                (a.b() as f32 + (b.b() as f32 - a.b() as f32) * t) as u8,
            )
        }
        let fade_out = ((1.5 - t) / 0.1).clamp(0.0, 1.0) as f32;
        let alpha = fade_out;
        // Soft near-black background.
        p.rect_filled(
            screen,
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(0x0B, 0x10, 0x16, (255.0 * fade_out) as u8),
        );

        let cx = screen.center().x;
        let cy = screen.center().y - 20.0;
        let icon = 168.0f32;
        let r = Rect::from_center_size(Pos2::new(cx, cy), Vec2::splat(icon));

        // Rounded-square icon gradient (aqua -> blue -> indigo).
        let n = 64;
        let cr = 36.0f32;
        for i in 0..n {
            let f0 = i as f32 / n as f32;
            let f1 = (i + 1) as f32 / n as f32;
            let y0 = r.top() + r.height() * f0;
            let y1 = r.top() + r.height() * f1;
            let yc = (y0 + y1) * 0.5;
            let dy = if yc < r.top() + cr {
                (cr - (yc - r.top())).clamp(0.0, cr)
            } else if yc > r.bottom() - cr {
                (yc - (r.bottom() - cr)).clamp(0.0, cr)
            } else {
                0.0
            };
            let inset = if dy > 0.0 {
                cr - (cr * cr - dy * dy).max(0.0).sqrt()
            } else {
                0.0
            };
            let x0 = r.left() + inset;
            let x1 = r.right() - inset;
            if x1 <= x0 {
                continue;
            }
            let c0 = mix_color(
                Color32::from_rgb(0x7F, 0xE7, 0xF2),
                Color32::from_rgb(0x3B, 0x82, 0xF6),
                f0,
            );
            let c1 = mix_color(c0, Color32::from_rgb(0x31, 0x2E, 0x81), f0 * 0.65);
            let c2 = mix_color(
                Color32::from_rgb(0x7F, 0xE7, 0xF2),
                Color32::from_rgb(0x3B, 0x82, 0xF6),
                f1,
            );
            let c3 = mix_color(c2, Color32::from_rgb(0x31, 0x2E, 0x81), f1 * 0.65);
            let mut mesh = Mesh::default();
            let rr = Rect::from_min_max(Pos2::new(x0, y0), Pos2::new(x1, y1));
            mesh.colored_vertex(
                rr.left_top(),
                Color32::from_rgba_unmultiplied(c1.r(), c1.g(), c1.b(), (255.0 * alpha) as u8),
            );
            mesh.colored_vertex(
                rr.right_top(),
                Color32::from_rgba_unmultiplied(c1.r(), c1.g(), c1.b(), (190.0 * alpha) as u8),
            );
            mesh.colored_vertex(
                rr.right_bottom(),
                Color32::from_rgba_unmultiplied(c3.r(), c3.g(), c3.b(), (190.0 * alpha) as u8),
            );
            mesh.colored_vertex(
                rr.left_bottom(),
                Color32::from_rgba_unmultiplied(c3.r(), c3.g(), c3.b(), (255.0 * alpha) as u8),
            );
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(0, 2, 3);
            p.add(Shape::mesh(mesh));
        }
        // Icon border.
        p.rect_stroke(
            r,
            CornerRadius::same(cr as u8),
            Stroke::new(
                1.0,
                Color32::from_rgba_unmultiplied(255, 255, 255, (28.0 * alpha) as u8),
            ),
            egui::StrokeKind::Inside,
        );

        // Crystal facets (elongated hexagon) assembling.
        let assemble = ease_out((((t - 0.0) / 0.8).clamp(0.0, 1.0)) as f32);
        let spread = (1.0 - assemble) * 14.0;
        let facet_alpha = (0.35 + 0.65 * assemble) * alpha;
        let top = Pos2::new(cx, cy - 54.0 - spread);
        let upper_l = Pos2::new(cx - 26.0 - spread, cy - 24.0 - spread * 0.3);
        let upper_r = Pos2::new(cx + 26.0 + spread, cy - 24.0 - spread * 0.3);
        let mid_l = Pos2::new(cx - 26.0 - spread * 0.6, cy + 18.0 + spread * 0.2);
        let mid_r = Pos2::new(cx + 26.0 + spread * 0.6, cy + 18.0 + spread * 0.2);
        let bottom = Pos2::new(cx, cy + 56.0 + spread);
        let center_top = Pos2::new(cx, cy - 6.0);
        let center_bot = Pos2::new(cx, cy + 18.0);

        let facets: Vec<(Vec<Pos2>, f32)> = vec![
            (vec![top, upper_r, center_top], 0.95),
            (vec![top, center_top, upper_l], 0.72),
            (vec![upper_l, center_top, center_bot, mid_l], 0.42),
            (vec![upper_r, mid_r, center_bot, center_top], 0.58),
            (vec![mid_l, center_bot, bottom], 0.28),
            (vec![center_bot, mid_r, bottom], 0.40),
            (vec![upper_l, mid_l, bottom, center_bot, center_top], 0.0), // outline helper ignored
        ];
        for (pts, a) in facets.iter().take(6) {
            let mut mesh = Mesh::default();
            let col =
                Color32::from_rgba_unmultiplied(255, 255, 255, (a * 255.0 * facet_alpha) as u8);
            for pt in pts {
                mesh.colored_vertex(*pt, col);
            }
            for i in 2..pts.len() {
                mesh.add_triangle(0, (i - 1) as u32, i as u32);
            }
            p.add(Shape::mesh(mesh));
        }
        // Crystal outline.
        let outline = vec![top, upper_r, mid_r, bottom, mid_l, upper_l, top];
        p.add(Shape::line(
            outline,
            Stroke::new(
                1.2,
                Color32::from_rgba_unmultiplied(255, 255, 255, (120.0 * facet_alpha) as u8),
            ),
        ));
        p.line_segment(
            [top, bottom],
            Stroke::new(
                1.0,
                Color32::from_rgba_unmultiplied(255, 255, 255, (70.0 * facet_alpha) as u8),
            ),
        );
        p.line_segment(
            [upper_l, upper_r],
            Stroke::new(
                1.0,
                Color32::from_rgba_unmultiplied(255, 255, 255, (70.0 * facet_alpha) as u8),
            ),
        );
        p.line_segment(
            [upper_l, center_bot],
            Stroke::new(
                1.0,
                Color32::from_rgba_unmultiplied(255, 255, 255, (50.0 * facet_alpha) as u8),
            ),
        );
        p.line_segment(
            [upper_r, center_bot],
            Stroke::new(
                1.0,
                Color32::from_rgba_unmultiplied(255, 255, 255, (50.0 * facet_alpha) as u8),
            ),
        );

        // Diagonal light glint sweep (0.6–1.1s).
        let gl = (((t - 0.6) / 0.5).clamp(0.0, 1.0)) as f32;
        if gl > 0.0 && gl < 1.0 {
            let gx = r.left() + r.width() * (gl * 1.4 - 0.2);
            let glint =
                Rect::from_center_size(Pos2::new(gx, cy - 18.0), Vec2::new(26.0, icon * 1.2));
            let mut mesh = Mesh::default();
            let c = Color32::from_rgba_unmultiplied(
                255,
                255,
                255,
                (55.0 * alpha * (1.0 - (gl - 0.5).abs() * 1.6).max(0.0)) as u8,
            );
            let tcol = Color32::TRANSPARENT;
            mesh.colored_vertex(glint.left_top(), tcol);
            mesh.colored_vertex(glint.center_top(), c);
            mesh.colored_vertex(glint.right_top(), tcol);
            mesh.colored_vertex(glint.right_bottom(), tcol);
            mesh.colored_vertex(glint.center_bottom(), c);
            mesh.colored_vertex(glint.left_bottom(), tcol);
            mesh.add_triangle(0, 1, 4);
            mesh.add_triangle(0, 4, 5);
            mesh.add_triangle(1, 2, 3);
            mesh.add_triangle(1, 3, 4);
            // The band is taller than the icon at the sweep midpoint and can
            // overhang the sides near the ends. Keep it on the icon only.
            p.with_clip_rect(r).add(Shape::mesh(mesh));
        }

        // Subtle shadow/glow settle (0.9–1.4s).
        let settle = (((t - 0.9) / 0.5).clamp(0.0, 1.0)) as f32;
        if settle > 0.0 {
            p.rect_filled(
                Rect::from_center_size(
                    Pos2::new(cx, r.bottom() + 18.0),
                    Vec2::new(icon * 0.9, 18.0),
                ),
                CornerRadius::same(20),
                Color32::from_rgba_unmultiplied(40, 120, 255, (18.0 * settle * alpha) as u8),
            );
        }

        // Wordmark "Suisho" fade in with blur-to-sharp approximation.
        let text_t = (((t - 0.9) / 0.4).clamp(0.0, 1.0)) as f32;
        if text_t > 0.0 {
            let blur = (1.0 - text_t) * 2.0;
            let col =
                Color32::from_rgba_unmultiplied(245, 248, 255, (220.0 * text_t * alpha) as u8);
            let pos = Pos2::new(cx, r.bottom() + 54.0);
            // Blur approximation: draw faint offset copies.
            if blur > 0.05 {
                let bcol =
                    Color32::from_rgba_unmultiplied(245, 248, 255, (60.0 * text_t * alpha) as u8);
                for off in [
                    Vec2::new(-blur, 0.0),
                    Vec2::new(blur, 0.0),
                    Vec2::new(0.0, -blur),
                    Vec2::new(0.0, blur),
                ] {
                    p.text(
                        pos + off,
                        Align2::CENTER_CENTER,
                        "Suishō",
                        FontId::proportional(30.0),
                        bcol,
                    );
                }
            }
            p.text(
                pos,
                Align2::CENTER_CENTER,
                "Suishō",
                FontId::proportional(30.0),
                col,
            );
        }
    }

    /// A retry request for a failure that happened before playback committed
    /// (for example a failed download or an audio device that would not open).
    /// Neither established that the saved offset was unusable, so keep it: a
    /// successful retry should resume where the session left off. A resume seek
    /// that actually failed uses `retry_from` instead, which falls back to zero.
    fn failure_retry(&self) -> Option<PlayRequest> {
        self.last_play.clone()
    }

    /// Build a retry from a specific request, overriding resume position/intent.
    fn retry_from(req: &PlayRequest, position: f64, should_play: bool) -> Option<PlayRequest> {
        let mut req = req.clone();
        req.resume = Some((position, should_play));
        Some(req)
    }

    fn retry_play(&mut self, ctx: &egui::Context) {
        if self.loading.is_some() {
            return;
        }
        if let Some(failure) = self.playback_error.take() {
            if let Some(req) = failure.retry {
                self.dispatch_play(
                    ctx,
                    req.id,
                    req.raw_title,
                    req.channel,
                    req.known,
                    req.resume,
                );
            }
        }
    }

    /// A playback failure is not a transient message: it stays until the user
    /// retries the same request or dismisses it.
    fn playback_error_ui(&mut self, ctx: &egui::Context) {
        let Some(failure) = self.playback_error.clone() else {
            return;
        };
        let mut retry = false;
        let mut dismiss = false;
        // Top-centre banner: clear of the transport row, the seek bar, and the
        // window controls, so it never covers a control it is reporting on.
        egui::Area::new(Id::unique("playback-error"))
            .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 52.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(theme::PANEL)
                    .stroke(Stroke::new(1.0, white(0.18)))
                    .corner_radius(14)
                    .inner_margin(Margin::symmetric(18, 13))
                    .show(ui, |ui| {
                        ui.set_max_width(560.0);
                        ui.label(
                            RichText::new("Playback failed")
                                .font(theme::font(13.0, Weight::Semi))
                                .color(theme::WHITE),
                        );
                        ui.label(
                            RichText::new(&failure.message)
                                .font(theme::font(12.0, Weight::Regular))
                                .color(white(0.72)),
                        );
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if failure.retry.is_some()
                                && ui
                                    .button(
                                        RichText::new("Try again")
                                            .font(theme::font(12.0, Weight::Semi)),
                                    )
                                    .clicked()
                            {
                                retry = true;
                            }
                            if ui
                                .button(
                                    RichText::new("Dismiss")
                                        .font(theme::font(12.0, Weight::Medium)),
                                )
                                .clicked()
                            {
                                dismiss = true;
                            }
                        });
                    });
            });
        if retry {
            self.retry_play(ctx);
        }
        if dismiss {
            self.playback_error = None;
        }
    }

    fn toast_ui(&mut self, ctx: &egui::Context, now: f64) {
        let Some((msg, until)) = self.toast.clone() else {
            return;
        };
        if now > until {
            self.toast = None;
            return;
        }
        let t = ((until - now) / 0.5).clamp(0.0, 1.0) as f32;
        egui::Area::new(Id::unique("toast"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -28.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(Color32::from_rgba_unmultiplied(
                        0x14,
                        0x1B,
                        0x26,
                        (245.0 * t) as u8,
                    ))
                    .stroke(Stroke::new(1.0, white(0.16 * t)))
                    .corner_radius(14)
                    .inner_margin(Margin::symmetric(18, 11))
                    .show(ui, |ui| {
                        ui.set_max_width(560.0);
                        ui.label(
                            RichText::new(msg)
                                .font(theme::font(13.0, Weight::Medium))
                                .color(white(t)),
                        );
                    });
            });
    }
}

impl eframe::App for SuishoApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);

        let splash_start = *self
            .splash_start
            .get_or_insert_with(std::time::Instant::now);
        let splash_t = splash_start.elapsed().as_secs_f64();
        // The splash is fully transparent at 1.5 s; stop gating the normal UI
        // at the same time so no frame paints neither.
        if splash_t < 1.5 {
            let screen = ctx.input(|i| i.viewport_rect());
            #[allow(deprecated)]
            let splash_area_id = egui::Id::new("suisho_splash_area");
            egui::Area::new(splash_area_id)
                .order(egui::Order::Foreground)
                .fixed_pos(screen.min)
                .movable(false)
                .interactable(false)
                .show(&ctx, |ui| {
                    ui.allocate_space(screen.size());
                    self.draw_splash(ui.painter(), splash_t, screen);
                });
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
            return;
        }

        // Bring back the track from the last session, paused at its saved
        // position (or playing if it was playing when the app closed).
        if let Some(state) = self.restore_pending.take() {
            let resume = Some((state.position, state.playing));
            self.play_saved(state.track, resume, &ctx);
        }

        self.poll(&ctx, now);

        // Auto-advance when a track ends.
        if self.track.is_some() && self.audio.is_loaded() && self.audio.finished() {
            let finished_id = self.track.as_ref().map(|t| t.id.clone());
            // Freeze fallback clock so position doesn't drift while handling end-of-track.
            if self.clock_started.is_some() {
                self.clock_base = self.end_position();
                self.clock_started = None;
            }
            if let Some(err) = self.audio.stream_error() {
                // A network failure mid-stream can look like EOF to the decoder.
                // Surface it instead of silently skipping the rest of the track.
                if self.auto_advance_blocked_id.as_ref() != finished_id.as_ref() {
                    self.auto_advance_blocked_id = finished_id.clone();
                    let final_pos = self.end_position();
                    self.audio.stop();
                    self.invalidate_seek();
                    self.seek_pending = false;
                    self.queued_seek = None;
                    self.active_seek_target = None;
                    self.resume_seek = None;
                    self.seek_hint = 0.0;
                    self.drag_preview = None;
                    self.clock_base = final_pos;
                    self.clock_started = None;
                    self.seek_fallback = final_pos;
                    self.seek_failed_target = None;
                    // A replacement request may have failed on this same frame
                    // (poll ran just before this handler). Its banner and retry
                    // must win; stopping the finished stream above is enough.
                    // Any failure already on screen is newer than this stream
                    // ending, even when both requests target the same track.
                    if self.playback_error.is_none() {
                        let retry = self.track.as_ref().map(|t| PlayRequest {
                            id: t.id.clone(),
                            raw_title: String::new(),
                            channel: t.artist.clone(),
                            known: Some(t.saved()),
                            resume: Some((final_pos, true)),
                        });
                        self.playback_error = Some(PlaybackFailure {
                            message: format!("Playback interrupted: {err}"),
                            retry,
                            seek_failure: false,
                        });
                    }
                }
            } else if self.loading.is_some() {
                // An explicit request is loading; leave the finished track
                // unmarked so a failed request can still fall through to the
                // queue instead of silently dropping the transition.
            } else if self.playback_error.is_some() {
                // A failed explicit request stays on screen until retried or
                // dismissed. Starting the next track here would call
                // `dispatch_play`, clearing the banner before it was ever seen.
            } else if self.repeat && self.auto_advance_blocked_id.as_ref() != finished_id.as_ref() {
                // A stream has no file to replay; re-open it. Cached files are
                // replayed in place.
                if self.audio.is_streaming() {
                    if let Some(track) = self.track.as_ref().map(|t| t.saved()) {
                        // `dispatch_play` clears the guard for explicit
                        // requests; restore it around this automatic reopen so
                        // a failed load is shown once instead of retried every
                        // frame. A successful load clears it in `Msg::Track`.
                        self.auto_advance_blocked_id = finished_id.clone();
                        self.play_saved(track, None, &ctx);
                        self.auto_advance_blocked_id = finished_id.clone();
                    }
                } else {
                    match self.audio.replay() {
                        Ok(()) => {
                            // `replay` installs a fresh player at zero; a seek
                            // still running on the old one must not write into
                            // the new playback state.
                            self.invalidate_seek();
                            self.seek_pending = false;
                            self.seek_failed_target = None;
                            self.queued_seek = None;
                            self.active_seek_target = None;
                            self.resume_seek = None;
                            self.clock_base = 0.0;
                            self.clock_started = Some(std::time::Instant::now());
                            self.seek_hint = 0.0;
                            self.seek_fallback = 0.0;
                        }
                        Err(e) => {
                            // The finished player cannot be re-opened; stop it
                            // so the next frame does not retry the same failed
                            // replay and replace the banner over and over.
                            self.audio.stop();
                            self.invalidate_seek();
                            self.seek_pending = false;
                            self.queued_seek = None;
                            self.active_seek_target = None;
                            self.resume_seek = None;
                            self.clock_base = 0.0;
                            self.clock_started = None;
                            self.seek_hint = 0.0;
                            self.seek_fallback = 0.0;
                            self.seek_failed_target = None;
                            let retry = self.track.as_ref().map(|t| PlayRequest {
                                id: t.id.clone(),
                                raw_title: String::new(),
                                channel: t.artist.clone(),
                                known: Some(t.saved()),
                                resume: Some((0.0, true)),
                            });
                            self.playback_error = Some(PlaybackFailure {
                                message: format!("Audio error: {e}"),
                                retry,
                                seek_failure: false,
                            });
                        }
                    }
                }
            } else if self.auto_advance_blocked_id.as_ref() == finished_id.as_ref() {
                // A previous automatic transition for this track already failed;
                // don't retry it on every frame.
            } else if let Some(v) = self.next_video() {
                let from = finished_id.clone();
                // Mark as handled before attempting; if resolution fails, PlayError
                // must not trigger an endless retry loop. `dispatch_play` clears
                // the guard for explicit requests, so restore it for this
                // automatic one; a successful load clears it again.
                self.auto_advance_blocked_id = from.clone();
                self.start_play(v, &ctx);
                self.auto_advance_blocked_id = from;
            } else {
                let final_pos = self.end_position();
                self.audio.stop();
                self.invalidate_seek();
                self.seek_pending = false;
                self.queued_seek = None;
                self.active_seek_target = None;
                self.resume_seek = None;
                self.seek_hint = 0.0;
                self.clock_base = final_pos;
                self.clock_started = None;
                self.seek_fallback = final_pos;
                self.seek_failed_target = None;
            }
        }

        self.maybe_save_last(now);

        // Esc closes settings first, before any view shortcut can see it.
        if self.settings_open
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.settings_open = false;
        }

        let typing = ctx.text_edit_focused() || self.settings_open;
        let widget_focused = ctx.memory(|m| m.focused().is_some());
        if !typing {
            // Space activates the focused button through egui itself; only use
            // it as a global play/pause shortcut when nothing has focus.
            if !widget_focused && ctx.input(|i| i.key_pressed(egui::Key::Space)) {
                self.toggle_play(&ctx, now);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) && self.view == View::Player {
                self.open_library();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::L)) {
                self.lyrics_visible = !self.lyrics_visible;
            }
        }
        if !self.settings_open && ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::K))
        {
            self.open_library();
            self.search.error = None;
            ctx.memory_mut(|m| m.request_focus(Id::unique(SEARCH_ID)));
        }

        self.background_layer(&ctx, ui.max_rect());
        let screen = ui.max_rect();
        let c = Canvas::new(screen);
        self.chrome(ui, &ctx, c);

        match self.view {
            View::Player => self.player_view(ui, &ctx, c, now),
            View::Library => self.library_view(ui, &ctx, c, now),
        }

        self.settings_ui(&ctx, now);
        self.toast_ui(&ctx, now);
        self.playback_error_ui(&ctx);

        // 20 fps while audio plays (the lyric line follows the clock), slower
        // when only a download is progressing, and near-idle otherwise: a
        // paused player has nothing to animate, so it should not burn a core.
        let active = self.audio.is_loaded() && !self.audio.is_paused();
        let interval = if active {
            50
        } else if self.loading.is_some() {
            100
        } else if self.toast.is_some() {
            200
        } else {
            500
        };
        ctx.request_repaint_after(Duration::from_millis(interval));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Persist exactly where the user left off, even if the periodic save
        // has not fired yet. Don't overwrite a saved session that was never
        // restored (e.g. the app was closed during the startup splash) or is
        // still loading behind a placeholder track.
        if self.restore_pending.is_none() && !self.restore_in_flight {
            self.save_last();
        }
    }
}

impl SuishoApp {
    fn background_layer(&self, ctx: &egui::Context, screen: Rect) {
        self.paint_backdrop(ctx, screen);
    }
}

// ---------------------------------------------------------------------------
// Text and image helpers
// ---------------------------------------------------------------------------

fn lyric_galley(
    painter: &egui::Painter,
    text: &str,
    size: f32,
    letter_spacing: f32,
    max_width: f32,
) -> Arc<egui::Galley> {
    let mut job = LayoutJob::default();
    job.wrap.max_width = max_width;
    job.append(
        text,
        0.0,
        TextFormat {
            font_id: theme::font(size, Weight::Bold),
            color: Color32::PLACEHOLDER,
            extra_letter_spacing: letter_spacing,
            ..Default::default()
        },
    );
    painter.layout_job(job)
}

/// Draw a lyric line, approximating the Figma layer blur with a few ghosted
/// copies around the crisp centre.
fn draw_lyric_line(
    painter: &egui::Painter,
    pos: Pos2,
    galley: &Arc<egui::Galley>,
    opacity: f32,
    blur: f32,
) {
    let opacity = opacity.clamp(0.0, 1.0);
    if blur <= 0.25 {
        painter.galley_with_override_text_color(pos, galley.clone(), white(opacity));
        return;
    }
    let offsets = [
        (1.0f32, 0.0f32),
        (-1.0, 0.0),
        (0.0, 1.0),
        (0.0, -1.0),
        (0.7, 0.7),
        (-0.7, 0.7),
        (0.7, -0.7),
        (-0.7, -0.7),
    ];
    for (dx, dy) in offsets {
        painter.galley_with_override_text_color(
            pos + Vec2::new(dx * blur, dy * blur),
            galley.clone(),
            white(opacity * 0.16),
        );
    }
    painter.galley_with_override_text_color(pos, galley.clone(), white(opacity * 0.72));
}

fn depth(d: f32) -> (f32, f32) {
    if d < 0.55 {
        (1.0, 0.0)
    } else if d < 1.55 {
        (0.52, 0.6)
    } else if d < 2.55 {
        (0.38, 1.2)
    } else if d < 3.55 {
        (0.26, 2.0)
    } else {
        (0.12, 2.8)
    }
}

fn brand_panel(p: &egui::Painter, rect: Rect) {
    if !rect.is_positive() {
        return;
    }
    let c1 = Color32::from_rgb(0x8C, 0xF2, 0xE8);
    let c2 = Color32::from_rgb(0x2B, 0x8F, 0xFF);
    let c3 = Color32::from_rgb(0x29, 0x38, 0xD4);
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), c1);
    mesh.colored_vertex(rect.right_top(), c2);
    mesh.colored_vertex(rect.left_bottom(), c2);
    mesh.colored_vertex(rect.right_bottom(), c3);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 3, 2);
    p.add(Shape::mesh(mesh));
}

fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

fn fmt_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if b < 1024.0 {
        format!("{bytes} B")
    } else if b < 1024.0 * 1024.0 {
        format!("{:.0} KB", b / 1024.0)
    } else {
        format!("{:.1} MB", b / (1024.0 * 1024.0))
    }
}

fn texture_from_bytes(ctx: &egui::Context, name: &str, bytes: &[u8]) -> Option<TextureHandle> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    let data = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
    Some(ctx.load_texture(name, data, TextureOptions::LINEAR))
}

/// Downscale, blur and upscale; a cheap approximation of Figma's 90 px layer
/// blur for the stage backdrop.
fn blurred_texture(ctx: &egui::Context, name: &str, bytes: &[u8]) -> Option<TextureHandle> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let small = image::imageops::resize(&img, 96, 96, image::imageops::FilterType::Triangle);
    let blurred = image::imageops::blur(&small, 7.0);
    let up = image::imageops::resize(&blurred, 720, 720, image::imageops::FilterType::CatmullRom);
    let data = egui::ColorImage::from_rgba_unmultiplied(
        [up.width() as usize, up.height() as usize],
        up.as_raw(),
    );
    Some(ctx.load_texture(name, data, TextureOptions::LINEAR))
}

/// Window icon, decoded from the Figma app icon.
pub fn window_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(include_bytes!("../assets/icon.png"))
        .ok()?
        .to_rgba8();
    Some(egui::IconData {
        rgba: img.as_raw().clone(),
        width: img.width(),
        height: img.height(),
    })
}
