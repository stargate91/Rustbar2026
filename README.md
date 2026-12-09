# rustbar2026

A fast, modular, foobar2000-inspired desktop audio player written in Rust. Built around a pure-Rust `egui` dockable workspace, a lock-free multi-threaded audio engine, SQLite library indexing, ReplayGain loudness management, and a foobar2000-compatible title formatting and query engine.

---

## Highlights

### Audio Engine & Bit-Perfect Output
- **Lock-free render pipeline**: Dedicated decoder and output manager threads communicating over an `rtrb` SPSC ring buffer (`f32` interleaved PCM) with atomic telemetry (`SharedPlaybackMetrics`) for zero-mutex UI metering.
- **Broad codec coverage**: Native decoding via `symphonia` (FLAC, MP3, Vorbis, AAC/M4A, ALAC, WAV, AIFF) plus bundled `opus-decoder`, with automatic streaming `ffmpeg` CLI fallback for additional containers and codecs (such as `.wv`, `.ape`, `.wma`, `.dsf`).
- **True gapless playback**: Next track is pre-opened and decoded ahead of end-of-stream for uninterrupted transitions, including sample-accurate CUE subsong start/end boundaries.
- **WASAPI Exclusive (Windows)**: Event-driven exclusive-mode backend that probes the track's native sample rate first (`Float32`, `Int24`, `Int16`) before falling back, eliminating OS mixer resampling when hardware supports it.
- **Cross-platform shared output**: `cpal` output host across Windows, Linux, and macOS with automatic silent fallback on headless hosts, plus `rubato` FFT resampling when device and source rates differ.

### Audiophile DSP & Analysis
- **BS2B Headphone Crossfeed**: Zero-coloration Bauer stereophonic-to-binaural filter (`CrossfeedDsp`) with adjustable cutoff frequency (200 - 1500 Hz), feed level (1.0 - 15.0 dB), and built-in Default / C.Moy / Jan Meier presets.
- **10-Band Equalizer & Preamp**: Stereo biquad peaking filters (`31.25 Hz` to `16 kHz`) with real-time coefficient updates and built-in presets (Flat, Rock, Bass Boost, Vocal).
- **Soft Peak Limiter**: Smooth `tanh`-knee limiter engaging above `-0.5 dBFS` to tame inter-sample and EQ/ReplayGain peaks without hard digital clipping.
- **EBU R128 ReplayGain Scanner**: Multi-track and album loudness/true-peak scanning via `ebur128`, storing results in SQLite and writing `REPLAYGAIN_*` tags directly back to non-CUE audio files.
- **ABX Blind Comparator**: Randomized A/B/X listening test window with p-value significance calculation and isolated playback state (does not alter active playlist selection, queue, or play counts).
- **32-Band Real-Time Spectrum & Waveform Seekbar**: `realfft`-powered logarithmic FFT spectrum analyzer and background-computed waveform peak cache stored in SQLite.

### Library, Playlists & Tag Tools
- **Fast SQLite Library (`WAL` mode)**: Parallel `rayon` directory scanning with `lofty` metadata extraction, automatic CUE sheet parsing + audio-file deduplication, and live filesystem watching via `notify`.
- **Track Statistics**: Persistent `play_count`, `added` timestamp (`%added%`), and `last_played` timestamp (`%last_played%`) with automatic idempotent SQLite schema migration.
- **Flexible Playlists**: Multiple playlist tabs, Autoplaylists powered by live filter queries (editable via context menu), column sorting, `Alt+Up`/`Alt+Down` keyboard reordering, mouse drag-and-drop row reordering, and Album List right-click actions (*Play*, *Send to Current Playlist*, *Add to Current Playlist*, *Send to New Playlist*).
- **Tagging & File Ops**: Inline Tag Properties editor, Masstagger (guess tags from filename patterns), File Operations (preview and rename/move files using Title Formatting patterns), and Batch Audio Converter (`ffmpeg` frontend for FLAC, WAV, MP3, Opus, AAC).

