# Music Assistant for Ballista (`MASS`)

![Music Assistant for Ballista](assets/thumbnail.png)

Connect directly to your **Music Assistant (v2+)** server natively in Rust to manage your playlists, favorite music, and players with real-time WebSocket updates — zero Python runtime required.

---

## Features

- **Real-Time WebSocket Sync (`/ws`)**: Instant live playback state, track/artist metadata, album art, and volume updates across all keys and Stream Deck + dials.
- **Native `200×100` Stream Deck + Dial Cards**: Custom Midnight-themed **Now Playing & Volume** and **Volume / Mute** cards with rounded album art, status badges, and live volume bars.
- **Touchscreen Hit-Zones**: Tap left / center / right on the **Now Playing & Volume** LCD strip for **Previous / Play-Pause / Next**.
- **Full Transport, Volume & Playlist Suite (11 Actions)**:
  - **Now Playing & Volume** (`KEY · DIAL · TOUCHSCREEN`)
  - **Volume / Mute** (`KEY · DIAL`) · **Volume Up** (`KEY`) · **Volume Down** (`KEY`)
  - **Play / Pause** (`KEY · DIAL`) — live state-aware icon
  - **Play** (`KEY`) · **Pause** (`KEY`) · **Stop** (`KEY`) · **Next Track** (`KEY`) · **Previous Track** (`KEY`)
  - **Play Playlist** (`KEY`) — pick playlist, target player, and queue mode (`Replace / Next / Enqueue`) with live cover artwork rendered directly on the key.
- **Dual Authentication**: Long-Lived Access Token (recommended) or Username & Password exchange that automatically mints a persistent `Ballista` token.

---

## Building & Packaging Locally

```bash
./build-package.sh
```

Compiles the optimized release binary to `bin/linux-x86_64/ballista-mass` and creates a Ballista-ready zip archive at `dist/MASS-v1.0.0-linux-x86_64.zip` (installable via **Ballista → Plugin Store → Install Local → Install from ZIP**).

---

## License

GNU General Public License v3.0 or later (`GPL-3.0-or-later`). Copyright (c) 2026 oparada1988.
