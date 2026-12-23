# island

A Dynamic Island-style companion for Windows: a compact, always-on-top pill
that shows what is playing, and a fullscreen motion surface for synced lyrics
and audio-reactive backdrops.

It talks to whatever media app Windows knows about through SMTC (System Media
Transport Controls) - Spotify, Chrome, Edge, VLC and friends - and fetches
synced lyrics from LRCLIB. No OAuth, no account, no async runtime, no TLS
stack of its own: the whole app is a small Win32/WinRT Rust binary.

## Screenshots

The fullscreen lyric surface in eleven of the twelve built-in themes (plus
Album Art · Liquid Prism on a second track):

| | |
| :---: | :---: |
| ![Blurry · Riso Halftone](docs/screenshots/blurry-riso-halftone.png) | ![ASCII · Night](docs/screenshots/ascii-night.png) |
| **Blurry · Riso Halftone** | **ASCII · Night** |
| ![Tide · Liquid Beats](docs/screenshots/tide-liquid-beats.png) | ![Speaker Liquid](docs/screenshots/speaker-liquid.png) |
| **Tide · Liquid Beats** | **Speaker Liquid** |
| ![Smoke Ring](docs/screenshots/smoke-ring.png) | ![Chromatic ASCII · Velvet Horizon](docs/screenshots/chromatic-ascii-velvet-horizon.png) |
| **Smoke Ring** | **Chromatic ASCII · Velvet Horizon** |
| ![Prismatic Silk](docs/screenshots/prismatic-silk.png) | ![Caesar Burgundy Silk](docs/screenshots/caesar-burgundy-silk.png) |
| **Prismatic Silk** | **Caesar Burgundy Silk** |
| ![Painted Sky · Starlight Clouds](docs/screenshots/painted-sky-starlight-clouds.png) | ![Album Art · Liquid Prism](docs/screenshots/album-art-liquid-prism-alors-on.png) |
| **Painted Sky · Starlight Clouds** | **Album Art · Liquid Prism** |
| ![Album Art · Liquid Prism](docs/screenshots/album-art-liquid-prism-pump-it.png) | ![Nordic Aurora Veil](docs/screenshots/nordic-aurora-veil.png) |
| **Album Art · Liquid Prism** | **Nordic Aurora Veil** |

## Features

- **12 named themes** (`0..=11`), cycled with `T`:

  | # | Theme |
  | --- | --- |
  | 0 | Blurry · Riso Halftone |
  | 1 | ASCII · Night |
  | 2 | Tide · Liquid Beats |
  | 3 | Speaker Liquid |
  | 4 | Smoke Ring |
  | 5 | Chromatic ASCII · Velvet Horizon |
  | 6 | Prismatic Silk |
  | 7 | Caesar Burgundy Silk |
  | 8 | Painted Sky · Starlight Clouds |
  | 9 | Album Art · Liquid Prism |
  | 10 | Drifting Lantern Mist |
  | 11 | Nordic Aurora Veil |
- **6-band audio reactivity** from WASAPI loopback capture: Kick, Bass,
  Guitar, Vocal, Violin and Hats drive the animated looks.
- **SMTC media integration**: track, artist, album, elapsed/end time, play
  state and transport commands, from any app Windows exposes.
- **SMTC album art** on the island, in the fullscreen looks and as the palette
  source for the compact surface.
- **LRCLIB lyrics**: synced and word-synced documents when the record has
  them, cached on disk and in memory, with per-recording user offsets when a
  line runs early or late.
- **D3D11 + Direct2D** fullscreen presenter with an automatic **GDI fallback**
  (and a forced one via `ISLAND_FORCE_GDI=1`).

## Quick Start

- **Run it:** `island.exe` on Windows 10 or 11. It is a single portable
  binary - no installer, no account, no login.
- **It works out of the box** with any player Windows knows about - Spotify,
  Chrome, Edge, VLC and the rest - through SMTC. Nothing to configure.
- **Reveal it** by hovering the top-centre edge of the screen, or press
  `Ctrl+Alt+Space`. Click the card to expand or collapse it, and click the
  lyric band while expanded to open the fullscreen surface. `Esc` closes it,
  `T` cycles themes.
- **Tray icon:** left click shows the island, right click opens the menu
  (play/pause, lyric offset, start with Windows, quit).

### Privacy & local-only audio

- The 6-band audio analysis runs on **WASAPI loopback on your PC**. The audio
  itself never leaves the machine.
- Only track metadata (artist, title, album, duration) is sent to **LRCLIB**,
  and only to fetch lyrics for the current track.