### Dockable UI & OS Integration
- **Modular Workspace (`egui_tiles` + `egui_table`)**: Dock, split, or tab panes (Album List, Playlist View, Track Properties, Artwork, Spectrum, Console), with persistent layout, column specs, DSP state, and theme presets (Dark, Light, Classic Foobar).
- **Inline `$rgb(r,g,b)` Styling**: Cached cell evaluation supporting inline ANSI/RGB color spans in playlist columns while keeping column sorting plain-text clean.
- **OS Media Controls & System Tray**: Native playback keys and metadata integration (SMTC / MPRIS / Now Playing via `souvlaki`) and minimize-to-tray support (`tray-icon`).

---

## Architecture

The codebase is organized as a Cargo workspace (Rust 2024 edition, MSRV `1.95`):

```text
rustbar2026/
├── apps/
│   └── rustbar/         # Native eframe desktop binary entrypoint
└── crates/
    ├── rb-core/         # Shared domain models (Track, Playlist, TagMap, PlaybackState, ReplayGain)
    ├── rb-titlefmt/     # foobar2000-style title formatting parser/evaluator & query engine
    ├── rb-library/      # SQLite persistence, parallel scanner, CUE parser, watcher, tag/file ops
    ├── rb-audio/        # Lock-free playback engine, WASAPI Exclusive, CPAL, FFmpeg fallback, DSP
    └── rb-ui/           # egui workspace, virtualized playlist table, modals, ABX, tray & OS media
```

---

## Title Formatting & Query Syntax

Playlist columns, status/title bars, and file-rename patterns support standard foobar2000 idioms:

- **Fields**: `%title%`, `%artist%`, `%album artist%`, `%album%`, `%date%`, `%tracknumber%`, `%discnumber%`, `%length%`, `%length_seconds%`, `%codec%`, `%bitrate%`, `%samplerate%`, `%channels%`, `%filename%`, `%filename_ext%`, `%directoryname%`, `%path%`, `%filesize%`, `%rating%`, `%play_count%`, `%added%`, `%last_played%`, `%replaygain_track_gain%`, `%replaygain_album_gain%`
- **Conditionals & Literals**: `[%album artist% - ]`, `'literal text'`
- **Functions**: `$if`, `$if2`, `$if3`, `$ifequal`, `$ifgreater`, `$iflonger`, `$and`, `$or`, `$not`, `$num`, `$pad`, `$pad_right`, `$left`, `$right`, `$len`, `$lower`, `$upper`, `$trim`, `$replace`, `$strcmp`, `$stricmp`, `$strstr`, `$add`, `$sub`, `$mul`, `$div`, `$meta`, `$meta_sep`, `$swapprefix`, `$rgb(r,g,b)` / `$rgb()`
- **Search / Autoplaylist Queries**: `%genre% HAS Rock AND %rating% GREATER 3`, `NOT %album% MISSING`, with `PRESENT`, `MISSING`, `IS`, `HAS`, `GREATER`, `LESS`, `EQUAL`, `AND`, `OR`, `NOT`

Example colored column pattern:

```text
[%album artist% - ]$rgb(140,200,255)$if2(%title%,%filename%)$rgb()[ '('%date%')']
```

---

## Building & Running

### Prerequisites
- Rust toolchain `1.95` or newer (2024 edition)
- Optional: `ffmpeg` available on `PATH` for Batch Converter exports and fallback decoding of Symphonia-unsupported formats

### Commands

```bash
# Run in release mode
cargo run --release -p rustbar

# Build optimized binary
cargo build --release -p rustbar

# Run strict workspace lints and unit tests
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

---

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Space` | Play / Pause |
| `Enter` | Play selected track |
| `Delete` | Remove selected tracks from manual playlist |
| `Ctrl+F` | Focus filter / query input |
| `Ctrl+J` | Jump to currently playing track |
| `Ctrl+A` | Select all visible tracks |
| `Up` / `Down` | Move selection |
| `Alt+Up` / `Alt+Down` | Reorder selected track in manual playlist |

---

## License

Dual-licensed under `MIT OR Apache-2.0`.

