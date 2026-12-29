//! One guild's playback state.
//!
//! Each player owns a Songbird driver, which runs the Discord voice
//! connection. A track plays in one of two modes:
//!
//! - Direct (the default): Songbird's HTTP input streams the audio and symphonia
//!   decodes it in-process. No child process is started.
//! - Ffmpeg: only when a filter chain is active. An ffmpeg child process
//!   applies the filters and writes raw f32 PCM to a pipe.
//!
//! A child process per track costs tens of megabytes each. Direct mode avoids
//! that, which is the main reason this port uses less memory than running
//! ffmpeg for every track.

use std::num::NonZeroU64;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use songbird::driver::Driver;
use songbird::events::{Event, EventContext, EventHandler, TrackEvent};
use songbird::id::{ChannelId, GuildId, UserId};
use songbird::input::core::io::{MediaSource, ReadOnlySource};
use songbird::input::{AudioStream, ChildContainer, HttpRequest, Input, LiveInput, RawAdapter};
use songbird::tracks::TrackHandle;
use songbird::ConnectionInfo;
use tracing::{debug, warn};

use crate::audio_chain;
use crate::config::NodeConfig;
use crate::error::now_ms;
use crate::messages;
use crate::protocol::{Filters, PlayerState, PlayerView, Track, TrackInfo, VoiceState};
use crate::session::Outbox;
use crate::sources::{self, StreamSpec};
use crate::track as track_codec;

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
const VOICE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Upper bound on waiting for Songbird's position. Songbird answers only while
/// connected, so an unbounded wait could hang a request.
const POSITION_TIMEOUT: Duration = Duration::from_millis(250);

/// Why a track stopped, as reported in `TrackEndEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    Finished,
    LoadFailed,
    Stopped,
    Replaced,
    Cleanup,
}

impl EndReason {
    pub fn as_str(self) -> &'static str {
        match self {
            EndReason::Finished => "finished",
            EndReason::LoadFailed => "loadFailed",
            EndReason::Stopped => "stopped",
            EndReason::Replaced => "replaced",
            EndReason::Cleanup => "cleanup",
        }
    }
}

/// How the current track is being decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Songbird's HTTP input. Seeks are native.
    Direct,
    /// ffmpeg child process. Seeks restart it at the new position.
    Ffmpeg,
}

/// State shared between a player and the Songbird event handlers for one
/// playing track.
#[derive(Default)]
struct Slot {
    reason: StdMutex<Option<EndReason>>,
    /// When set, the track's end produces no event. Used for seeks and
    /// filter changes, which restart the track without ending it.
    silent: AtomicBool,
    /// Set once Songbird reports the track has stopped.
    ended: AtomicBool,
    /// Guards against sending two `TrackEndEvent`s for the same track.
    end_sent: AtomicBool,
}

impl Slot {
    fn set_reason(&self, reason: EndReason) {
        if let Ok(mut slot) = self.reason.lock() {
            *slot = Some(reason);
        }
    }

    fn reason(&self) -> EndReason {
        self.reason
            .lock()
            .ok()
            .and_then(|r| *r)
            .unwrap_or(EndReason::Finished)
    }
}

struct EndHandler {
    slot: Arc<Slot>,
    outbox: Arc<Outbox>,
    guild_id: u64,
    track: Track,
}

#[async_trait]
impl EventHandler for EndHandler {
    async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
        self.slot.ended.store(true, Ordering::SeqCst);
        if self.slot.silent.load(Ordering::SeqCst) {
            return None;
        }
        if !self.slot.end_sent.swap(true, Ordering::SeqCst) {
            let reason = self.slot.reason();
            self.outbox
                .send(messages::track_end(self.guild_id, &self.track, reason));
        }
        None
    }
}

struct ErrorHandler {
    slot: Arc<Slot>,
    outbox: Arc<Outbox>,
    guild_id: u64,
    track: Track,
}

#[async_trait]
impl EventHandler for ErrorHandler {
    async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
        self.slot.set_reason(EndReason::LoadFailed);
        self.slot.ended.store(true, Ordering::SeqCst);
        self.outbox.send(messages::track_exception(
            self.guild_id,
            &self.track,
            "Track playback failed",
        ));
        if !self.slot.end_sent.swap(true, Ordering::SeqCst) {
            self.outbox
                .send(messages::track_end(self.guild_id, &self.track, EndReason::LoadFailed));
        }
        None
    }
}

