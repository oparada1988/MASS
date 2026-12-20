mod mass_api;
mod protocol;
mod render;

use mass_api::{load_saved_config, save_config, MassClient, MassConfig, MassPlayer, MassPlaylist};
use protocol::{BridgeActionMeta, BridgeCommand, BridgeConfigRow, BridgeEvent, HostEmitter};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;

const PLUGIN_ID: &str = "com_oparada_MusicAssistant";
const PLUGIN_NAME: &str = "Music Assistant";

#[derive(Clone)]
struct SlotInstance {
    action_id: String,
    settings: HashMap<String, Value>,
}

struct PluginState {
    plugin_dir: PathBuf,
    data_dir: PathBuf,
    cache_dir: PathBuf,
    client: MassClient,
    players: Vec<MassPlayer>,
    playlists: Vec<MassPlaylist>,
    slots: HashMap<String, SlotInstance>,
    /// Global active default player chosen via `PlayerSelectorAction` (persisted in `config.json`).
    selected_player_id: Option<String>,
    /// Session cache of `playlist.uri -> track_count` fetched lazily for Playlist dials.
    playlist_track_counts: HashMap<String, usize>,
    playlist_track_fetches_in_flight: HashSet<String>,
    /// Per-slot browsed playlist index on `PlaylistAction` dials.
    dial_playlist_index: HashMap<String, usize>,
    /// Brief visual confirmation timer when a playlist is launched from a dial.
    dial_playlist_launched_until: HashMap<String, Instant>,
    /// Per-slot browsed player index on `PlayerSelectorAction` dials.
    dial_player_index: HashMap<String, usize>,
    connection_status: String,
    login_status: String,
    draft_username: String,
    draft_password: String,
}

impl PluginState {
    fn resolve_asset(&self, filename: &str) -> Option<String> {
        let p = self.plugin_dir.join("assets").join(filename);
        p.is_file().then(|| p.to_string_lossy().to_string())
    }

    fn resolve_key_icon(&self, svg_name: &str, legacy_png: &str) -> Option<String> {
        self.resolve_asset(&format!("icons/{svg_name}"))
            .or_else(|| self.resolve_asset(legacy_png))
    }

    fn resolve_player<'a>(&'a self, settings: &HashMap<String, Value>) -> Option<&'a MassPlayer> {
        resolve_player_from_list(&self.players, settings, self.selected_player_id.as_deref())
    }

    fn selected_player_name(&self) -> Option<String> {
        let sid = self.selected_player_id.as_deref()?;
        self.players
            .iter()
            .find(|p| p.player_id == sid)
            .map(|p| p.name.clone())
    }

    fn build_action_metas(&self) -> Vec<BridgeActionMeta> {
        // Ballista Plugin Standard: use crisp monochrome symbolic icons in the Actions sidebar
        // (Freedesktop `-symbolic` names or custom `*-symbolic.svg` files).
        let play_pause_svg = self.resolve_asset("play-pause-symbolic.svg").unwrap_or_default();
        let player_select_svg = self.resolve_asset("player-select-symbolic.svg").unwrap_or_default();

        let specs = [
            ("NowPlayingAction", "Now Playing & Volume", "", "multimedia-player-symbolic", true, true, true),
            ("VolumeAction", "Volume / Mute", "", "audio-speakers-symbolic", true, true, false),
            ("VolumeUpAction", "Volume Up", "", "audio-volume-high-symbolic", true, false, false),
            ("VolumeDownAction", "Volume Down", "", "audio-volume-low-symbolic", true, false, false),
            ("PlayPauseAction", "Play / Pause", play_pause_svg.as_str(), "media-playback-start-symbolic", true, true, false),
            ("PlayAction", "Play", "", "media-playback-start-symbolic", true, false, false),
            ("PauseAction", "Pause", "", "media-playback-pause-symbolic", true, false, false),
            ("StopAction", "Stop", "", "media-playback-stop-symbolic", true, false, false),
            ("NextTrackAction", "Next Track", "", "media-skip-forward-symbolic", true, false, false),
            ("PreviousTrackAction", "Previous Track", "", "media-skip-backward-symbolic", true, false, false),
            ("PlaylistAction", "Play Playlist", "", "view-list-symbolic", true, true, false),
            ("PlayerSelectorAction", "Select Player", player_select_svg.as_str(), "audio-card-symbolic", false, true, false),
        ];

        specs
            .into_iter()
            .map(|(stem, name, sym_path, sym_name, k, d, t)| BridgeActionMeta {
                action_id: format!("{PLUGIN_ID}::{stem}"),
                action_name: name.to_string(),
                icon_path: sym_path.to_string(),
                icon_name: sym_name.to_string(),
                supports_key: k,
                supports_dial: d,
                supports_touchscreen: t,
            })
            .collect()
    }

    async fn build_plugin_settings_rows(&self) -> Vec<BridgeConfigRow> {
        let cfg = self.client.get_config().await;
        let mut rows = Vec::new();

        let mut url_row = BridgeConfigRow::new(0, "EntryRow", "Server URL");
        url_row.subtitle = "Music Assistant v2+ URL (e.g. http://192.168.1.100:8095)".into();
        url_row.text = cfg.server_url;
        rows.push(url_row);

        let mut token_row = BridgeConfigRow::new(1, "PasswordRow", "Long-Lived Access Token");
        token_row.subtitle = "Create in Music Assistant → Settings → Profile → Long-Lived Access Tokens".into();
        token_row.text = cfg.token;
        rows.push(token_row);

        let mut tls_row = BridgeConfigRow::new(2, "SwitchRow", "Allow Self-Signed HTTPS Certificates");
        tls_row.subtitle = "Recommended for local reverse proxies and homelab setups".into();
        tls_row.active = cfg.allow_insecure_tls;
        rows.push(tls_row);

        let mut test_row = BridgeConfigRow::new(3, "ButtonRow", "Connection Status");
        test_row.subtitle = self.connection_status.clone();
        test_row.button_label = "Test Connection".into();
        test_row.suggested = true;
        rows.push(test_row);

        let mut user_row = BridgeConfigRow::new(4, "EntryRow", "Username (Optional Token Generator)");
        user_row.subtitle = "Sign in with credentials to mint a persistent 'Ballista' token".into();
        user_row.text = self.draft_username.clone();
        rows.push(user_row);

        let mut pass_row = BridgeConfigRow::new(5, "PasswordRow", "Password");
        pass_row.text = self.draft_password.clone();
        rows.push(pass_row);

        let mut login_row = BridgeConfigRow::new(6, "ButtonRow", "Generate Access Token");
        login_row.subtitle = if self.login_status.is_empty() {
            "Exchanges credentials for a long-lived 'Ballista' token".into()
        } else {
            self.login_status.clone()
        };
        login_row.button_label = "Authenticate".into();
        rows.push(login_row);

        rows
    }

    fn build_action_config_rows(&self, slot: &str, inst: &SlotInstance) -> Vec<BridgeConfigRow> {
        let mut rows = Vec::new();
        let stem = action_stem(&inst.action_id);
        let on_dial = is_dial_slot(slot);

        // Dedicated inspector for the Player Selector dial action
        if stem == "PlayerSelectorAction" {
            let mut active_row = BridgeConfigRow::new(0, "ButtonRow", "Active Default Player");
            active_row.subtitle = match self.selected_player_name() {
                Some(name) => format!("Selected: {name} (used by all 'Auto' actions)"),
                None => "Auto (follows currently playing player)".into(),
            };
            active_row.button_label = "Reset to Auto".into();
            active_row.sensitive = self.selected_player_id.is_some();
            rows.push(active_row);

            let mut refresh_row = BridgeConfigRow::new(1, "ButtonRow", "Refresh Players");
            refresh_row.subtitle = format!("{} player(s) discovered", self.players.len());
            refresh_row.button_label = "Refresh".into();
            rows.push(refresh_row);
            return rows;
        }

        let current_pid = inst
            .settings
            .get("player_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        // Row 0: Target Player selector (common across all other actions)
        let mut player_row = BridgeConfigRow::new(0, "ComboRow", "Target Player");
        player_row.subtitle =
            "Choose a specific player or Auto to follow Select Player / active playback".into();
        if self.players.is_empty() {
            player_row.options = vec!["Auto (No players loaded yet)".into()];
            player_row.selected = 0;
        } else {
            let auto_lbl = match self.selected_player_name() {
                Some(name) => format!("Auto (Active: {name})"),
                None => "Auto (Active / First Player)".to_string(),
            };
            let mut opts = vec![auto_lbl];
            let mut sel = 0usize;
            for (i, p) in self.players.iter().enumerate() {
                opts.push(p.name.clone());
                if !current_pid.is_empty() && p.player_id == current_pid {
                    sel = i + 1;
                }
            }
            player_row.options = opts;
            player_row.selected = sel;
        }
        rows.push(player_row);

        match stem {
            "NowPlayingAction" | "VolumeAction" | "PlayPauseAction" | "VolumeUpAction" | "VolumeDownAction" => {
                let step_val = inst
                    .settings
                    .get("volume_step")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(5.0);
                let step_title = match stem {
                    "VolumeUpAction" | "VolumeDownAction" => "Volume Step (%)",
                    _ => "Dial Volume Step (%)",
                };
                let mut step_row = BridgeConfigRow::new(1, "SpinRow", step_title);
                step_row.subtitle = "Percentage change per press or rotary dial click".into();
                step_row.min = 1.0;
                step_row.max = 20.0;
                step_row.step = 1.0;
                step_row.value = step_val;
                rows.push(step_row);

                let mut refresh_row = BridgeConfigRow::new(2, "ButtonRow", "Refresh Players");
                refresh_row.subtitle = format!("{} player(s) discovered", self.players.len());
                refresh_row.button_label = "Refresh".into();
                rows.push(refresh_row);
            }
            "PlaylistAction" => {
                if !on_dial {
                    let current_uri = inst
                        .settings
                        .get("playlist_uri")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let mut pl_row = BridgeConfigRow::new(1, "ComboRow", "Select Playlist");
                    if self.playlists.is_empty() {
                        pl_row.options = vec!["No playlists loaded (click Refresh)".into()];
                        pl_row.selected = 0;
                        pl_row.sensitive = false;
                    } else {
                        let mut opts = Vec::with_capacity(self.playlists.len());
                        let mut sel = 0usize;
                        for (i, pl) in self.playlists.iter().enumerate() {
                            opts.push(pl.name.clone());
                            if !current_uri.is_empty() && pl.uri == current_uri {
                                sel = i;
                            }
                        }
                        pl_row.options = opts;
                        pl_row.selected = sel;
                    }
                    rows.push(pl_row);
                }

                let opt_str = inst
                    .settings
                    .get("queue_option")
                    .and_then(|v| v.as_str())
                    .unwrap_or("replace");
                let mut mode_row = BridgeConfigRow::new(2, "ComboRow", "Playback Mode");
                mode_row.options = vec![
                    "Play Now (Replace Queue)".into(),
                    "Play Next".into(),
                    "Enqueue (Add to End)".into(),
                ];
                mode_row.selected = match opt_str {
                    "next" => 1,
                    "add" => 2,
                    _ => 0,
                };
                rows.push(mode_row);

                if !on_dial {
                    let show_lbl = inst
                        .settings
                        .get("show_title_label")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    let mut lbl_row =
                        BridgeConfigRow::new(3, "SwitchRow", "Display Playlist Title Label");
                    lbl_row.subtitle = "Show the playlist title at the bottom of the key".into();
                    lbl_row.active = show_lbl;
                    rows.push(lbl_row);
                }

                let mut refresh_row = BridgeConfigRow::new(4, "ButtonRow", "Refresh Data");
                refresh_row.subtitle = format!(
                    "{} player(s) • {} playlist(s)",
                    self.players.len(),
                    self.playlists.len()
                );
                refresh_row.button_label = "Refresh".into();
                rows.push(refresh_row);
            }
            _ => {
                let mut refresh_row = BridgeConfigRow::new(1, "ButtonRow", "Refresh Players");
                refresh_row.subtitle = format!("{} player(s) discovered", self.players.len());
                refresh_row.button_label = "Refresh".into();
                rows.push(refresh_row);
            }
        }

        rows
    }
}