- Settings and the lyric cache live in `%LOCALAPPDATA%\island\` - nothing
  else is written.

## Controls

| Input | Action |
| --- | --- |
| Hover the top-centre edge (120x3 strip) | Reveal the island |
| `Ctrl+Alt+Space` | Reveal, or expand/collapse the card |
| Click the card | Expand / collapse |
| Click the lyric band (expanded) | Open the fullscreen surface |
| `Esc` | Close fullscreen / hide |
| `T` | Next theme |
| `M` | Toggle timing mode (line / forced words) |
| `H` | Hide or show the control bar |
| `[` / `]` | Nudge this recording's lyric offset by 25 ms |
| Tray icon (left / right click) | Show the island / open the menu |

The tray menu also carries play/pause, the +/- lyric offset entries (with a
reset), a lyrics refresh, start-with-Windows and quit.

## Performance Report

Measured on `target\release\island.exe` (build `0.1.0+cfc4e54`,
912,896 bytes) on the test machine listed below, with `ISLAND_TRACE=1` and
the Windows performance counters.

### Why Rust + native Win32 / D3D11

- **No Electron, no Chromium, no WebView.** Plain Win32 windows painted with
  Direct2D; the fullscreen motion surface is a D3D11 presenter with an
  automatic GDI fallback.
- **No async runtime and no bundled TLS stack.** Media comes from SMTC
  (WinRT), the 6-band audio from WASAPI loopback, and lyrics from LRCLIB over
  WinHTTP with the system certificate store.
- **One small binary:** 912,896 bytes (891.5 KiB), release profile with fat
  LTO, `panic = "abort"` and stripped symbols.
- **Parked**, it uses no measurable CPU and holds 26.3-31.7 MB working set /
  5.05-6.00 MB private bytes.

### Resource footprint & latency

| Mode | RAM (private / working set) | CPU | GPU | Frame time (p50 / p99) |
| --- | --- | --- | --- | --- |
| Parked / idle (hidden, no timers) | 5.05-6.00 MB / 26.3-31.7 MB | 0 % (< 1 ms CPU in 10 s) | 0 % | - |
| Mini island (`--demo`, settled) | 3.50-3.65 MB / 15.22-15.26 MB | 0 % (< 1 ms CPU in 10 s) | 0 % | - |
| Mini island, card open (`--selftest`) | 14.39 MB / 23.53 MB | 79.2 % of one core over the 2.6 s run | 0 % | paint avg 3.91 / worst 16.43 ms |
| Fullscreen D3D11 (`--demo --fullscreen-preview`) | 36.3 MB / 45.8 MB | 7.9 % avg of one core | 49.6-57.3 % (3D engine) | 6.92-6.98 ms (11 themes, 144 Hz) / 13.92 ms (Album Art); p99 avg 16.35 ms |
| Fullscreen GDI fallback (`ISLAND_FORCE_GDI=1`) | 11.4 MB / 24.9 MB | 50.4 % of one core | 0 % | 11.47-11.97 / 13.44-20.26 ms |

- Parked and mini-island CPU are steady-state: the process warms up for 4 s
  first, then is sampled for 10 s with no interaction and no repaints.
  `--selftest --idle 10000` reports 1.250 % / 1.719 % of one core for its
  parked window, which starts at first frame rather than after warm-up.
- Frame times are the app's own 120-frame `FrameRing` windows. On the 144 Hz
  display Album Art runs at p50 13.92 ms (13.88-13.95 across 97 windows); the
  other 11 themes at 6.92-6.98 ms.
- Album Art's p99 averaged 16.35 ms over those 97 windows; the five worst
  windows were 23.96, 34.32, 38.76, 44.60 and 54.75 ms.
- GPU is `\GPU Engine(*pid_<PID>*)\Utilization Percentage` on the 3D engine,
  measured at **1080p 144 Hz on the display-attached AMD Radeon(TM)
  Graphics** (the laptop also has an RTX 3050, but Windows rendered on the
  iGPU driving the display). Sustained samples were 49.6-57.3 %, peaking at
  72.1 % on theme switches. Total system CPU averaged 7.5 % during the D3D11
  run and 10.9 % during the GDI run.
- Fullscreen D3D11 peaked at 55.7 MB working set / 43.3 MB private bytes
  during shader prewarm; GDI peaked at 24.92 MB / 11.48 MB.
- Album Art uses 14 bilinear texture taps per pixel, down from 54.

### Startup & one-time shader prewarm

- **Release binary:** 912,896 bytes.
- **Cold start -> first island frame:** 41-57 ms (7 runs); first fullscreen
  paint 94.2 ms.
- Shaders are compiled at every launch, in the background, **~2.17 s in
  total**: the 12 theme pixel shaders take 2,144.3 ms (47.1-586.4 ms each,
  152,448 B of DXBC), and 2,170.4 ms / 154,580 B including the three shared
  shaders.

<details>
<summary>Per-theme DXBC size and compile time</summary>

| Theme | DXBC | Compile |
| --- | --- | --- |
| 0 Blurry · Riso Halftone | 4,592 B | 65.0 ms |
| 1 ASCII · Night | 4,188 B | 47.1 ms |
| 2 Tide · Liquid Beats | 7,844 B | 79.2 ms |
| 3 Speaker Liquid | 15,868 B | 140.2 ms |
| 4 Smoke Ring | 11,888 B | 114.2 ms |
| 5 Chromatic ASCII · Velvet Horizon | 10,532 B | 118.1 ms |
| 6 Prismatic Silk | 9,296 B | 73.6 ms |
| 7 Caesar Burgundy Silk | 7,160 B | 57.2 ms |
| 8 Painted Sky · Starlight Clouds | 20,684 B | 215.5 ms |
| 9 Album Art · Liquid Prism | 15,524 B | 286.6 ms |
| 10 Drifting Lantern Mist | 27,588 B | 586.4 ms |
| 11 Nordic Aurora Veil | 17,284 B | 361.2 ms |

</details>

### Lyrics

- **Disk cache hit:** 65.3-67.8 ms end to end.
- **Cold LRCLIB fetch:** 468 ms for the HTTP request (551.9 ms end to end).
- The **in-memory 32-track LRU cache** restores recently played tracks
  instantaneously.

### Test environment & reproducibility

- **CPU:** AMD Ryzen 5 5600H, 6 cores / 12 threads
- **RAM:** 15.3 GB
- **GPU:** AMD Radeon(TM) Graphics (display adapter, 1920x1080 @ 144 Hz) and
  NVIDIA GeForce RTX 3050 Laptop GPU
- **OS:** Windows 11 Home Single Language, 10.0.26300

```powershell
cargo build --release
$env:ISLAND_TRACE="1"; .\target\release\island.exe --selftest --idle 3000
.\target\release\island.exe --demo --fullscreen-preview
$env:ISLAND_FORCE_GDI="1"; .\target\release\island.exe --demo --fullscreen-preview
```

## Building from Source & CLI Reference

### Requirements

- Windows 10 or 11.
- Rust **1.82** or newer (`rust-version` in `Cargo.toml`).
- Optional: the Windows SDK's `rc.exe`, only to embed the exe icon. Without it
  the build prints a warning and produces an iconless - fully working -
  executable.

### Build, test, run

```powershell
cargo build --release        # target\release\island.exe
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