/// One HTTP client for every track, so connections are pooled across players.
fn http_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent("lavalink-rs/4.0")
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
        })
        .clone()
}

pub struct Player {
    guild_id: u64,
    user_id: u64,
    driver: Driver,
    outbox: Arc<Outbox>,
    voice: VoiceState,
    connected: bool,
    track: Option<Track>,
    handle: Option<TrackHandle>,
    slot: Option<Arc<Slot>>,
    mode: Mode,
    /// The position playback was last set to, in milliseconds. Used while
    /// disconnected, when Songbird does not advance the track.
    base_ms: i64,
    /// Resolved stream, cached as (identifier, spec). Seeks and filter
    /// changes reuse it, so they do not call yt-dlp again.
    stream: Option<(String, StreamSpec)>,
    /// Filter chain the current playback was started with.
    chain: Option<String>,
    pub volume: i32,
    pub paused: bool,
    pub filters: Filters,
    pub end_time: Option<i64>,
}

impl Player {
    pub fn new(guild_id: u64, user_id: u64, outbox: Arc<Outbox>) -> Self {
        Self {
            guild_id,
            user_id,
            driver: Driver::new(songbird::Config::default()),
            outbox,
            voice: VoiceState::default(),
            connected: false,
            track: None,
            handle: None,
            slot: None,
            mode: Mode::Direct,
            base_ms: 0,
            stream: None,
            chain: None,
            volume: 100,
            paused: false,
            filters: Filters::default(),
            end_time: None,
        }
    }

    /// Clears the track if Songbird reported it ended. Call before reading state.
    pub fn sync(&mut self) {
        let ended = self
            .slot
            .as_ref()
            .map(|slot| slot.ended.load(Ordering::SeqCst))
            .unwrap_or(false);
        if ended {
            self.clear_track();
        }
    }

    pub fn has_track(&self) -> bool {
        self.track.is_some()
    }

    pub fn is_playing(&self) -> bool {
        self.track.is_some() && !self.paused
    }

    /// Current position in milliseconds.
    ///
    /// Songbird advances a track only while the voice connection is live, and
    /// it answers `get_info` only then. So when disconnected the last known
    /// position is reported, and otherwise the query is bounded by a timeout.
    pub async fn position_ms(&self) -> i64 {
        let Some(handle) = &self.handle else {
            return 0;
        };
        if !self.connected {
            return self.base_ms;
        }
        match tokio::time::timeout(POSITION_TIMEOUT, handle.get_info()).await {
            Ok(Ok(state)) => {
                let played = state.position.as_millis() as i64;
                match self.mode {
                    // ffmpeg output starts at base_ms, so its clock is relative.
                    Mode::Ffmpeg => self.base_ms + played,
                    // Songbird's clock for a seeked track is already absolute.
                    Mode::Direct => played,
                }
            }
            _ => self.base_ms,
        }
    }

    pub fn state(&self, position_ms: i64) -> PlayerState {
        PlayerState {
            time: now_ms(),
            position: position_ms,
            connected: self.connected,
            ping: -1,
        }
    }

    pub fn view(&self, position_ms: i64) -> PlayerView {
        PlayerView {
            guild_id: self.guild_id.to_string(),
            track: self.track.clone(),
            volume: self.volume,
            paused: self.paused,
            state: self.state(position_ms),
            voice: self.voice.clone(),
            filters: self.filters.clone(),
        }
    }

    /// Joins or moves the voice connection using the credentials from Discord.
    pub async fn connect(&mut self, voice: VoiceState) -> Result<(), String> {
        let guild = NonZeroU64::new(self.guild_id).ok_or("invalid guild id")?;
        let channel = voice
            .channel_id
            .as_deref()
            .and_then(nonzero)
            .ok_or("invalid channelId")?;
        let user = NonZeroU64::new(self.user_id).ok_or("invalid user id")?;

        let info = ConnectionInfo {
            channel_id: ChannelId(channel),
            endpoint: voice.endpoint.clone(),
            guild_id: GuildId(guild),
            session_id: voice.session_id.clone(),
            token: voice.token.clone(),
            user_id: UserId(user),
        };

        match tokio::time::timeout(VOICE_CONNECT_TIMEOUT, self.driver.connect(info)).await {
            Ok(Ok(())) => {
                self.voice = voice;
                self.connected = true;
                Ok(())
            }
            Ok(Err(e)) => Err(format!("voice connection failed: {e}")),
            Err(_) => Err("voice connection timed out".to_string()),
        }
    }