/// Resolves the effective target player:
/// 1. Explicit `player_id` configured in the action's Inspector dropdown (always pinned).
/// 2. Global `selected_player_id` set via the `Select Player` dial action (when action is on "Auto").
/// 3. Automatic fallback: first `playing` -> `paused` -> `available` -> first player.
fn resolve_player_from_list<'a>(
    players: &'a [MassPlayer],
    settings: &HashMap<String, Value>,
    selected_player_id: Option<&str>,
) -> Option<&'a MassPlayer> {
    let configured_id = settings
        .get("player_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !configured_id.is_empty() {
        if let Some(p) = players.iter().find(|p| p.player_id == configured_id) {
            return Some(p);
        }
    }
    if let Some(sid) = selected_player_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(p) = players.iter().find(|p| p.player_id == sid) {
            return Some(p);
        }
    }
    players
        .iter()
        .find(|p| p.available && p.state == "playing")
        .or_else(|| players.iter().find(|p| p.available && p.state == "paused"))
        .or_else(|| players.iter().find(|p| p.available))
        .or_else(|| players.first())
}

fn wrap_index(current: usize, delta: i32, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    ((current as i64 + delta as i64).rem_euclid(len as i64)) as usize
}

fn action_stem(action_id: &str) -> &str {
    action_id.rsplit("::").next().unwrap_or(action_id)
}

fn is_dial_slot(slot: &str) -> bool {
    let base = slot.rsplit("::").next().unwrap_or(slot);
    base.starts_with("dial_")
}

fn spawn_playlist_track_count_fetch(
    state: Arc<Mutex<PluginState>>,
    emitter: HostEmitter,
    slot: String,
    pl: MassPlaylist,
    rerender_slot: bool,
) {
    tokio::spawn(async move {
        let client = {
            let mut g = state.lock().await;
            if pl.track_count.is_some()
                || g.playlist_track_counts.contains_key(&pl.uri)
                || !g.playlist_track_fetches_in_flight.insert(pl.uri.clone())
            {
                return;
            }
            g.client.clone()
        };

        let count_opt = client.get_playlist_track_count(&pl).await;
        {
            let mut g = state.lock().await;
            g.playlist_track_fetches_in_flight.remove(&pl.uri);
            if let Some(n) = count_opt {
                g.playlist_track_counts.insert(pl.uri.clone(), n);
                if let Some(existing) = g.playlists.iter_mut().find(|x| x.uri == pl.uri) {
                    existing.track_count = Some(n);
                }
            }
        }
        if rerender_slot && count_opt.is_some() {
            render_slot(state, &emitter, &slot).await;
        }
    });
}

