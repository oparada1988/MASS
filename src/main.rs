mod mass_api;
mod protocol;
mod render;

use mass_api::{load_saved_config, save_config, MassClient, MassConfig, MassPlayer, MassPlaylist};
use protocol::{BridgeActionMeta, BridgeCommand, BridgeConfigRow, BridgeEvent, HostEmitter};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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

    fn resolve_player<'a>(&'a self, settings: &HashMap<String, Value>) -> Option<&'a MassPlayer> {
        let configured_id = settings
            .get("player_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !configured_id.is_empty() {
            if let Some(p) = self.players.iter().find(|p| p.player_id == configured_id) {
                return Some(p);
            }
        }
        // Smart "Auto" player selection: playing -> paused -> available -> first
        self.players
            .iter()
            .find(|p| p.available && p.state == "playing")
            .or_else(|| self.players.iter().find(|p| p.available && p.state == "paused"))
            .or_else(|| self.players.iter().find(|p| p.available))
            .or_else(|| self.players.first())
    }

    fn build_action_metas(&self) -> Vec<BridgeActionMeta> {
        let icon_or = |file: &str, sym: &str| -> (String, String) {
            if let Some(p) = self.resolve_asset(file) {
                (p, String::new())
            } else {
                (String::new(), sym.to_string())
            }
        };

        let specs = [
            ("NowPlayingAction", "Now Playing & Volume", "now_playing.png", "audio-x-generic-symbolic", true, true, true),
            ("VolumeAction", "Volume / Mute", "volume.png", "audio-volume-high-symbolic", true, true, false),
            ("VolumeUpAction", "Volume Up", "volume_up.png", "audio-volume-high-symbolic", true, false, false),
            ("VolumeDownAction", "Volume Down", "volume_down.png", "audio-volume-low-symbolic", true, false, false),
            ("PlayPauseAction", "Play / Pause", "play_pause.png", "media-playback-start-symbolic", true, true, false),
            ("PlayAction", "Play", "play.png", "media-playback-start-symbolic", true, false, false),
            ("PauseAction", "Pause", "pause.png", "media-playback-pause-symbolic", true, false, false),
            ("StopAction", "Stop", "stop.png", "media-playback-stop-symbolic", true, false, false),
            ("NextTrackAction", "Next Track", "next.png", "media-skip-forward-symbolic", true, false, false),
            ("PreviousTrackAction", "Previous Track", "prev.png", "media-skip-backward-symbolic", true, false, false),
            ("PlaylistAction", "Play Playlist", "playlist.png", "view-list-symbolic", true, false, false),
        ];

        specs
            .into_iter()
            .map(|(stem, name, file, sym, k, d, t)| {
                let (icon_path, icon_name) = icon_or(file, sym);
                BridgeActionMeta {
                    action_id: format!("{PLUGIN_ID}::{stem}"),
                    action_name: name.to_string(),
                    icon_path,
                    icon_name,
                    supports_key: k,
                    supports_dial: d,
                    supports_touchscreen: t,
                }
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

    fn build_action_config_rows(&self, inst: &SlotInstance) -> Vec<BridgeConfigRow> {
        let mut rows = Vec::new();
        let current_pid = inst
            .settings
            .get("player_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        // Row 0: Target Player selector (common across all actions)
        let mut player_row = BridgeConfigRow::new(0, "ComboRow", "Target Player");
        player_row.subtitle = "Choose a specific player or Auto to follow active playback".into();
        if self.players.is_empty() {
            player_row.options = vec!["Auto (No players loaded yet)".into()];
            player_row.selected = 0;
        } else {
            let mut opts = vec!["Auto (Active / First Player)".to_string()];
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

        let stem = action_stem(&inst.action_id);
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

                let show_lbl = inst
                    .settings
                    .get("show_title_label")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let mut lbl_row = BridgeConfigRow::new(3, "SwitchRow", "Display Playlist Title Label");
                lbl_row.subtitle = "Show the playlist title at the bottom of the key".into();
                lbl_row.active = show_lbl;
                rows.push(lbl_row);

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

fn action_stem(action_id: &str) -> &str {
    action_id.rsplit("::").next().unwrap_or(action_id)
}

fn is_dial_slot(slot: &str) -> bool {
    let base = slot.rsplit("::").next().unwrap_or(slot);
    base.starts_with("dial_")
}

async fn render_slot(state: Arc<Mutex<PluginState>>, emitter: &HostEmitter, slot: &str) {
    let snapshot = {
        let guard = state.lock().await;
        let Some(inst) = guard.slots.get(slot).cloned() else {
            return;
        };
        let player = guard.resolve_player(&inst.settings).cloned();
        let cache_dir = guard.cache_dir.clone();
        let client = guard.client.clone();
        let asset_for = |f: &str| guard.resolve_asset(f);
        let stem = action_stem(&inst.action_id).to_string();
        let icon_file = match stem.as_str() {
            "NowPlayingAction" => asset_for("now_playing.png"),
            "VolumeAction" => {
                if player.as_ref().map(|p| p.volume_muted).unwrap_or(false) {
                    asset_for("mute.png").or_else(|| asset_for("volume.png"))
                } else {
                    asset_for("volume.png")
                }
            }
            "VolumeUpAction" => asset_for("volume_up.png").or_else(|| asset_for("volume.png")),
            "VolumeDownAction" => asset_for("volume_down.png").or_else(|| asset_for("volume.png")),
            "PlayPauseAction" => match player.as_ref().map(|p| p.state.as_str()) {
                Some("playing") => asset_for("pause.png").or_else(|| asset_for("play_pause.png")),
                Some("paused") => asset_for("play.png").or_else(|| asset_for("play_pause.png")),
                _ => asset_for("play_pause.png"),
            },
            "PlayAction" => asset_for("play.png"),
            "PauseAction" => asset_for("pause.png"),
            "StopAction" => asset_for("stop.png"),
            "NextTrackAction" => asset_for("next.png"),
            "PreviousTrackAction" => asset_for("prev.png"),
            "PlaylistAction" => asset_for("playlist.png"),
            _ => None,
        };
        (inst, player, cache_dir, client, stem, icon_file)
    };

    let (inst, player_opt, cache_dir, client, stem, icon_file) = snapshot;
    let on_dial = is_dial_slot(slot);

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
                emitter.set_label(slot, "bottom", &lbl, Some(12));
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
                emitter.set_label(slot, "bottom", &lbl, Some(13));
            }
        }
        "VolumeUpAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Vol +", Some(12));
        }
        "VolumeDownAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Vol -", Some(12));
        }
        "PlayPauseAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            let lbl = match player_opt.as_ref().map(|p| p.state.as_str()) {
                Some("playing") => "Playing",
                Some("paused") => "Paused",
                _ => "Play/Pause",
            };
            emitter.set_label(slot, "bottom", lbl, Some(12));
        }
        "PlayAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Play", Some(12));
        }
        "PauseAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Pause", Some(12));
        }
        "StopAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Stop", Some(12));
        }
        "NextTrackAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Next", Some(12));
        }
        "PreviousTrackAction" => {
            if let Some(ref ic) = icon_file {
                emitter.set_media(slot, ic, Some(1.0));
            }
            emitter.set_label(slot, "bottom", "Previous", Some(12));
        }
        "PlaylistAction" => {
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
            emitter.set_label(slot, "bottom", &lbl, Some(12));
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
        let pl_client = client.clone();
        tokio::spawn(async move {
            if let Ok(pls) = pl_client.get_playlists().await {
                pl_state.lock().await.playlists = pls;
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
                            g.slots.get(&slot).map(|inst| g.build_action_config_rows(inst))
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
                    state.lock().await.slots.remove(&slot);
                }
            }
            "clear_all_actions" => {
                state.lock().await.slots.clear();
            }
            "clear_device_actions" => {
                if let Some(dev_key) = cmd.slot {
                    let prefix = format!("{dev_key}::");
                    state
                        .lock()
                        .await
                        .slots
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
                                        .map(|(s, inst)| (s.clone(), g.build_action_config_rows(inst)))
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
                            let rows = guard.build_action_config_rows(inst);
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
                            let rows = guard.build_action_config_rows(&inst_copy);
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
                    let st = state.clone();
                    let em = emitter.clone();
                    tokio::spawn(async move {
                        let client = st.lock().await.client.clone();
                        let players = client.get_players().await.unwrap_or_default();
                        let playlists = client.get_playlists().await.unwrap_or_default();
                        let rows_opt = {
                            let mut g = st.lock().await;
                            g.players = players;
                            g.playlists = playlists;
                            g.slots.get(&slot).map(|inst| g.build_action_config_rows(inst))
                        };
                        if let Some(rows) = rows_opt {
                            em.emit(&BridgeEvent::ActionConfigRows {
                                slot: slot.clone(),
                                rows,
                            });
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
        emitter.show_error(slot, 1);
        return;
    };

    let stem = action_stem(&inst.action_id);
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
            let uri = inst
                .settings
                .get("playlist_uri")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let opt = inst
                .settings
                .get("queue_option")
                .and_then(|v| v.as_str())
                .unwrap_or("replace");
            if uri.is_empty() {
                Err("No playlist selected".into())
            } else {
                client.play_playlist(&player.player_id, uri, opt).await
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
    let Some(player) = player_opt else {
        return;
    };

    let stem = action_stem(&inst.action_id);
    if stem == "NowPlayingAction" {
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