    /// Starts a new track. Emits `TrackStartEvent`, and a `TrackEndEvent` for
    /// any track it replaces.
    pub async fn play_new(
        &mut self,
        node: &NodeConfig,
        info: TrackInfo,
        start_ms: i64,
        user_data: Option<Value>,
    ) {
        // A new identifier needs a fresh stream, so drop the cache first.
        self.stream = None;
        self.switch(node, info, start_ms, true, user_data).await;
    }

    /// Stops the current track with the given reason.
    pub fn stop_track(&mut self, reason: EndReason) {
        self.halt(Some(reason));
    }

    /// Moves playback to `position_ms`. Direct tracks seek natively. ffmpeg
    /// tracks restart silently at the new position.
    pub async fn seek(&mut self, node: &NodeConfig, position_ms: i64) {
        self.sync();
        let position_ms = position_ms.max(0);
        let Some(info) = self.track.as_ref().map(|t| t.info.clone()) else {
            return;
        };
        match (self.mode, &self.handle) {
            (Mode::Direct, Some(handle)) => {
                let _ = handle.seek(Duration::from_millis(position_ms as u64));
                self.base_ms = position_ms;
            }
            _ => self.switch(node, info, position_ms, false, None).await,
        }
    }

    /// Applies changed filters. Restarts the current track at its position
    /// if the filter chain changed. Volume alone never restarts.
    pub async fn refresh_filters(&mut self, node: &NodeConfig) {
        self.sync();
        self.apply_volume();
        let Some(info) = self.track.as_ref().map(|t| t.info.clone()) else {
            return;
        };
        let chain = audio_chain::build(&self.filters, |name| node.filter_enabled(name));
        if chain != self.chain {
            let position = self.position_ms().await;
            self.switch(node, info, position, false, None).await;
        }
    }