async fn render_slot(state: Arc<Mutex<PluginState>>, emitter: &HostEmitter, slot: &str) {
    let on_dial = is_dial_slot(slot);
    let snapshot = {
        let mut guard = state.lock().await;
        let Some(inst) = guard.slots.get(slot).cloned() else {
            return;
        };
        let player = guard.resolve_player(&inst.settings).cloned();
        let cache_dir = guard.cache_dir.clone();
        let client = guard.client.clone();
        let stem = action_stem(&inst.action_id).to_string();
        let icon_file = match stem.as_str() {
            "NowPlayingAction" => guard.resolve_key_icon("now-playing.svg", "now_playing.png"),
            "VolumeAction" => {
                if player.as_ref().map(|p| p.volume_muted).unwrap_or(false) {
                    guard.resolve_key_icon("volume-muted.svg", "mute.png")
                } else {
                    guard.resolve_key_icon("volume.svg", "volume.png")
                }
            }
            "VolumeUpAction" => guard.resolve_key_icon("volume-up.svg", "volume_up.png"),
            "VolumeDownAction" => guard.resolve_key_icon("volume-down.svg", "volume_down.png"),
            "PlayPauseAction" => match player.as_ref().map(|p| p.state.as_str()) {
                Some("playing") => guard.resolve_key_icon("pause.svg", "pause.png"),
                Some("paused") => guard.resolve_key_icon("play.svg", "play.png"),
                _ => guard.resolve_key_icon("play-pause.svg", "play_pause.png"),
            },
            "PlayAction" => guard.resolve_key_icon("play.svg", "play.png"),
            "PauseAction" => guard.resolve_key_icon("pause.svg", "pause.png"),
            "StopAction" => guard.resolve_key_icon("stop.svg", "stop.png"),
            "NextTrackAction" => guard.resolve_key_icon("next.svg", "next.png"),
            "PreviousTrackAction" => guard.resolve_key_icon("prev.svg", "prev.png"),
            "PlaylistAction" => guard.resolve_key_icon("playlist.svg", "playlist.png"),
            _ => None,
        };

        // Snapshot dial-browser state when needed
        let dial_playlist_data = if stem == "PlaylistAction" && on_dial {
            let total = guard.playlists.len();
            if total > 0 {
                let idx = guard
                    .dial_playlist_index
                    .get(slot)
                    .copied()
                    .unwrap_or(0)
                    .min(total - 1);
                let pl = guard.playlists[idx].clone();
                let count = pl
                    .track_count
                    .or_else(|| guard.playlist_track_counts.get(&pl.uri).copied());
                let neighbors = [
                    guard.playlists[(idx + 1) % total].clone(),
                    guard.playlists[(idx + total - 1) % total].clone(),
                ];
                let launched = guard
                    .dial_playlist_launched_until
                    .get(slot)
                    .map(|until| Instant::now() < *until)
                    .unwrap_or(false);
                Some((Some(pl), count, idx, total, neighbors, launched))
            } else {
                Some((None, None, 0, 0, [MassPlaylist::default(), MassPlaylist::default()], false))
            }
        } else {
            None
        };

        let dial_player_data = if stem == "PlayerSelectorAction" {
            let total = guard.players.len();
            if total > 0 {
                let idx = if let Some(&saved_idx) = guard.dial_player_index.get(slot) {
                    saved_idx.min(total - 1)
                } else {
                    let initial = guard
                        .selected_player_id
                        .as_deref()
                        .and_then(|sid| guard.players.iter().position(|p| p.player_id == sid))
                        .or_else(|| {
                            let empty = HashMap::new();
                            let auto_p = guard.resolve_player(&empty)?;
                            guard
                                .players
                                .iter()
                                .position(|p| p.player_id == auto_p.player_id)
                        })
                        .unwrap_or(0);
                    guard.dial_player_index.insert(slot.to_string(), initial);
                    initial
                };
                let browsed = guard.players[idx].clone();
                let is_active = if let Some(ref sid) = guard.selected_player_id {
                    browsed.player_id == *sid
                } else {
                    let empty = HashMap::new();
                    guard
                        .resolve_player(&empty)
                        .map(|ap| ap.player_id == browsed.player_id)
                        .unwrap_or(false)
                };
                Some((Some(browsed), is_active, idx, total))
            } else {
                Some((None, false, 0, 0))
            }
        } else {
            None
        };

        (
            inst,
            player,
            cache_dir,
            client,
            stem,
            icon_file,
            dial_playlist_data,
            dial_player_data,
        )
    };

    let (inst, player_opt, cache_dir, client, stem, icon_file, dial_playlist_data, dial_player_data) =
        snapshot;

    match stem.as_str() {
        "NowPlayingAction" => {
            let p = player_opt.unwrap_or_else(|| MassPlayer {
                name: "Music Assistant".into(),
                state: "idle".into(),
                volume_level: 0,
                ..Default::default()
            });
            let cover = match p.media_image_url.as_deref() {
                Some(url) => client.download_artwork(url).await,
                None => None,
            };
            if on_dial {
                if let Some(card) = render::render_now_playing_dial(
                    &cache_dir,
                    slot,
                    &p.name,
                    &p.media_title,
                    &p.media_artist,
                    &p.state,
                    p.volume_level,
                    p.volume_muted,
                    cover.as_deref(),
                ) {
                    emitter.set_media(slot, &card.to_string_lossy(), Some(1.0));
                    emitter.set_label(slot, "bottom", "", None);
                }
            } else {
                if let Some(c) = cover {
                    emitter.set_media(slot, &c.to_string_lossy(), Some(1.0));
                } else if let Some(ref ic) = icon_file {
                    emitter.set_media(slot, ic, Some(1.0));
                }
                let lbl = if !p.media_title.is_empty() {
                    p.media_title.chars().take(16).collect::<String>()
                } else {
                    "Now Playing".to_string()
                };
                emitter.set_label(slot, "bottom", &lbl, None);
            }
        }
        "VolumeAction" => {
            let p = player_opt.unwrap_or_else(|| MassPlayer {
                name: "Player".into(),
                volume_level: 50,
                ..Default::default()
            });
            if on_dial {
                if let Some(card) = render::render_volume_dial(
                    &cache_dir,
                    slot,
                    &p.name,
                    p.volume_level,
                    p.volume_muted,
                ) {
                    emitter.set_media(slot, &card.to_string_lossy(), Some(1.0));
                    emitter.set_label(slot, "bottom", "", None);
                }
            } else {
                if let Some(ref ic) = icon_file {
                    emitter.set_media(slot, ic, Some(1.0));
                }
                let lbl = if p.volume_muted {
                    "Muted".to_string()
                } else {
                    format!("{}%", p.volume_level)
                };
                emitter.set_label(slot, "bottom", &lbl, None);
            }
        }
        "VolumeUpAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Vol +", None);
        }
        "VolumeDownAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Vol -", None);
        }
        "PlayPauseAction" => {
            let p = player_opt.unwrap_or_else(|| MassPlayer {
                name: "Music Assistant".into(),
                state: "idle".into(),
                volume_level: 50,
                ..Default::default()
            });
            if on_dial {
                if let Some(card) = render::render_play_pause_dial(
                    &cache_dir,
                    slot,
                    &p.name,
                    &p.media_title,
                    &p.state,
                    p.volume_level,
                    p.volume_muted,
                ) {
                    emitter.set_media(slot, &card.to_string_lossy(), Some(1.0));
                    emitter.set_label(slot, "bottom", "", None);
                }
            } else {
                if let Some(ref ic) = icon_file {
                    emitter.set_media(slot, ic, Some(1.0));
                }
                let lbl = match p.state.as_str() {
                    "playing" => "Playing",
                    "paused" => "Paused",
                    _ => "Play/Pause",
                };
                emitter.set_label(slot, "bottom", lbl, None);
            }
        }
        "PlayAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Play", None);
        }
        "PauseAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Pause", None);
        }
        "StopAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Stop", None);
        }
        "NextTrackAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Next", None);
        }
        "PreviousTrackAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Previous", None);
        }
        "PlaylistAction" => {
            if on_dial {
                if let Some((pl_opt, count_opt, idx, total, neighbors, launched)) =
                    dial_playlist_data
                {
                    let target_player_name = player_opt
                        .as_ref()
                        .map(|p| p.name.as_str())
                        .unwrap_or("");
                    if let Some(pl) = pl_opt {
                        let cover = match pl.image_url.as_deref() {
                            Some(url) if !url.is_empty() => client.download_artwork(url).await,
                            _ => None,
                        };
                        if let Some(card) = render::render_playlist_dial(
                            &cache_dir,
                            slot,
                            &pl.name,
                            count_opt,
                            idx + 1,
                            total,
                            target_player_name,
                            launched,
                            cover.as_deref(),
                        ) {
                            emitter.set_media(slot, &card.to_string_lossy(), Some(1.0));
                            emitter.set_label(slot, "bottom", "", None);
                        }
                        // Lazily fetch & cache track count for active playlist and prefetch neighbors
                        if count_opt.is_none() {
                            spawn_playlist_track_count_fetch(
                                state.clone(),
                                emitter.clone(),
                                slot.to_string(),
                                pl,
                                true,
                            );
                        }
                        if total > 1 {
                            for nb in neighbors {
                                if !nb.uri.is_empty() {
                                    spawn_playlist_track_count_fetch(
                                        state.clone(),
                                        emitter.clone(),
                                        slot.to_string(),
                                        nb.clone(),
                                        false,
                                    );
                                    if let Some(url) = nb.image_url {
                                        let c_bg = client.clone();
                                        tokio::spawn(async move {
                                            let _ = c_bg.download_artwork(&url).await;
                                        });
                                    }
                                }
                            }
                        }
                    } else if let Some(card) = render::render_playlist_dial(
                        &cache_dir,
                        slot,
                        "No Playlists",
                        None,
                        0,
                        0,
                        target_player_name,
                        false,
                        None,
                    ) {
                        emitter.set_media(slot, &card.to_string_lossy(), Some(1.0));
                        emitter.set_label(slot, "bottom", "", None);
                    }
                }
            } else {
                // Key mode remains completely unchanged (single configured playlist)
                let pl_name = inst
                    .settings
                    .get("playlist_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let show_lbl = inst
                    .settings
                    .get("show_title_label")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let cached = inst
                    .settings
                    .get("cached_image_path")
                    .and_then(|v| v.as_str())
                    .filter(|p| Path::new(p).is_file())
                    .map(PathBuf::from);

                let cover = if let Some(c) = cached {
                    Some(c)
                } else if let Some(url) = inst
                    .settings
                    .get("playlist_image_url")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    client.download_artwork(url).await
                } else {
                    None
                };

                if let Some(c) = cover {
                    emitter.set_media(slot, &c.to_string_lossy(), Some(1.0));
                } else if let Some(ref ic) = icon_file {
                    emitter.set_media(slot, ic, Some(1.0));
                }
                let lbl = if show_lbl && !pl_name.is_empty() {
                    pl_name
                } else if show_lbl {
                    "Playlist".to_string()
                } else {
                    String::new()
                };
                emitter.set_label(slot, "bottom", &lbl, None);
            }
        }
        "PlayerSelectorAction" => {
            if let Some((browsed_opt, is_active, idx, total)) = dial_player_data {
                if let Some(p) = browsed_opt {
                    if let Some(card) = render::render_player_selector_dial(
                        &cache_dir,
                        slot,
                        &p.name,
                        &p.state,
                        p.volume_level,
                        p.volume_muted,
                        is_active,
                        idx + 1,
                        total,
                    ) {
                        emitter.set_media(slot, &card.to_string_lossy(), Some(1.0));
                        emitter.set_label(slot, "bottom", "", None);
                    }
                } else if let Some(card) = render::render_player_selector_dial(
                    &cache_dir,
                    slot,
                    "No Players Found",
                    "idle",
                    0,
                    false,
                    false,
                    0,
                    0,
                ) {
                    emitter.set_media(slot, &card.to_string_lossy(), Some(1.0));
                    emitter.set_label(slot, "bottom", "", None);
                }
            }
        }
        _ => {}
    }
}

