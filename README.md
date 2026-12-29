# lavalink-rs

A Rust port of the Lavalink v4 audio node. It speaks the same REST and WebSocket
protocol, so Lavalink clients written against the v4 API should be able to connect to it.
Its purpose is a smaller memory footprint. Client compatibility has not been tested against any specific library.

## Build and run

    cargo build --release
    ./target/release/lavalink-rs              # reads application.yml in the working directory

Requirements at runtime:

- `yt-dlp` on PATH, for YouTube and SoundCloud (and `ytsearch:` / `scsearch:`).
- `ffmpeg` and `ffprobe` on PATH, for filter chains and HTTP stream probing.

Tests (need ffmpeg; they generate their fixtures under `target/test-audio`):

    cargo test

## Configuration

`application.yml`, same layout as Lavalink. Every key is optional and falls back to the default.

    server:
      port: 2333
      address: 0.0.0.0
    lavalink:
      server:
        password: "youshallnotpass"
        sources:
          youtube: true        # via yt-dlp
          soundcloud: true     # via yt-dlp
          http: true           # direct HTTP(S) URLs
        filters:
          karaoke: false       # disabled filters are rejected from chains
        playerUpdateInterval: 5
        ytDlpPath: yt-dlp
        ffmpegPath: ffmpeg
        ffprobePath: ffprobe

## How playback works

- Plain tracks use Songbird's in-process HTTP input. The audio is streamed and
  decoded inside the node. No child process is started.
- A track with an active filter chain uses one ffmpeg child process, which applies
  the filters and writes raw PCM to a pipe. The child is killed when the track ends.
- Seeks on plain tracks are native Songbird seeks. Seeks on filtered tracks restart
  ffmpeg at the new position.
- Stream URLs from yt-dlp are cached per player and resolved again when a new track starts.

## Supported

- REST: `/v4/loadtracks`, `/v4/decodetrack(s)`, `/v4/sessions/{id}` (PATCH),
  `/v4/sessions/{id}/players` (GET) and `/players/{guild}` (GET, PATCH, DELETE),
  `/v4/info`, `/v4/stats`, `/version`.
- WebSocket at `/v4/websocket`, with `Session-Id` resume and the `Session-Resumed` header.
- Events: `TrackStartEvent`, `TrackEndEvent` (finished, loadFailed, stopped, replaced,
  cleanup), `TrackExceptionEvent`, `PlayerUpdate`, `Stats`.
- Player updates: track, volume, pause, position, endTime, userData, noReplace, voice.
- Filters: volume, equalizer, timescale, tremolo, vibrato, rotation, channelMix, lowPass.
- Track sources: YouTube, SoundCloud, direct HTTP(S) audio. Formats decoded in-process
  for plain playback: WAV, MP3, FLAC, AAC in MP4/M4A, Opus and Vorbis in WebM/Ogg.

## Known gaps

- Filters: `karaoke` and `distortion` are not implemented. The equalizer, timescale,
  tremolo, vibrato, rotation, channelMix and lowPass filters are approximations built on ffmpeg
  audio filters and do not match Java Lavalink's output sample for sample.
- No route planner endpoints. No plugins. No `TrackStuckEvent` or `WebSocketClosedEvent`.
- Frame statistics are not reported (`frameStats` is null). `ping` is always -1.
- `ytmsearch:` is served by plain YouTube search, because yt-dlp has no YouTube Music search.
- Track tokens (`encoded`) are not compatible with Java Lavalink. A token from one node
  cannot be decoded by the other.
- YouTube and SoundCloud depend on yt-dlp, which must be kept up to date as those sites change.

## Memory

Measured on the build machine with the node running alone, playing a local 2 second file
with no voice connection (so no audio is pulled through the mixer):

| Scenario | Node RSS |
|---|---|
| Idle, no players | about 5 MB |
| 1 player playing | about 17 MB |
| 10 players playing | about 17.5 MB |
| 50 players playing | about 21 MB |

No ffmpeg child processes were running for plain playback. An earlier build that used
ffmpeg for every track measured about 47 MB per playing track (1 player 47 MB, 10 players
474 MB, 50 players 2371 MB, all in ffmpeg). The memory of a live voice connection and of
Songbird's audio buffers under real load has not been measured here.

A Java Lavalink baseline was not measured in this environment.