    /// Ends the track when its position reaches `end_time`.
    pub async fn check_end_time(&mut self) {
        self.sync();
        if let Some(end) = self.end_time {
            if self.handle.is_some() && self.position_ms().await >= end {
                self.stop_track(EndReason::Finished);
            }
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if let Some(handle) = &self.handle {
            let _ = if paused { handle.pause() } else { handle.play() };
        }
    }

    pub fn apply_volume(&self) {
        if let Some(handle) = &self.handle {
            let _ = handle.set_volume(self.effective_volume());
        }
    }

    /// Stops the track, sends `TrackEndEvent(cleanup)`, and leaves voice.
    pub fn destroy(&mut self) {
        self.stop_track(EndReason::Cleanup);
        self.driver.leave();
        self.connected = false;
    }

    fn effective_volume(&self) -> f32 {
        (self.volume as f32 / 100.0) * self.filters.volume.unwrap_or(1.0)
    }

    fn clear_track(&mut self) {
        self.track = None;
        self.handle = None;
        self.slot = None;
        self.base_ms = 0;
    }

    /// Stops the current handle. With `Some(reason)` the end is reported.
    /// With `None` the end is silent, for restarts.
    ///
    /// Explicit stops send `TrackEndEvent` right away. Songbird only fires its
    /// own end event from the mixer, which does not run without a voice
    /// connection. The shared `end_sent` flag stops a later duplicate.
    fn halt(&mut self, reason: Option<EndReason>) {
        let track = self.track.take();
        if let (Some(handle), Some(slot)) = (self.handle.take(), self.slot.take()) {
            if !slot.ended.load(Ordering::SeqCst) {
                match reason {
                    Some(reason) => {
                        slot.set_reason(reason);
                        if !slot.end_sent.swap(true, Ordering::SeqCst) {
                            if let Some(track) = &track {
                                self.outbox
                                    .send(messages::track_end(self.guild_id, track, reason));
                            }
                        }
                    }
                    None => slot.silent.store(true, Ordering::SeqCst),
                }
                let _ = handle.stop();
            }
        }
        self.base_ms = 0;
    }

    /// Replaces the current playback with `info` starting at `start_ms`.
    /// `announce` is true for a new track and false for a silent restart.
    async fn switch(
        &mut self,
        node: &NodeConfig,
        info: TrackInfo,
        start_ms: i64,
        announce: bool,
        user_data: Option<Value>,
    ) {
        // Keep the caller's user data, or carry over the current track's on a restart.
        let user_data = user_data.or_else(|| self.track.as_ref().map(|t| t.user_data.clone()));
        self.halt(if announce { Some(EndReason::Replaced) } else { None });

        let mut track = track_codec::make(info.clone());
        if let Some(user_data) = user_data {
            track.user_data = user_data;
        }

        let spec = match self.resolve(node, &info).await {
            Ok(spec) => spec,
            Err(message) => {
                self.report_failure(&track, &message);
                return;
            }
        };

        let chain = audio_chain::build(&self.filters, |name| node.filter_enabled(name));
        let (input, mode) = match chain.as_deref() {
            None => (make_direct_input(&spec), Mode::Direct),
            Some(chain) => match spawn_ffmpeg(node, &spec, start_ms, Some(chain)) {
                Ok(child) => (make_pipe_input(child), Mode::Ffmpeg),
                Err(e) => {
                    self.report_failure(&track, &format!("cannot start ffmpeg: {e}"));
                    return;
                }
            },
        };

        let handle = self.driver.play_only_input(input);
        let slot = Arc::new(Slot::default());

        let _ = handle.add_event(
            Event::Track(TrackEvent::End),
            EndHandler {
                slot: slot.clone(),
                outbox: self.outbox.clone(),
                guild_id: self.guild_id,
                track: track.clone(),
            },
        );
        let _ = handle.add_event(
            Event::Track(TrackEvent::Error),
            ErrorHandler {
                slot: slot.clone(),
                outbox: self.outbox.clone(),
                guild_id: self.guild_id,
                track: track.clone(),
            },
        );

        let _ = handle.set_volume(self.effective_volume());
        if self.paused {
            let _ = handle.pause();
        }
        // A direct track starts from the top, so ask Songbird to seek to the
        // requested position. ffmpeg already started at that offset.
        if mode == Mode::Direct && start_ms > 0 {
            let _ = handle.seek(Duration::from_millis(start_ms as u64));
        }

        self.track = Some(track.clone());
        self.handle = Some(handle);
        self.slot = Some(slot);
        self.mode = mode;
        self.base_ms = start_ms;
        self.chain = chain;

        if announce {
            self.outbox
                .send(messages::track_start(self.guild_id, &track));
        }
        debug!(guild = self.guild_id, start_ms, ?mode, "playback started");
    }

    async fn resolve(&mut self, node: &NodeConfig, info: &TrackInfo) -> Result<StreamSpec, String> {
        if let Some((identifier, spec)) = &self.stream {
            if identifier == &info.identifier {
                return Ok(spec.clone());
            }
        }
        let spec = sources::resolve_stream(node, info).await?;
        self.stream = Some((info.identifier.clone(), spec.clone()));
        Ok(spec)
    }

    fn report_failure(&mut self, track: &Track, message: &str) {
        warn!(guild = self.guild_id, reason = message, "track failed to load");
        self.clear_track();
        self.outbox
            .send(messages::track_exception(self.guild_id, track, message));
        self.outbox
            .send(messages::track_end(self.guild_id, track, EndReason::LoadFailed));
    }
}

fn nonzero(text: &str) -> Option<NonZeroU64> {
    text.trim().parse::<u64>().ok().and_then(NonZeroU64::new)
}

/// Builds Songbird's HTTP input for direct playback. Songbird streams the
/// bytes and decodes them in-process.
fn make_direct_input(spec: &StreamSpec) -> Input {
    let mut headers = HeaderMap::new();
    for (name, value) in &spec.headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    }
    let mut request = HttpRequest::new_with_headers(http_client(), spec.url.clone(), headers);
    request.content_length = spec.content_length;
    request.into()
}