async fn render_all_slots(state: Arc<Mutex<PluginState>>, emitter: &HostEmitter) {
    let slots: Vec<String> = state.lock().await.slots.keys().cloned().collect();
    for s in slots {
        render_slot(state.clone(), emitter, &s).await;
    }
}

#[tokio::main]
async fn main() {
    // Visual preview generator (`ballista-mass --preview <out_dir>`) for pre-release inspection
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("--preview") {
        let out_dir = args
            .get(2)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp/mass_previews"));
        let _ = std::fs::create_dir_all(&out_dir);
        let cards: [(&str, image::RgbaImage); 7] = [
            (
                "dial_now_playing",
                render::render_now_playing_dial_image(
                    "Office",
                    "Bohemian Rhapsody",
                    "Queen",
                    "playing",
                    72,
                    false,
                    None,
                ),
            ),
            (
                "dial_volume",
                render::render_volume_dial_image("Office", 68, false),
            ),
            (
                "dial_play_pause",
                render::render_play_pause_dial_image(
                    "Office",
                    "Bohemian Rhapsody",
                    "playing",
                    72,
                    false,
                ),
            ),
            (
                "dial_playlist",
                render::render_playlist_dial_image(
                    "All 90s Hits & Classics",
                    Some(42),
                    3,
                    19,
                    "Office",
                    false,
                    None,
                ),
            ),
            (
                "dial_playlist_jp",
                render::render_playlist_dial_image(
                    "Dan Mason ダン・メイソン Radio",
                    Some(46),
                    5,
                    19,
                    "Office",
                    false,
                    None,
                ),
            ),
            (
                "dial_player_selector",
                render::render_player_selector_dial_image(
                    "Living Room",
                    "playing",
                    65,
                    false,
                    true,
                    2,
                    5,
                ),
            ),
            (
                "dial_player_selector_browse",
                render::render_player_selector_dial_image(
                    "Office Speaker",
                    "idle",
                    45,
                    false,
                    false,
                    3,
                    5,
                ),
            ),
        ];
        for (name, img) in cards {
            let dest = out_dir.join(format!("{name}.png"));
            let _ = img.save(&dest);
            println!("Wrote {}", dest.display());
        }
        return;
    }

    let plugin_dir = std::env::var("BALLISTA_PLUGIN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let data_dir = std::env::var("BALLISTA_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| plugin_dir.join(".data"));
    let cache_dir = std::env::var("BALLISTA_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("ballista_mass_cache"));

    let saved_cfg: MassConfig = load_saved_config(&data_dir);
    let initial_selected_player = saved_cfg
        .selected_player_id
        .clone()
        .filter(|s| !s.trim().is_empty());
    let client = MassClient::new(saved_cfg, cache_dir.clone());
    let emitter = HostEmitter::new();

    let state = Arc::new(Mutex::new(PluginState {
        plugin_dir,
        data_dir,
        cache_dir,
        client: client.clone(),
        players: Vec::new(),
        playlists: Vec::new(),
        slots: HashMap::new(),
        selected_player_id: initial_selected_player,
        playlist_track_counts: HashMap::new(),
        playlist_track_fetches_in_flight: HashSet::new(),
        dial_playlist_index: HashMap::new(),
        dial_playlist_launched_until: HashMap::new(),
        dial_player_index: HashMap::new(),
        connection_status: "Not tested yet".into(),
        login_status: String::new(),
        draft_username: String::new(),
        draft_password: String::new(),
    }));

    // Background Music Assistant WebSocket live event stream
    {
        let ws_state = state.clone();
        let ws_emitter = emitter.clone();
        let ws_client = client.clone();
        tokio::spawn(async move {
            ws_client
                .run_ws_loop(move |updated_players, replace_all| {
                    let st = ws_state.clone();
                    let em = ws_emitter.clone();
                    tokio::spawn(async move {
                        {
                            let mut guard = st.lock().await;
                            if replace_all {
                                guard.players = updated_players;
                            } else {
                                for up in updated_players {
                                    if let Some(ex) = guard
                                        .players
                                        .iter_mut()
                                        .find(|p| p.player_id == up.player_id)
                                    {
                                        *ex = up;
                                    } else {
                                        guard.players.push(up);
                                    }
                                }
                            }
                        }
                        render_all_slots(st, &em).await;
                    });
                })
                .await;
        });
    }

    // Background initial playlist preload
    {
        let pl_state = state.clone();
        let pl_emitter = emitter.clone();
        let pl_client = client.clone();
        tokio::spawn(async move {
            if let Ok(pls) = pl_client.get_playlists().await {
                {
                    let mut g = pl_state.lock().await;
                    g.playlists = pls;
                }
                render_all_slots(pl_state, &pl_emitter).await;
            }
        });
    }

    // JSONL command loop over stdin
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(cmd) = serde_json::from_str::<BridgeCommand>(trimmed) else {
            continue;
        };

        match cmd.cmd.as_str() {
            "init_plugin" => {
                let guard = state.lock().await;
                let selector_icon_path = guard.resolve_asset("icon.png").unwrap_or_default();
                let actions = guard.build_action_metas();
                emitter.emit(&BridgeEvent::PluginInitialized {
                    plugin_id: PLUGIN_ID.to_string(),
                    plugin_name: PLUGIN_NAME.to_string(),
                    has_settings: true,
                    selector_icon_path,
                    selector_icon_name: "audio-x-generic-symbolic".to_string(),
                    actions,
                });
            }
            "create_action" => {
                if let (Some(slot), Some(action_id)) = (cmd.slot, cmd.action_id) {
                    let settings = cmd.settings.unwrap_or_default();
                    let is_playlist = action_stem(&action_id) == "PlaylistAction";
                    {
                        let mut guard = state.lock().await;
                        guard.slots.insert(
                            slot.clone(),
                            SlotInstance {
                                action_id,
                                settings,
                            },
                        );
                    }
                    let st = state.clone();
                    let em = emitter.clone();
                    tokio::spawn(async move {
                        // Ensure playlists/players are loaded for immediate inspector dropdown population
                        let (need_players, need_playlists, client) = {
                            let g = st.lock().await;
                            (g.players.is_empty(), is_playlist && g.playlists.is_empty(), g.client.clone())
                        };
                        if need_players || need_playlists {
                            if need_players {
                                if let Ok(pls) = client.get_players().await {
                                    st.lock().await.players = pls;
                                }
                            }
                            if need_playlists {
                                if let Ok(pls) = client.get_playlists().await {
                                    st.lock().await.playlists = pls;
                                }
                            }
                        }
                        if let Some(rows) = {
                            let g = st.lock().await;
                            g.slots
                                .get(&slot)
                                .map(|inst| g.build_action_config_rows(&slot, inst))
                        } {
                            em.emit(&BridgeEvent::ActionConfigRows {
                                slot: slot.clone(),
                                rows,
                            });
                        }
                        render_slot(st, &em, &slot).await;
                    });
                }
            }
            "destroy_action" => {
                if let Some(slot) = cmd.slot {
                    let mut g = state.lock().await;
                    g.slots.remove(&slot);
                    g.dial_playlist_index.remove(&slot);
                    g.dial_playlist_launched_until.remove(&slot);
                    g.dial_player_index.remove(&slot);
                }
            }
            "clear_all_actions" => {
                let mut g = state.lock().await;
                g.slots.clear();
                g.dial_playlist_index.clear();
                g.dial_playlist_launched_until.clear();
                g.dial_player_index.clear();
            }
            "clear_device_actions" => {
                if let Some(dev_key) = cmd.slot {
                    let prefix = format!("{dev_key}::");
                    let mut g = state.lock().await;
                    g.slots.retain(|slot, _| !slot.starts_with(&prefix));
                    g.dial_playlist_index
                        .retain(|slot, _| !slot.starts_with(&prefix));
                    g.dial_playlist_launched_until
                        .retain(|slot, _| !slot.starts_with(&prefix));
                    g.dial_player_index
                        .retain(|slot, _| !slot.starts_with(&prefix));
                }
            }
            "update_action_settings" => {
                if let (Some(slot), Some(settings)) = (cmd.slot, cmd.settings) {
                    {
                        let mut guard = state.lock().await;
                        if let Some(inst) = guard.slots.get_mut(&slot) {
                            inst.settings = settings;
                        }
                    }
                    let st = state.clone();
                    let em = emitter.clone();
                    tokio::spawn(async move {
                        render_slot(st, &em, &slot).await;
                    });
                }
            }
            "get_plugin_settings_rows" => {
                let rows = state.lock().await.build_plugin_settings_rows().await;
                emitter.emit(&BridgeEvent::PluginSettingsRows {
                    plugin_id: PLUGIN_ID.to_string(),
                    rows,
                });
            }
            "set_plugin_settings_row" => {
                let idx = cmd.index.unwrap_or(usize::MAX);
                let mut guard = state.lock().await;
                let mut cfg = guard.client.get_config().await;
                let mut cfg_changed = false;
                match idx {
                    0 => {
                        if let Some(t) = cmd.text {
                            cfg.server_url = t.trim().to_string();
                            cfg_changed = true;
                        }
                    }
                    1 => {
                        if let Some(t) = cmd.text {
                            cfg.token = t.trim().to_string();
                            cfg_changed = true;
                        }
                    }
                    2 => {
                        if let Some(a) = cmd.active {
                            cfg.allow_insecure_tls = a;
                            cfg_changed = true;
                        }
                    }
                    4 => {
                        if let Some(t) = cmd.text {
                            guard.draft_username = t.trim().to_string();
                        }
                    }
                    5 => {
                        if let Some(t) = cmd.text {
                            guard.draft_password = t;
                        }
                    }
                    _ => {}
                }
                if cfg_changed {
                    guard.client.set_config(cfg.clone()).await;
                    save_config(&guard.data_dir, &cfg);
                }
            }
            "trigger_plugin_settings_button" => {
                let idx = cmd.index.unwrap_or(usize::MAX);
                let st = state.clone();
                let em = emitter.clone();
                tokio::spawn(async move {
                    match idx {
                        3 => {
                            // Test Connection
                            {
                                let mut g = st.lock().await;
                                g.connection_status = "Testing connection...".into();
                                let rows = g.build_plugin_settings_rows().await;
                                em.emit(&BridgeEvent::PluginSettingsRows {
                                    plugin_id: PLUGIN_ID.to_string(),
                                    rows,
                                });
                            }
                            let client = st.lock().await.client.clone();
                            let (ok, msg, players) = client.test_connection().await;
                            let playlists = if ok {
                                client.get_playlists().await.unwrap_or_default()
                            } else {
                                Vec::new()
                            };
                            let rows = {
                                let mut g = st.lock().await;
                                g.connection_status = msg;
                                if ok {
                                    g.players = players;
                                    g.playlists = playlists;
                                }
                                g.build_plugin_settings_rows().await
                            };
                            em.emit(&BridgeEvent::PluginSettingsRows {
                                plugin_id: PLUGIN_ID.to_string(),
                                rows,
                            });
                            if ok {
                                let slot_rows: Vec<(String, Vec<BridgeConfigRow>)> = {
                                    let g = st.lock().await;
                                    g.slots
                                        .iter()
                                        .map(|(s, inst)| {
                                            (s.clone(), g.build_action_config_rows(s, inst))
                                        })
                                        .collect()
                                };
                                for (s, rows) in slot_rows {
                                    em.emit(&BridgeEvent::ActionConfigRows { slot: s, rows });
                                }
                                render_all_slots(st, &em).await;
                            }
                        }
                        6 => {
                            // Authenticate & Generate Long-Lived Token
                            let (client, user, pass, data_dir) = {
                                let mut g = st.lock().await;
                                g.login_status = "Authenticating...".into();
                                let rows = g.build_plugin_settings_rows().await;
                                em.emit(&BridgeEvent::PluginSettingsRows {
                                    plugin_id: PLUGIN_ID.to_string(),
                                    rows,
                                });
                                (
                                    g.client.clone(),
                                    g.draft_username.clone(),
                                    g.draft_password.clone(),
                                    g.data_dir.clone(),
                                )
                            };
                            if user.is_empty() || pass.is_empty() {
                                let rows = {
                                    let mut g = st.lock().await;
                                    g.login_status = "Enter both username and password first".into();
                                    g.build_plugin_settings_rows().await
                                };
                                em.emit(&BridgeEvent::PluginSettingsRows {
                                    plugin_id: PLUGIN_ID.to_string(),
                                    rows,
                                });
                                return;
                            }
                            match client.login_and_create_token(&user, &pass).await {
                                Ok(_) => {
                                    let cfg = client.get_config().await;
                                    save_config(&data_dir, &cfg);
                                    let (_, conn_msg, players) = client.test_connection().await;
                                    let playlists = client.get_playlists().await.unwrap_or_default();
                                    let rows = {
                                        let mut g = st.lock().await;
                                        g.draft_password.clear();
                                        g.login_status = "Long-lived 'Ballista' token saved!".into();
                                        g.connection_status = conn_msg;
                                        g.players = players;
                                        g.playlists = playlists;
                                        g.build_plugin_settings_rows().await
                                    };
                                    em.emit(&BridgeEvent::PluginSettingsRows {
                                        plugin_id: PLUGIN_ID.to_string(),
                                        rows,
                                    });
                                    render_all_slots(st, &em).await;
                                }
                                Err(err) => {
                                    let rows = {
                                        let mut g = st.lock().await;
                                        g.login_status = err;
                                        g.build_plugin_settings_rows().await
                                    };
                                    em.emit(&BridgeEvent::PluginSettingsRows {
                                        plugin_id: PLUGIN_ID.to_string(),
                                        rows,
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                });
            }
            "get_action_config_rows" => {
                if let Some(slot) = cmd.slot {
                    let st = state.clone();
                    let em = emitter.clone();
                    tokio::spawn(async move {
                        // Lazily populate players/playlists if empty
                        let need_refresh = {
                            let g = st.lock().await;
                            g.players.is_empty()
                                || (g
                                    .slots
                                    .get(&slot)
                                    .map(|i| action_stem(&i.action_id) == "PlaylistAction")
                                    .unwrap_or(false)
                                    && g.playlists.is_empty())
                        };
                        if need_refresh {
                            let client = st.lock().await.client.clone();
                            let players = client.get_players().await.unwrap_or_default();
                            let playlists = client.get_playlists().await.unwrap_or_default();
                            let mut g = st.lock().await;
                            if !players.is_empty() {
                                g.players = players;
                            }
                            if !playlists.is_empty() {
                                g.playlists = playlists;
                            }
                        }
                        let guard = st.lock().await;
                        if let Some(inst) = guard.slots.get(&slot) {
                            let rows = guard.build_action_config_rows(&slot, inst);
                            em.emit(&BridgeEvent::ActionConfigRows { slot, rows });
                        }
                    });
                }
            }
            "set_action_config_row" => {
                if let Some(slot) = cmd.slot {
                    let idx = cmd.index.unwrap_or(usize::MAX);
                    let st = state.clone();
                    let em = emitter.clone();
                    tokio::spawn(async move {
                        let (updated_settings, updated_rows) = {
                            let mut guard = st.lock().await;
                            let players_snap = guard.players.clone();
                            let playlists_snap = guard.playlists.clone();
                            let Some(inst) = guard.slots.get_mut(&slot) else {
                                return;
                            };
                            let stem = action_stem(&inst.action_id).to_string();
                            if idx == 0 {
                                if let Some(sel) = cmd.selected {
                                    if sel == 0 {
                                        inst.settings.insert("player_id".into(), json!(""));
                                        inst.settings.insert("player_name".into(), json!("Auto"));
                                    } else if let Some(p) = players_snap.get(sel - 1) {
                                        inst.settings.insert("player_id".into(), json!(p.player_id));
                                        inst.settings.insert("player_name".into(), json!(p.name));
                                    }
                                }
                            } else if stem == "PlaylistAction" {
                                match idx {
                                    1 => {
                                        if let Some(sel) = cmd.selected {
                                            if let Some(pl) = playlists_snap.get(sel) {
                                                inst.settings.insert("playlist_uri".into(), json!(pl.uri));
                                                inst.settings.insert("playlist_name".into(), json!(pl.name));
                                                inst.settings.insert(
                                                    "playlist_image_url".into(),
                                                    json!(pl.image_url.clone().unwrap_or_default()),
                                                );
                                                inst.settings.remove("cached_image_path");
                                            }
                                        }
                                    }
                                    2 => {
                                        if let Some(sel) = cmd.selected {
                                            let opt = match sel {
                                                1 => "next",
                                                2 => "add",
                                                _ => "replace",
                                            };
                                            inst.settings.insert("queue_option".into(), json!(opt));
                                        }
                                    }
                                    3 => {
                                        if let Some(active) = cmd.active {
                                            inst.settings.insert("show_title_label".into(), json!(active));
                                        }
                                    }
                                    _ => {}
                                }
                            } else if idx == 1 {
                                if let Some(val) = cmd.value {
                                    inst.settings.insert("volume_step".into(), json!(val.clamp(1.0, 20.0)));
                                }
                            }
                            let s_clone = inst.settings.clone();
                            let inst_copy = inst.clone();
                            let rows = guard.build_action_config_rows(&slot, &inst_copy);
                            (s_clone, rows)
                        };
                        em.set_settings(&slot, updated_settings);
                        em.emit(&BridgeEvent::ActionConfigRows {
                            slot: slot.clone(),
                            rows: updated_rows,
                        });
                        render_slot(st, &em, &slot).await;
                    });
                }
            }
            "trigger_action_config_button" => {
                if let Some(slot) = cmd.slot {
                    let btn_idx = cmd.index.unwrap_or(usize::MAX);
                    let st = state.clone();
                    let em = emitter.clone();
                    tokio::spawn(async move {
                        let is_player_reset = {
                            let g = st.lock().await;
                            g.slots
                                .get(&slot)
                                .map(|i| {
                                    action_stem(&i.action_id) == "PlayerSelectorAction"
                                        && btn_idx == 0
                                })
                                .unwrap_or(false)
                        };

                        if is_player_reset {
                            let (client, data_dir) = {
                                let mut g = st.lock().await;
                                g.selected_player_id = None;
                                (g.client.clone(), g.data_dir.clone())
                            };
                            let mut cfg = client.get_config().await;
                            cfg.selected_player_id = None;
                            client.set_config(cfg.clone()).await;
                            save_config(&data_dir, &cfg);

                            let all_rows: Vec<(String, Vec<BridgeConfigRow>)> = {
                                let g = st.lock().await;
                                g.slots
                                    .iter()
                                    .map(|(s, inst)| {
                                        (s.clone(), g.build_action_config_rows(s, inst))
                                    })
                                    .collect()
                            };
                            for (s, rows) in all_rows {
                                em.emit(&BridgeEvent::ActionConfigRows { slot: s, rows });
                            }
                            render_all_slots(st, &em).await;
                            return;
                        }

                        let client = st.lock().await.client.clone();
                        let players = client.get_players().await.unwrap_or_default();
                        let playlists = client.get_playlists().await.unwrap_or_default();
                        let all_rows: Vec<(String, Vec<BridgeConfigRow>)> = {
                            let mut g = st.lock().await;
                            g.players = players;
                            g.playlists = playlists;
                            g.playlist_track_counts.clear();
                            g.slots
                                .iter()
                                .map(|(s, inst)| (s.clone(), g.build_action_config_rows(s, inst)))
                                .collect()
                        };
                        for (s, rows) in all_rows {
                            em.emit(&BridgeEvent::ActionConfigRows { slot: s, rows });
                        }
                        render_all_slots(st, &em).await;
                    });
                }
            }
            "key_event" => {
                if cmd.event.as_deref() == Some("down") {
                    if let Some(slot) = cmd.slot {
                        let st = state.clone();
                        let em = emitter.clone();
                        tokio::spawn(async move {
                            handle_press(st, &em, &slot).await;
                        });
                    }
                }
            }
            "dial_event" => {
                if let Some(slot) = cmd.slot {
                    let ev = cmd.event.unwrap_or_default();
                    let delta = cmd.delta.unwrap_or(0);
                    let norm_x = cmd.norm_x.unwrap_or(0.5);
                    let st = state.clone();
                    let em = emitter.clone();
                    tokio::spawn(async move {
                        match ev.as_str() {
                            "turn" => handle_dial_turn(st, &em, &slot, delta).await,
                            "press" => handle_press(st, &em, &slot).await,
                            "tap" => handle_touch_tap(st, &em, &slot, norm_x).await,
                            _ => {}
                        }
                    });
                }
            }
            "shutdown" => {
                break;
            }
            _ => {}
        }
    }
}

async fn handle_press(state: Arc<Mutex<PluginState>>, emitter: &HostEmitter, slot: &str) {
    let on_dial = is_dial_slot(slot);
    let ctx = {
        let g = state.lock().await;
        let Some(inst) = g.slots.get(slot).cloned() else {
            return;
        };
        let player = g.resolve_player(&inst.settings).cloned();
        let browsed_pl = if action_stem(&inst.action_id) == "PlaylistAction" && on_dial {
            let total = g.playlists.len();
            if total > 0 {
                let idx = g
                    .dial_playlist_index
                    .get(slot)
                    .copied()
                    .unwrap_or(0)
                    .min(total - 1);
                Some(g.playlists[idx].clone())
            } else {
                None
            }
        } else {
            None
        };
        let browsed_player = if action_stem(&inst.action_id) == "PlayerSelectorAction" {
            let total = g.players.len();
            if total > 0 {
                let idx = g
                    .dial_player_index
                    .get(slot)
                    .copied()
                    .unwrap_or(0)
                    .min(total - 1);
                Some(g.players[idx].clone())
            } else {
                None
            }
        } else {
            None
        };
        (
            g.client.clone(),
            g.data_dir.clone(),
            inst,
            player,
            browsed_pl,
            browsed_player,
        )
    };
    let (client, data_dir, inst, player_opt, browsed_pl, browsed_player) = ctx;
    let stem = action_stem(&inst.action_id);

    // Player Selector dial press: commit the browsed player as global Active Default Player
    if stem == "PlayerSelectorAction" {
        let Some(chosen) = browsed_player else {
            emitter.show_error(slot, 1);
            return;
        };
        {
            let mut g = state.lock().await;
            g.selected_player_id = Some(chosen.player_id.clone());
        }
        let mut cfg = client.get_config().await;
        cfg.selected_player_id = Some(chosen.player_id.clone());
        client.set_config(cfg.clone()).await;
        save_config(&data_dir, &cfg);

        // Refresh config rows (updates "Auto (Active: ...)" captions) & re-render all slots
        let all_rows: Vec<(String, Vec<BridgeConfigRow>)> = {
            let g = state.lock().await;
            g.slots
                .iter()
                .map(|(s, i)| (s.clone(), g.build_action_config_rows(s, i)))
                .collect()
        };
        for (s, rows) in all_rows {
            emitter.emit(&BridgeEvent::ActionConfigRows { slot: s, rows });
        }
        render_all_slots(state, emitter).await;
        return;
    }

    let Some(player) = player_opt else {
        emitter.show_error(slot, 1);
        return;
    };

    let res = match stem {
        "NowPlayingAction" | "PlayPauseAction" => {
            client.player_command(&player.player_id, "play_pause").await
        }
        "PlayAction" => client.player_command(&player.player_id, "play").await,
        "PauseAction" => client.player_command(&player.player_id, "pause").await,
        "StopAction" => client.player_command(&player.player_id, "stop").await,
        "NextTrackAction" => client.player_command(&player.player_id, "next").await,
        "PreviousTrackAction" => client.player_command(&player.player_id, "previous").await,
        "VolumeAction" => client.set_mute(&player.player_id, !player.volume_muted).await,
        "VolumeUpAction" => {
            let step = inst
                .settings
                .get("volume_step")
                .and_then(|v| v.as_f64())
                .unwrap_or(5.0)
                .round() as i32;
            let new_vol = (player.volume_level as i32 + step).clamp(0, 100) as u8;
            {
                let mut g = state.lock().await;
                if let Some(p) = g.players.iter_mut().find(|p| p.player_id == player.player_id) {
                    p.volume_level = new_vol;
                    p.volume_muted = false;
                }
            }
            render_all_slots(state.clone(), emitter).await;
            client.set_volume(&player.player_id, new_vol).await
        }
        "VolumeDownAction" => {
            let step = inst
                .settings
                .get("volume_step")
                .and_then(|v| v.as_f64())
                .unwrap_or(5.0)
                .round() as i32;
            let new_vol = (player.volume_level as i32 - step).clamp(0, 100) as u8;
            {
                let mut g = state.lock().await;
                if let Some(p) = g.players.iter_mut().find(|p| p.player_id == player.player_id) {
                    p.volume_level = new_vol;
                }
            }
            render_all_slots(state.clone(), emitter).await;
            client.set_volume(&player.player_id, new_vol).await
        }
        "PlaylistAction" => {
            let opt = inst
                .settings
                .get("queue_option")
                .and_then(|v| v.as_str())
                .unwrap_or("replace");
            if on_dial {
                if let Some(pl) = browsed_pl {
                    let r = client.play_playlist(&player.player_id, &pl.uri, opt).await;
                    if r.is_ok() {
                        {
                            let mut g = state.lock().await;
                            g.dial_playlist_launched_until
                                .insert(slot.to_string(), Instant::now() + Duration::from_millis(1500));
                        }
                        render_slot(state.clone(), emitter, slot).await;
                        let st_clear = state.clone();
                        let em_clear = emitter.clone();
                        let slot_clear = slot.to_string();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(1550)).await;
                            render_slot(st_clear, &em_clear, &slot_clear).await;
                        });
                    }
                    r
                } else {
                    Err("No playlists loaded".into())
                }
            } else {
                let uri = inst
                    .settings
                    .get("playlist_uri")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if uri.is_empty() {
                    Err("No playlist selected".into())
                } else {
                    client.play_playlist(&player.player_id, uri, opt).await
                }
            }
        }
        _ => Ok(()),
    };

    if res.is_err() {
        emitter.show_error(slot, 1);
    }
}

async fn handle_dial_turn(
    state: Arc<Mutex<PluginState>>,
    emitter: &HostEmitter,
    slot: &str,
    delta: i32,
) {
    if delta == 0 {
        return;
    }
    let stem = {
        let g = state.lock().await;
        let Some(inst) = g.slots.get(slot) else {
            return;
        };
        action_stem(&inst.action_id).to_string()
    };

    // Playlist Browser Dial: rotate cycles through all loaded Music Assistant playlists
    if stem == "PlaylistAction" {
        let changed = {
            let mut g = state.lock().await;
            let total = g.playlists.len();
            if total == 0 {
                false
            } else {
                let cur = g.dial_playlist_index.get(slot).copied().unwrap_or(0).min(total - 1);
                let next = wrap_index(cur, delta, total);
                g.dial_playlist_index.insert(slot.to_string(), next);
                g.dial_playlist_launched_until.remove(slot);
                true
            }
        };
        if changed {
            render_slot(state, emitter, slot).await;
        }
        return;
    }

    // Player Selector Dial: rotate cycles through all discovered Music Assistant players
    if stem == "PlayerSelectorAction" {
        let changed = {
            let mut g = state.lock().await;
            let total = g.players.len();
            if total == 0 {
                false
            } else {
                let cur = g.dial_player_index.get(slot).copied().unwrap_or(0).min(total - 1);
                let next = wrap_index(cur, delta, total);
                g.dial_player_index.insert(slot.to_string(), next);
                true
            }
        };
        if changed {
            render_slot(state, emitter, slot).await;
        }
        return;
    }

    let ctx = {
        let g = state.lock().await;
        let Some(inst) = g.slots.get(slot).cloned() else {
            return;
        };
        let player = g.resolve_player(&inst.settings).cloned();
        (g.client.clone(), inst, player)
    };
    let (client, inst, player_opt) = ctx;
    let Some(player) = player_opt else {
        return;
    };

    let step = inst
        .settings
        .get("volume_step")
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0)
        .round() as i32;
    let new_vol = (player.volume_level as i32 + delta * step).clamp(0, 100) as u8;

    // Optimistic local state update so rapid dial spins feel instant
    {
        let mut g = state.lock().await;
        if let Some(p) = g.players.iter_mut().find(|p| p.player_id == player.player_id) {
            p.volume_level = new_vol;
            p.volume_muted = false;
        }
    }
    render_slot(state.clone(), emitter, slot).await;
    let _ = client.set_volume(&player.player_id, new_vol).await;
}

async fn handle_touch_tap(
    state: Arc<Mutex<PluginState>>,
    emitter: &HostEmitter,
    slot: &str,
    norm_x: f64,
) {
    let ctx = {
        let g = state.lock().await;
        let Some(inst) = g.slots.get(slot).cloned() else {
            return;
        };
        let player = g.resolve_player(&inst.settings).cloned();
        (g.client.clone(), inst, player)
    };
    let (client, inst, player_opt) = ctx;

    let stem = action_stem(&inst.action_id);
    if stem == "NowPlayingAction" {
        let Some(player) = player_opt else {
            return;
        };
        let cmd = if norm_x < 0.33 {
            "previous"
        } else if norm_x > 0.67 {
            "next"
        } else {
            "play_pause"
        };
        if client.player_command(&player.player_id, cmd).await.is_err() {
            emitter.show_error(slot, 1);
        }
    } else {
        handle_press(state, emitter, slot).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_player(id: &str, name: &str, state: &str) -> MassPlayer {
        MassPlayer {
            player_id: id.into(),
            name: name.into(),
            available: true,
            state: state.into(),
            volume_level: 50,
            ..Default::default()
        }
    }

    #[test]
    fn resolve_player_honors_explicit_pin_then_selected_default_then_auto_playing() {
        let players = vec![
            mk_player("p_office", "Office", "idle"),
            mk_player("p_living", "Living Room", "playing"),
            mk_player("p_kitchen", "Kitchen", "idle"),
        ];

        // 1. Auto (no explicit pin, no global selection) -> picks active playing player
        let auto_settings = HashMap::new();
        assert_eq!(
            resolve_player_from_list(&players, &auto_settings, None)
                .map(|p| p.player_id.as_str()),
            Some("p_living")
        );

        // 2. Auto with Select Player active ("p_office") -> updates playlist & all Auto actions!
        assert_eq!(
            resolve_player_from_list(&players, &auto_settings, Some("p_office"))
                .map(|p| p.player_id.as_str()),
            Some("p_office")
        );

        // 3. Explicit player pin in Inspector overrides Select Player global default
        let mut pinned = HashMap::new();
        pinned.insert("player_id".into(), json!("p_kitchen"));
        assert_eq!(
            resolve_player_from_list(&players, &pinned, Some("p_office"))
                .map(|p| p.player_id.as_str()),
            Some("p_kitchen")
        );
    }

    #[test]
    fn wrap_index_handles_forward_and_backward_dial_rotation() {
        assert_eq!(wrap_index(0, 1, 5), 1);
        assert_eq!(wrap_index(4, 1, 5), 0);
        assert_eq!(wrap_index(0, -1, 5), 4);
        assert_eq!(wrap_index(1, -3, 5), 3);
        assert_eq!(wrap_index(0, 1, 0), 0);
    }

    #[test]
    fn parse_playlist_and_track_count_extracts_metadata_cleanly() {
        let item = json!({
            "uri": "library://playlist/17",
            "item_id": "17",
            "provider": "library",
            "name": "All 90s Hits",
            "metadata": { "images": [{ "path": "http://example.com/cover.jpg" }] }
        });
        let pl = mass_api::parse_playlist(&item, "http://localhost:8095").unwrap();
        assert_eq!(pl.uri, "library://playlist/17");
        assert_eq!(pl.item_id, "17");
        assert_eq!(pl.provider, "library");
        assert_eq!(pl.name, "All 90s Hits");
        assert_eq!(pl.track_count, None);

        assert_eq!(
            mass_api::parse_track_count_response(&json!([{"id": 1}, {"id": 2}, {"id": 3}])),
            Some(3)
        );
        assert_eq!(
            mass_api::parse_track_count_response(&json!({"total": 42, "items": []})),
            Some(42)
        );
    }

    #[test]
    fn all_transparent_key_svgs_exist_and_have_no_opaque_bg() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icons");
        let expected = [
            "play-pause.svg",
            "play.svg",
            "pause.svg",
            "stop.svg",
            "next.svg",
            "prev.svg",
            "playlist.svg",
            "volume.svg",
            "volume-up.svg",
            "volume-down.svg",
            "volume-muted.svg",
            "now-playing.svg",
        ];
        for name in expected {
            let p = dir.join(name);
            assert!(p.is_file(), "missing transparent key SVG: {}", p.display());
            let txt = std::fs::read_to_string(&p).unwrap();
            assert!(txt.contains("viewBox=\"0 0 128 128\""));
            assert!(!txt.contains("#00a") && !txt.contains("width=\"128\" height=\"128\" fill"));
        }
        assert!(Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/player-select-symbolic.svg")
            .is_file());
    }
}