For the development loop there is `scripts\dev.ps1`: it builds, stops the
previous dev instance, copies the binary to a separate runtime folder (a
running exe cannot be overwritten by the linker) and restarts it, then verifies
that the running build id is the one just built.

```powershell
.\scripts\dev.ps1           # build + restart
.\scripts\dev.ps1 -NoBuild  # restart the existing copy
.\scripts\dev.ps1 -NoStart  # build + copy only
```

### Command line

Run with no arguments to start the island. Everything else is a diagnostic,
a measurement or a one-shot mode:

```
--selftest [--hold MS] [--idle MS] [--live]   scripted open/hold/close run; --idle
                                             also measures parked CPU, --live
                                             uses the real player instead of the demo
--demo                                       fixed demo track
--probe MS                                   drive real frames, seek once, report pixels
--fullscreen-preview                         open the fullscreen surface immediately
--lyrics-file PATH                           use a local .lrc instead of the network
--lyric-offset MS                            global lyric offset (positive = earlier)
--lyric-script latin|native|any              preferred lyric script
--lyrics                                     query lyrics for what is playing
--lyrics-for "artist|title|seconds|album"     query lyrics for an arbitrary track
--lyrics-refresh                             bypass the lyric cache for this query
--lyrics-import PATH                         install a corrected document for the
                                             --lyrics / --lyrics-for track
--sessions                                   list every SMTC session Windows knows
--print-track [--follow SECS]                 what Windows says is playing, then exit
--version | -V, --build-id, --diagnostics     build identity and environment
--autostart on|off                           set or clear the login entry
--record-playback PATH [--duration SECS]      record SMTC readings to a file
--replay-playback PATH [--out PATH]           replay and compare them deterministically
```

### Environment variables

| Variable | Effect |
| --- | --- |
| `ISLAND_TRACE=1` | Narrate state transitions and frame timings on stderr |
| `ISLAND_FORCE_GDI=1` | Force the GDI painter instead of the D3D11 presenter |
| `ISLAND_WORD_SYNTH=0` | Disable forced-word synthesis for line-timed lyrics |
| `ISLAND_LYRIC_OFFSET_MS=MS` | Global lyric offset, same sign as `--lyric-offset` |
| `ISLAND_LYRIC_SCRIPT=latin\|native\|any` | Preferred lyric script |
| `ISLAND_DEMO_ADVANCE=1` | Let the demo source's position advance at 1x wall clock |

### Files it writes

Everything lives under `%LOCALAPPDATA%\island\`:

- `settings.json` - the persisted theme and timing mode.
- `lyrics\` - cached lyric documents (one file per recording, length and
  script), plus `offsets.txt` with the per-recording offsets.
- `lyrics\user\` - lyric corrections imported with `--lyrics-import`; these
  outlive the cache.

## License

MIT - see [LICENSE](LICENSE).