/// Starts ffmpeg, which applies the filter chain and writes headerless
/// 48 kHz stereo f32 PCM to stdout.
fn spawn_ffmpeg(
    node: &NodeConfig,
    spec: &StreamSpec,
    start_ms: i64,
    chain: Option<&str>,
) -> std::io::Result<Child> {
    let mut command = Command::new(&node.ffmpeg_path);
    command.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        // One decoder thread and a small probe keep each child's footprint low.
        "-threads",
        "1",
        "-probesize",
        "65536",
        "-analyzeduration",
        "0",
    ]);
    if start_ms > 0 {
        command.arg("-ss").arg(format!("{:.3}", start_ms as f64 / 1000.0));
    }
    if spec.url.starts_with("http") {
        command.args([
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_delay_max",
            "5",
        ]);
        if !spec.headers.is_empty() {
            let block: String = spec
                .headers
                .iter()
                .map(|(name, value)| format!("{name}: {value}\r\n"))
                .collect();
            command.arg("-headers").arg(block);
        }
    }
    command.arg("-i").arg(&spec.url).arg("-vn");
    if let Some(chain) = chain {
        command.arg("-af").arg(chain);
    }
    command
        .args(["-f", "f32le", "-ar"])
        .arg(SAMPLE_RATE.to_string())
        .args(["-ac"])
        .arg(CHANNELS.to_string())
        .arg("pipe:1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command.spawn()
}

/// Wraps the ffmpeg pipe as a Songbird input. Songbird owns the child and
/// kills it when the track is dropped.
fn make_pipe_input(child: Child) -> Input {
    let source = ReadOnlySource::new(ChildContainer::from(child));
    let raw = RawAdapter::new(source, SAMPLE_RATE, CHANNELS);
    Input::Live(
        LiveInput::Raw(AudioStream {
            input: Box::new(raw) as Box<dyn MediaSource>,
        }),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{fixture, serve_file, tone_wav};
    use songbird::input::codecs::{get_codec_registry, get_probe};

    /// Counts the frames Songbird decodes from an input.
    async fn count_frames(input: Input) -> u64 {
        let mut playable = input
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .expect("songbird must accept the input as playable");
        let parsed = playable.parsed_mut().expect("input must be parsed");
        let mut frames = 0u64;
        while let Ok(packet) = parsed.format.next_packet() {
            if let Ok(decoded) = parsed.decoder.decode(&packet) {
                frames += decoded.frames() as u64;
            }
        }
        frames
    }

    fn assert_frames(frames: u64, expected: u64, what: &str) {
        assert!(
            (frames as i64 - expected as i64).abs() < 4_800,
            "{what}: decoded {frames} frames, expected about {expected}"
        );
    }

    fn spec_for(url: String) -> StreamSpec {
        StreamSpec {
            url,
            headers: Vec::new(),
            content_length: None,
        }
    }

    /// Direct mode: Songbird's HTTP input decodes in-process, with no ffmpeg.
    /// Each container and codec the server supports is checked.
    #[tokio::test(flavor = "multi_thread")]
    async fn direct_input_decodes_common_formats() {
        let cases: &[(&str, &[&str])] = &[
            ("tone.wav", &["-c:a", "pcm_s16le"]),
            ("tone.mp3", &["-c:a", "libmp3lame"]),
            ("tone.flac", &["-c:a", "flac"]),
            ("tone.m4a", &["-c:a", "aac", "-b:a", "128k"]),
            ("tone.webm", &["-c:a", "libopus"]),
            ("tone.ogg", &["-c:a", "libopus"]),
        ];
        for (name, codec) in cases {
            let path = fixture(name, codec);
            let url = serve_file(&path);
            let frames = count_frames(make_direct_input(&spec_for(url))).await;
            assert_frames(frames, 96_000, name);
        }
    }

    /// ffmpeg mode: the pipe path that filter chains use.
    #[tokio::test(flavor = "multi_thread")]
    async fn ffmpeg_pipe_decodes_the_whole_tone() {
        let node = NodeConfig::default();
        let path = tone_wav();
        let spec = spec_for(path.to_str().unwrap().to_string());
        let child = spawn_ffmpeg(&node, &spec, 0, None).expect("ffmpeg must spawn");
        let frames = count_frames(make_pipe_input(child)).await;
        assert_frames(frames, 2 * 48_000, "ffmpeg pipe");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ffmpeg_seek_skips_the_leading_audio() {
        let node = NodeConfig::default();
        let path = tone_wav();
        let spec = spec_for(path.to_str().unwrap().to_string());
        let child = spawn_ffmpeg(&node, &spec, 1_000, None).expect("ffmpeg must spawn");
        let frames = count_frames(make_pipe_input(child)).await;
        assert_frames(frames, 48_000, "ffmpeg seek to 1s");
    }
}
