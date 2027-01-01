mod mass_api;
mod protocol;
mod render;

use mass_api::{
    load_saved_config, save_config, MassClient, MassConfig, MassPlayer, MassPlaylist, MassWsUpdate,
};
use protocol::{BridgeActionMeta, BridgeCommand, BridgeConfigRow, BridgeEvent, HostEmitter};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct StitchedPairInfo {
    device_key: String,
    left_dial: usize,
    right_dial: usize,
    left_slot: String,
    right_slot: String,
    is_left: bool,
}

#[derive(Clone, Debug)]
struct PendingVolumeOp {
    target_vol: u8,
    is_group: bool,
    dirty: bool,
    last_input_at: Instant,
    echo_guard_until: Instant,
    settled_server_vol: Option<u8>,
}

const VOLUME_COALESCE_IDLE_MS: u64 = 120;
const VOLUME_COALESCE_MAX_WAIT_MS: u64 = 200;
const VOLUME_ECHO_GUARD_MS: u64 = 1500;
const VOLUME_SETTLE_GUARD_MS: u64 = 1250;

struct PluginState {
    plugin_dir: PathBuf,
    data_dir: PathBuf,
    cache_dir: PathBuf,
    client: MassClient,
    players: Vec<MassPlayer>,
    playlists: Vec<MassPlaylist>,
    slots: HashMap<String, SlotInstance>,
    /// Reported dial count per device key (4 = Stream Deck +, 6 = Stream Deck + XL).
    device_dial_counts: HashMap<String, usize>,
    /// Active 3-second TouchPulse-style Volume Bar HUD expiration per device key.
    stitch_vol_hud_until: HashMap<String, Instant>,
    /// Track whether the Volume HUD was active on the last rendered frame (for clean auto-hide).
    stitch_vol_hud_was_active: HashMap<String, bool>,
    /// Debounce timer for stitched left-dial prev/next skips per device key.
    stitch_last_track_skip: HashMap<String, Instant>,
    /// Deduplication signature for last emitted stitched 2-dial frame per device key.
    last_stitched_frame_sig: HashMap<String, String>,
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
    /// Monotonic counter incremented on every inbound Music Assistant WS update.
    ws_update_gen: Arc<AtomicU64>,
    /// Throttle timestamp for end-of-track HTTP fallback reconciliation.
    last_stalled_reconcile: Option<Instant>,
    /// Per-player coalesced volume target & WS echo-suppression guard while turning dials.
    pending_volume_targets: HashMap<String, PendingVolumeOp>,
    /// Tracks players with an active serialized HTTP volume dispatcher task.
    volume_workers_active: HashSet<String>,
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

    fn dial_count_for(&self, device_key: &str) -> usize {
        self.device_dial_counts.get(device_key).copied().unwrap_or(4)
    }

    /// Returns `Some((left_dial, right_dial))` if `slot` sits on either middle dial of its device.
    fn middle_pair_for_slot(&self, slot: &str) -> Option<(String, usize, usize, usize)> {
        let (dev_key, dial_idx) = split_device_and_dial(slot)?;
        let (left_d, right_d) = middle_dial_pair(self.dial_count_for(&dev_key))?;
        if dial_idx == left_d || dial_idx == right_d {
            Some((dev_key, dial_idx, left_d, right_d))
        } else {
            None
        }
    }

    /// Returns active stitched pair info when both middle dials hold `NowPlayingAction`
    /// with `auto_dial_stitch` enabled (defaults to `true`).
    fn stitched_now_playing_for(&self, slot: &str) -> Option<StitchedPairInfo> {
        let (dev_key, dial_idx, left_d, right_d) = self.middle_pair_for_slot(slot)?;
        let left_slot = compose_dial_slot(&dev_key, left_d);
        let right_slot = compose_dial_slot(&dev_key, right_d);
        let left_inst = self.slots.get(&left_slot)?;
        let right_inst = self.slots.get(&right_slot)?;
        if action_stem(&left_inst.action_id) != "NowPlayingAction"
            || action_stem(&right_inst.action_id) != "NowPlayingAction"
        {
            return None;
        }
        if !setting_bool(&left_inst.settings, "auto_dial_stitch", true)
            || !setting_bool(&right_inst.settings, "auto_dial_stitch", true)
        {
            return None;
        }
        Some(StitchedPairInfo {
            device_key: dev_key,
            left_dial: left_d,
            right_dial: right_d,
            left_slot,
            right_slot,
            is_left: dial_idx == left_d,
        })
    }

    /// Returns the sibling middle-dial slot if `slot` is a middle dial (even if currently unstitched).
    fn middle_sibling_slot(&self, slot: &str) -> Option<String> {
        let (dev_key, dial_idx, left_d, right_d) = self.middle_pair_for_slot(slot)?;
        let other = if dial_idx == left_d { right_d } else { left_d };
        Some(compose_dial_slot(&dev_key, other))
    }

    fn is_stitch_vol_hud_active(&self, device_key: &str) -> bool {
        self.stitch_vol_hud_until
            .get(device_key)
            .map(|until| Instant::now() < *until)
            .unwrap_or(false)
    }

    fn arm_stitch_vol_hud(&mut self, device_key: &str) {
        self.stitch_vol_hud_until.insert(
            device_key.to_string(),
            Instant::now() + Duration::from_secs(3),
        );
        self.last_stitched_frame_sig.remove(device_key);
    }

    fn all_active_stitched_pairs(&self) -> Vec<StitchedPairInfo> {
        let mut seen_devices: HashSet<String> = HashSet::new();
        let mut pairs = Vec::new();
        for slot in self.slots.keys() {
            if let Some(pair) = self.stitched_now_playing_for(slot) {
                if seen_devices.insert(pair.device_key.clone()) {
                    pairs.push(pair);
                }
            }
        }
        pairs
    }

    /// Clears cached stitched-frame dedup signatures on wake/unlock so the host always receives
    /// fresh `set_frame` PNGs even if the player state matches a frame emitted while locked.
    /// Returns the active stitched pairs matching `device_key` (or all pairs if unspecified).
    fn clear_stitched_sigs_for_wake(&mut self, device_key: Option<&str>) -> Vec<StitchedPairInfo> {
        let target_dev = device_key.map(str::trim).filter(|s| !s.is_empty());
        match target_dev {
            Some(dk) => {
                self.last_stitched_frame_sig.remove(dk);
            }
            None => {
                self.last_stitched_frame_sig.clear();
            }
        }
        self.all_active_stitched_pairs()
            .into_iter()
            .filter(|pair| target_dev.map(|dk| pair.device_key == dk).unwrap_or(true))
            .collect()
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

        // Dedicated Inspector layout for Stitched 2-Dial Now Playing (Master & Partner)
        if stem == "NowPlayingAction" && on_dial {
            if let Some(pair) = self.stitched_now_playing_for(slot) {
                if !pair.is_left {
                    let mut banner = BridgeConfigRow::new(
                        10,
                        "CalloutRow",
                        "Stitched 2-Dial Media Player",
                    );
                    banner.subtitle = format!(
                        "Stitched with Dial {} · Controls Volume & Mute. Manage display settings on the master dial.",
                        pair.left_dial + 1
                    );
                    banner.button_icon = "audio-volume-high-symbolic".into();
                    banner.button_label = "Select Master Dial".into();
                    rows.push(banner);

                    let mut stitch_row =
                        BridgeConfigRow::new(6, "SwitchRow", "Auto-Stitch Middle Dials");
                    stitch_row.subtitle = format!(
                        "Combine Dial {} & Dial {} into a unified 400×100 player + volume control",
                        pair.left_dial + 1,
                        pair.right_dial + 1
                    );
                    stitch_row.active = setting_bool(&inst.settings, "auto_dial_stitch", true);
                    rows.push(stitch_row);
                    return rows;
                }

                // Master (Left) Dial Settings
                let mut banner = BridgeConfigRow::new(
                    10,
                    "CalloutRow",
                    "Stitched 2-Dial Media Player · Master",
                );
                banner.subtitle = format!(
                    "Dial {} = Prev/Next & Play/Pause · Dial {} = Volume & Mute",
                    pair.left_dial + 1,
                    pair.right_dial + 1
                );
                banner.button_icon = "multimedia-player-symbolic".into();
                rows.push(banner);

                let mut stitch_row =
                    BridgeConfigRow::new(6, "SwitchRow", "Auto-Stitch Middle Dials");
                stitch_row.subtitle = format!(
                    "Combine Dial {} & Dial {} into a unified 400×100 player + volume control",
                    pair.left_dial + 1,
                    pair.right_dial + 1
                );
                stitch_row.active = setting_bool(&inst.settings, "auto_dial_stitch", true);
                rows.push(stitch_row);

                // Row 0: Target Player
                let current_pid = inst
                    .settings
                    .get("player_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let mut player_row = BridgeConfigRow::new(0, "ComboRow", "Target Player");
                player_row.subtitle =
                    "Choose a specific player or Auto to follow Select Player / active playback"
                        .into();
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

                let album_bg = setting_bool(&inst.settings, "stitch_album_backdrop", false);
                let mut bg_row = BridgeConfigRow::new(11, "SwitchRow", "Album Art Backdrop");
                bg_row.subtitle =
                    "Fill the 400×100 card with blurred album artwork instead of Split Cover"
                        .into();
                bg_row.active = album_bg;
                rows.push(bg_row);

                let mut op_row = BridgeConfigRow::new(20, "SpinRow", "Background Opacity (%)");
                op_row.subtitle =
                    "0% = transparent over touchstrip wallpaper · 100% = solid card".into();
                op_row.min = 0.0;
                op_row.max = 100.0;
                op_row.step = 5.0;
                op_row.value = setting_f64(&inst.settings, "stitch_bg_opacity", 100.0)
                    .clamp(0.0, 100.0);
                op_row.visible = !album_bg;
                rows.push(op_row);

                let mut prog_row = BridgeConfigRow::new(3, "SwitchRow", "Show Progress Bar");
                prog_row.active = setting_bool(&inst.settings, "show_progress", true);
                rows.push(prog_row);

                let step_val = setting_f64(&inst.settings, "volume_step", 5.0).clamp(1.0, 20.0);
                let mut step_row = BridgeConfigRow::new(1, "SpinRow", "Dial Volume Step (%)");
                step_row.subtitle = "Percentage change per rotary dial click on Volume dial".into();
                step_row.min = 1.0;
                step_row.max = 20.0;
                step_row.step = 1.0;
                step_row.value = step_val;
                rows.push(step_row);

                let mut accent_row = BridgeConfigRow::new(4, "ColorRow", "Accent Color");
                accent_row.color = setting_str(&inst.settings, "accent_color", "#9146ff");
                rows.push(accent_row);

                let mut refresh_row = BridgeConfigRow::new(2, "ButtonRow", "Refresh Players");
                refresh_row.subtitle = format!("{} player(s) discovered", self.players.len());
                refresh_row.button_label = "Refresh".into();
                rows.push(refresh_row);
                return rows;
            }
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

                if stem == "NowPlayingAction" && on_dial {
                    if let Some((_, _, left_d, right_d)) = self.middle_pair_for_slot(slot) {
                        let mut stitch_row =
                            BridgeConfigRow::new(6, "SwitchRow", "Auto-Stitch Middle Dials");
                        stitch_row.subtitle = format!(
                            "Place Now Playing on both Dial {} & Dial {} to combine into a wide player + volume control",
                            left_d + 1,
                            right_d + 1
                        );
                        stitch_row.active = setting_bool(&inst.settings, "auto_dial_stitch", true);
                        rows.push(stitch_row);
                    }
                }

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

fn split_device_and_dial(slot: &str) -> Option<(String, usize)> {
    let (dev_key, base) = match slot.rsplit_once("::") {
        Some((dk, b)) => (dk.to_string(), b),
        None => (String::new(), slot),
    };
    let idx = base.strip_prefix("dial_")?.parse::<usize>().ok()?;
    Some((dev_key, idx))
}

fn compose_dial_slot(device_key: &str, dial_idx: usize) -> String {
    if device_key.is_empty() {
        format!("dial_{dial_idx}")
    } else {
        format!("{device_key}::dial_{dial_idx}")
    }
}

/// Computes the two center dial indices for any Stream Deck + / + XL touch strip:
/// 4 dials -> `(1, 2)` (Dial 2 & Dial 3); 6 dials -> `(2, 3)` (Dial 3 & Dial 4).
fn middle_dial_pair(dial_count: usize) -> Option<(usize, usize)> {
    if dial_count < 2 {
        return None;
    }
    let right = dial_count / 2;
    let left = right.checked_sub(1)?;
    Some((left, right))
}

fn setting_bool(settings: &HashMap<String, Value>, key: &str, default: bool) -> bool {
    settings.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn setting_f64(settings: &HashMap<String, Value>, key: &str, default: f64) -> f64 {
    settings.get(key).and_then(|v| v.as_f64()).unwrap_or(default)
}

fn setting_str(settings: &HashMap<String, Value>, key: &str, default: &str) -> String {
    settings
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(default)
        .to_string()
}

fn emit_config_rows_for_slots(state: &PluginState, emitter: &HostEmitter, slots: &[String]) {
    for s in slots {
        if let Some(inst) = state.slots.get(s) {
            let rows = state.build_action_config_rows(s, inst);
            emitter.emit(&BridgeEvent::ActionConfigRows {
                slot: s.clone(),
                rows,
            });
        }
    }
}

async fn render_stitched_pair(
    state: Arc<Mutex<PluginState>>,
    emitter: &HostEmitter,
    pair: &StitchedPairInfo,
    force: bool,
) {
    let snapshot = {
        let mut g = state.lock().await;
        // Re-verify the pair is still stitched (handles rapid teardown/page switches cleanly)
        if g.stitched_now_playing_for(&pair.left_slot).is_none() {
            return;
        }
        let Some(master_inst) = g.slots.get(&pair.left_slot).cloned() else {
            return;
        };
        let player = g.resolve_player(&master_inst.settings).cloned();
        let client = g.client.clone();
        let vol_hud_active = g.is_stitch_vol_hud_active(&pair.device_key);
        g.stitch_vol_hud_was_active
            .insert(pair.device_key.clone(), vol_hud_active);
        let album_backdrop = setting_bool(&master_inst.settings, "stitch_album_backdrop", false);
        let bg_opacity = setting_f64(&master_inst.settings, "stitch_bg_opacity", 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        let show_progress = setting_bool(&master_inst.settings, "show_progress", true);
        let accent_color = setting_str(&master_inst.settings, "accent_color", "#9146ff");
        (
            player,
            client,
            vol_hud_active,
            album_backdrop,
            bg_opacity,
            show_progress,
            accent_color,
        )
    };

    let (
        player_opt,
        client,
        vol_hud_active,
        album_backdrop,
        bg_opacity,
        show_progress,
        accent_color,
    ) = snapshot;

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

    let elapsed_secs = p.estimated_elapsed_secs();
    let elapsed_int = elapsed_secs.map(|e| e.floor() as i64).unwrap_or(-1);
    let dur_int = p.media_duration.map(|d| d.floor() as i64).unwrap_or(-1);

    let sig = format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{:?}|{}|{}|{}|{}|{}",
        pair.left_slot,
        pair.right_slot,
        p.name,
        p.state,
        p.media_title,
        p.media_artist,
        p.media_album,
        p.volume_level,
        p.volume_muted,
        elapsed_int,
        dur_int,
        cover,
        vol_hud_active,
        album_backdrop,
        bg_opacity,
        show_progress,
        accent_color,
    );

    {
        let mut g = state.lock().await;
        if g.stitched_now_playing_for(&pair.left_slot).is_none() {
            return;
        }
        if !force
            && g.last_stitched_frame_sig
                .get(&pair.device_key)
                .map(|prev| prev == &sig)
                .unwrap_or(false)
        {
            return;
        }
        g.last_stitched_frame_sig
            .insert(pair.device_key.clone(), sig);
    }

    let params = render::StitchedNowPlayingParams {
        player_name: &p.name,
        title: &p.media_title,
        artist: &p.media_artist,
        album: &p.media_album,
        state: &p.state,
        volume: p.volume_level,
        muted: p.volume_muted,
        elapsed_secs,
        duration_secs: p.media_duration,
        cover_path: cover.as_deref(),
        album_backdrop,
        bg_opacity,
        show_progress,
        accent_color: &accent_color,
        vol_hud_active,
    };

    let full = render::render_stitched_now_playing_image(&params);
    let (left_img, right_img) = render::split_stitched_halves(&full);
    if let (Some(left_png), Some(right_png)) = (
        render::encode_rgba_to_png(&left_img),
        render::encode_rgba_to_png(&right_img),
    ) {
        emitter.set_frame_png(&pair.left_slot, &left_png);
        emitter.set_frame_png(&pair.right_slot, &right_png);
        if force {
            emitter.set_label(&pair.left_slot, "bottom", "", None);
            emitter.set_label(&pair.right_slot, "bottom", "", None);
        }
    }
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

async fn sync_middle_dial_slots(
    state: Arc<Mutex<PluginState>>,
    emitter: &HostEmitter,
    slot: &str,
    force_stitch: bool,
) {
    let (pair_opt, to_render_standalone) = {
        let mut g = state.lock().await;
        if let Some((dev_key, _)) = split_device_and_dial(slot) {
            g.last_stitched_frame_sig.remove(&dev_key);
        }
        let sibling = g.middle_sibling_slot(slot);
        let mut cfg_slots = Vec::with_capacity(2);
        if g.slots.contains_key(slot) {
            cfg_slots.push(slot.to_string());
        }
        if let Some(ref sib) = sibling {
            if g.slots.contains_key(sib) {
                cfg_slots.push(sib.clone());
            }
        }
        emit_config_rows_for_slots(&g, emitter, &cfg_slots);

        if let Some(pair) = g
            .stitched_now_playing_for(slot)
            .or_else(|| sibling.as_deref().and_then(|s| g.stitched_now_playing_for(s)))
        {
            (Some(pair), Vec::new())
        } else {
            let mut standalone = Vec::new();
            if g.slots.contains_key(slot) {
                standalone.push(slot.to_string());
            }
            if let Some(sib) = sibling {
                if g.slots
                    .get(&sib)
                    .map(|i| action_stem(&i.action_id) == "NowPlayingAction")
                    .unwrap_or(false)
                {
                    standalone.push(sib);
                }
            }
            (None, standalone)
        }
    };

    if let Some(pair) = pair_opt {
        render_stitched_pair(state, emitter, &pair, force_stitch).await;
    } else {
        for s in to_render_standalone {
            render_slot(state.clone(), emitter, &s).await;
        }
    }
}

async fn render_slot(state: Arc<Mutex<PluginState>>, emitter: &HostEmitter, slot: &str) {
    let on_dial = is_dial_slot(slot);
    if on_dial {
        let stitched_opt = state.lock().await.stitched_now_playing_for(slot);
        if let Some(pair) = stitched_opt {
            render_stitched_pair(state, emitter, &pair, false).await;
            return;
        }
    }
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
    let (stitched_pairs, other_slots) = {
        let g = state.lock().await;
        let pairs = g.all_active_stitched_pairs();
        let mut stitched_slots: HashSet<String> = HashSet::new();
        for p in &pairs {
            stitched_slots.insert(p.left_slot.clone());
            stitched_slots.insert(p.right_slot.clone());
        }
        let others: Vec<String> = g
            .slots
            .keys()
            .filter(|s| !stitched_slots.contains(*s))
            .cloned()
            .collect();
        (pairs, others)
    };
    for pair in stitched_pairs {
        render_stitched_pair(state.clone(), emitter, &pair, false).await;
    }
    for s in other_slots {
        render_slot(state.clone(), emitter, &s).await;
    }
}

fn generate_sample_preview_cover(out_dir: &Path) -> Option<PathBuf> {
    let mut cover = image::RgbaImage::new(256, 256);
    for y in 0..256u32 {
        for x in 0..256u32 {
            let fx = x as f32 / 255.0;
            let fy = y as f32 / 255.0;
            let dx = fx - 0.35;
            let dy = fy - 0.35;
            let glow = (1.0 - (dx * dx + dy * dy).sqrt() * 1.45).clamp(0.0, 1.0);
            let r = (36.0 + 185.0 * fx + 60.0 * glow).clamp(0.0, 255.0) as u8;
            let g = (28.0 + 95.0 * (1.0 - fy) + 95.0 * glow).clamp(0.0, 255.0) as u8;
            let b = (115.0 + 130.0 * fy + 40.0 * (1.0 - fx)).clamp(0.0, 255.0) as u8;
            cover.put_pixel(x, y, image::Rgba([r, g, b, 255]));
        }
    }
    let path = out_dir.join("_sample_cover.png");
    cover.save(&path).ok()?;
    Some(path)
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
        let sample_cover = generate_sample_preview_cover(&out_dir);
        let cards: Vec<(&str, image::RgbaImage)> = vec![
            (
                "dial_now_playing",
                render::render_now_playing_dial_image(
                    "Office",
                    "Bohemian Rhapsody",
                    "Queen",
                    "playing",
                    72,
                    false,
                    sample_cover.as_deref(),
                ),
            ),
            (
                "stitched_playing",
                render::render_stitched_now_playing_image(&render::StitchedNowPlayingParams {
                    player_name: "Living Room",
                    title: "Livin' Loose",
                    artist: "George Clanton",
                    album: "Slide",
                    state: "playing",
                    volume: 74,
                    muted: false,
                    elapsed_secs: Some(102.0),
                    duration_secs: Some(243.0),
                    cover_path: sample_cover.as_deref(),
                    album_backdrop: false,
                    bg_opacity: 100,
                    show_progress: true,
                    accent_color: "#9146ff",
                    vol_hud_active: false,
                }),
            ),
            (
                "stitched_blurred_backdrop",
                render::render_stitched_now_playing_image(&render::StitchedNowPlayingParams {
                    player_name: "Living Room",
                    title: "Livin' Loose",
                    artist: "George Clanton",
                    album: "Slide",
                    state: "playing",
                    volume: 74,
                    muted: false,
                    elapsed_secs: Some(102.0),
                    duration_secs: Some(243.0),
                    cover_path: sample_cover.as_deref(),
                    album_backdrop: true,
                    bg_opacity: 100,
                    show_progress: true,
                    accent_color: "#9146ff",
                    vol_hud_active: false,
                }),
            ),
            (
                "stitched_volume_hud",
                render::render_stitched_now_playing_image(&render::StitchedNowPlayingParams {
                    player_name: "Living Room",
                    title: "Livin' Loose",
                    artist: "George Clanton",
                    album: "Slide",
                    state: "playing",
                    volume: 74,
                    muted: false,
                    elapsed_secs: Some(102.0),
                    duration_secs: Some(243.0),
                    cover_path: sample_cover.as_deref(),
                    album_backdrop: false,
                    bg_opacity: 100,
                    show_progress: true,
                    accent_color: "#9146ff",
                    vol_hud_active: true,
                }),
            ),
            (
                "stitched_muted_hud",
                render::render_stitched_now_playing_image(&render::StitchedNowPlayingParams {
                    player_name: "Living Room",
                    title: "Livin' Loose",
                    artist: "George Clanton",
                    album: "Slide",
                    state: "playing",
                    volume: 74,
                    muted: true,
                    elapsed_secs: Some(102.0),
                    duration_secs: Some(243.0),
                    cover_path: sample_cover.as_deref(),
                    album_backdrop: false,
                    bg_opacity: 100,
                    show_progress: true,
                    accent_color: "#9146ff",
                    vol_hud_active: true,
                }),
            ),
            (
                "stitched_transparent",
                render::render_stitched_now_playing_image(&render::StitchedNowPlayingParams {
                    player_name: "Living Room",
                    title: "Livin' Loose",
                    artist: "George Clanton",
                    album: "Slide",
                    state: "playing",
                    volume: 74,
                    muted: false,
                    elapsed_secs: Some(102.0),
                    duration_secs: Some(243.0),
                    cover_path: sample_cover.as_deref(),
                    album_backdrop: false,
                    bg_opacity: 0,
                    show_progress: true,
                    accent_color: "#9146ff",
                    vol_hud_active: false,
                }),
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
        device_dial_counts: HashMap::new(),
        stitch_vol_hud_until: HashMap::new(),
        stitch_vol_hud_was_active: HashMap::new(),
        stitch_last_track_skip: HashMap::new(),
        last_stitched_frame_sig: HashMap::new(),
        selected_player_id: initial_selected_player,
        playlist_track_counts: HashMap::new(),
        playlist_track_fetches_in_flight: HashSet::new(),
        dial_playlist_index: HashMap::new(),
        dial_playlist_launched_until: HashMap::new(),
        dial_player_index: HashMap::new(),
        ws_update_gen: Arc::new(AtomicU64::new(0)),
        last_stalled_reconcile: None,
        pending_volume_targets: HashMap::new(),
        volume_workers_active: HashSet::new(),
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
                .run_ws_loop(move |ws_update| {
                    let st = ws_state.clone();
                    let em = ws_emitter.clone();
                    tokio::spawn(async move {
                        let only_stitched_timing = match ws_update {
                            MassWsUpdate::ReplaceAll(mut updated_players) => {
                                let mut guard = st.lock().await;
                                guard.ws_update_gen.fetch_add(1, Ordering::Relaxed);
                                let now = Instant::now();
                                for p in &mut updated_players {
                                    let pid = p.player_id.clone();
                                    let pending = guard.pending_volume_targets.get_mut(&pid);
                                    apply_volume_echo_guard(p, pending, now);
                                }
                                guard.players = updated_players;
                                false
                            }
                            MassWsUpdate::UpsertPlayer(mut up) => {
                                let mut guard = st.lock().await;
                                guard.ws_update_gen.fetch_add(1, Ordering::Relaxed);
                                let now = Instant::now();
                                let pid = up.player_id.clone();
                                let pending = guard.pending_volume_targets.get_mut(&pid);
                                apply_volume_echo_guard(&mut up, pending, now);
                                if let Some(ex) = guard
                                    .players
                                    .iter_mut()
                                    .find(|p| p.player_id == up.player_id)
                                {
                                    // Preserve queue-hydrated timing when partial `player_updated` omits it
                                    if up.media_title == ex.media_title
                                        && up.media_artist == ex.media_artist
                                    {
                                        if up.media_duration.is_none() {
                                            up.media_duration = ex.media_duration;
                                        }
                                        if up.media_elapsed.is_none() {
                                            up.media_elapsed = ex.estimated_elapsed_secs();
                                            up.media_elapsed_updated_at = Some(Instant::now());
                                        }
                                    }
                                    *ex = up;
                                } else {
                                    guard.players.push(up);
                                }
                                false
                            }
                            MassWsUpdate::QueueElapsed { player_id, elapsed } => {
                                let mut guard = st.lock().await;
                                guard.ws_update_gen.fetch_add(1, Ordering::Relaxed);
                                if let Some(p) = guard
                                    .players
                                    .iter_mut()
                                    .find(|p| p.player_id == player_id)
                                {
                                    p.media_elapsed = Some(elapsed);
                                    p.media_elapsed_updated_at = Some(Instant::now());
                                }
                                true
                            }
                        };
                        if only_stitched_timing {
                            let pairs = st.lock().await.all_active_stitched_pairs();
                            for pair in pairs {
                                render_stitched_pair(st.clone(), &em, &pair, false).await;
                            }
                        } else {
                            render_all_slots(st, &em).await;
                        }
                    });
                })
                .await;
        });
    }

    // Lightweight 500ms ticker for stitched progress bars and 3-second Volume HUD auto-hide
    {
        let tick_state = state.clone();
        let tick_emitter = emitter.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(500));
            loop {
                interval.tick().await;
                let (pairs_to_tick, stalled_reconcile_client) = {
                    let mut g = tick_state.lock().await;
                    let pairs = g.all_active_stitched_pairs();
                    let pairs_to_tick: Vec<StitchedPairInfo> = pairs
                        .into_iter()
                        .filter(|pair| {
                            let hud_now = g.is_stitch_vol_hud_active(&pair.device_key);
                            let hud_prev = g
                                .stitch_vol_hud_was_active
                                .get(&pair.device_key)
                                .copied()
                                .unwrap_or(false);
                            if hud_now || hud_prev {
                                return true;
                            }
                            g.slots
                                .get(&pair.left_slot)
                                .and_then(|inst| g.resolve_player(&inst.settings))
                                .map(|p| p.state == "playing")
                                .unwrap_or(false)
                        })
                        .collect();

                    // Self-heal if any playing track ran >=2.5s past its duration without a
                    // server push (missed track-boundary event or stale WebSocket).
                    let any_past_end = g
                        .slots
                        .values()
                        .any(|inst| {
                            g.resolve_player(&inst.settings)
                                .map(|p| p.is_past_track_end(2.5))
                                .unwrap_or(false)
                        });
                    let should_reconcile = any_past_end
                        && g.last_stalled_reconcile
                            .map(|t| t.elapsed() >= Duration::from_secs(6))
                            .unwrap_or(true);
                    let reconcile_client = if should_reconcile {
                        g.last_stalled_reconcile = Some(Instant::now());
                        Some(g.client.clone())
                    } else {
                        None
                    };
                    (pairs_to_tick, reconcile_client)
                };
                if let Some(rc_client) = stalled_reconcile_client {
                    let st_rec = tick_state.clone();
                    let em_rec = tick_emitter.clone();
                    tokio::spawn(async move {
                        if let Ok(mut fresh_players) = rc_client.get_players().await {
                            let changed = {
                                let mut g = st_rec.lock().await;
                                let now = Instant::now();
                                for p in &mut fresh_players {
                                    let pid = p.player_id.clone();
                                    let pending = g.pending_volume_targets.get_mut(&pid);
                                    apply_volume_echo_guard(p, pending, now);
                                }
                                let diff = players_media_changed(&g.players, &fresh_players);
                                g.players = fresh_players;
                                diff
                            };
                            if changed {
                                eprintln!(
                                    "[ballista-mass] End-of-track HTTP fallback detected track/state change — re-rendering & probing WebSocket"
                                );
                                rc_client.trigger_ws_resync();
                            }
                            render_all_slots(st_rec, &em_rec).await;
                        }
                    });
                }
                for pair in pairs_to_tick {
                    render_stitched_pair(tick_state.clone(), &tick_emitter, &pair, false).await;
                }
            }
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
                    let is_middle_np = {
                        let mut guard = state.lock().await;
                        if let (Some((dev_key, _)), Some(dc)) =
                            (split_device_and_dial(&slot), cmd.dial_count)
                        {
                            if dc >= 2 {
                                guard.device_dial_counts.insert(dev_key.clone(), dc);
                            }
                            guard.last_stitched_frame_sig.remove(&dev_key);
                        }
                        guard.slots.insert(
                            slot.clone(),
                            SlotInstance {
                                action_id: action_id.clone(),
                                settings,
                            },
                        );
                        action_stem(&action_id) == "NowPlayingAction"
                            && guard.middle_pair_for_slot(&slot).is_some()
                    };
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
                        if is_middle_np {
                            // Synchronize both middle dials (config rows + atomic stitched frame) so page switches never flash standalone
                            sync_middle_dial_slots(st, &em, &slot, true).await;
                        } else {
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
                        }
                    });
                }
            }
            "destroy_action" => {
                if let Some(slot) = cmd.slot {
                    let was_middle_np = {
                        let mut g = state.lock().await;
                        let middle = g
                            .slots
                            .get(&slot)
                            .map(|i| action_stem(&i.action_id) == "NowPlayingAction")
                            .unwrap_or(false)
                            && g.middle_pair_for_slot(&slot).is_some();
                        if let Some((dev_key, _)) = split_device_and_dial(&slot) {
                            g.last_stitched_frame_sig.remove(&dev_key);
                            g.stitch_vol_hud_until.remove(&dev_key);
                        }
                        g.slots.remove(&slot);
                        g.dial_playlist_index.remove(&slot);
                        g.dial_playlist_launched_until.remove(&slot);
                        g.dial_player_index.remove(&slot);
                        middle
                    };
                    if was_middle_np {
                        let st = state.clone();
                        let em = emitter.clone();
                        tokio::spawn(async move {
                            sync_middle_dial_slots(st, &em, &slot, true).await;
                        });
                    }
                }
            }
            "clear_all_actions" => {
                let mut g = state.lock().await;
                g.slots.clear();
                g.last_stitched_frame_sig.clear();
                g.stitch_vol_hud_until.clear();
                g.stitch_vol_hud_was_active.clear();
                g.dial_playlist_index.clear();
                g.dial_playlist_launched_until.clear();
                g.dial_player_index.clear();
            }
            "clear_device_actions" => {
                if let Some(dev_key) = cmd.slot {
                    let prefix = format!("{dev_key}::");
                    let mut g = state.lock().await;
                    g.slots.retain(|slot, _| !slot.starts_with(&prefix));
                    g.last_stitched_frame_sig.remove(&dev_key);
                    g.stitch_vol_hud_until.remove(&dev_key);
                    g.stitch_vol_hud_was_active.remove(&dev_key);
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
                    let is_middle_np = {
                        let mut guard = state.lock().await;
                        let middle = guard
                            .slots
                            .get(&slot)
                            .map(|i| action_stem(&i.action_id) == "NowPlayingAction")
                            .unwrap_or(false)
                            && guard.middle_pair_for_slot(&slot).is_some();
                        if let Some(inst) = guard.slots.get_mut(&slot) {
                            inst.settings = settings;
                        }
                        middle
                    };
                    let st = state.clone();
                    let em = emitter.clone();
                    tokio::spawn(async move {
                        if is_middle_np {
                            sync_middle_dial_slots(st, &em, &slot, true).await;
                        } else {
                            render_slot(st, &em, &slot).await;
                        }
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
                        let (updated_settings, is_middle_np) = {
                            let mut guard = st.lock().await;
                            let players_snap = guard.players.clone();
                            let playlists_snap = guard.playlists.clone();
                            let is_middle = guard.middle_pair_for_slot(&slot).is_some();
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
                            } else if stem == "NowPlayingAction" {
                                match idx {
                                    1 => {
                                        if let Some(val) = cmd.value {
                                            inst.settings
                                                .insert("volume_step".into(), json!(val.clamp(1.0, 20.0)));
                                        }
                                    }
                                    3 => {
                                        if let Some(active) = cmd.active {
                                            inst.settings
                                                .insert("show_progress".into(), json!(active));
                                        }
                                    }
                                    4 => {
                                        if let Some(col) = cmd.color {
                                            inst.settings.insert("accent_color".into(), json!(col));
                                        }
                                    }
                                    6 => {
                                        if let Some(active) = cmd.active {
                                            inst.settings
                                                .insert("auto_dial_stitch".into(), json!(active));
                                        }
                                    }
                                    11 => {
                                        if let Some(active) = cmd.active {
                                            inst.settings.insert(
                                                "stitch_album_backdrop".into(),
                                                json!(active),
                                            );
                                        }
                                    }
                                    20 => {
                                        if let Some(val) = cmd.value {
                                            inst.settings.insert(
                                                "stitch_bg_opacity".into(),
                                                json!(val.round().clamp(0.0, 100.0) as u64),
                                            );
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
                            (s_clone, stem == "NowPlayingAction" && is_middle)
                        };
                        em.set_settings(&slot, updated_settings);
                        if is_middle_np {
                            sync_middle_dial_slots(st, &em, &slot, true).await;
                        } else {
                            let rows_opt = {
                                let g = st.lock().await;
                                g.slots
                                    .get(&slot)
                                    .map(|inst| g.build_action_config_rows(&slot, inst))
                            };
                            if let Some(rows) = rows_opt {
                                em.emit(&BridgeEvent::ActionConfigRows {
                                    slot: slot.clone(),
                                    rows,
                                });
                            }
                            render_slot(st, &em, &slot).await;
                        }
                    });
                }
            }
            "trigger_action_config_button" => {
                if let Some(slot) = cmd.slot {
                    let btn_idx = cmd.index.unwrap_or(usize::MAX);
                    let st = state.clone();
                    let em = emitter.clone();
                    tokio::spawn(async move {
                        if btn_idx == 10 {
                            let master_slot = {
                                let g = st.lock().await;
                                g.stitched_now_playing_for(&slot)
                                    .filter(|p| !p.is_left)
                                    .map(|p| p.left_slot)
                            };
                            if let Some(ms) = master_slot {
                                em.select_slot(&ms);
                            }
                            return;
                        }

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
            "device_sleep" => {
                // On wake/unlock, clear stitched-frame dedup signatures and force-re-emit active
                // stitched pairs so hardware immediately receives fresh frames (even if an
                // identical frame was emitted while screen-locked), and trigger a WebSocket
                // resync for the latest server snapshot.
                if cmd.sleeping == Some(false) {
                    let (client, pairs) = {
                        let mut g = state.lock().await;
                        let pairs = g.clear_stitched_sigs_for_wake(cmd.slot.as_deref());
                        (g.client.clone(), pairs)
                    };
                    client.trigger_ws_resync();
                    if !pairs.is_empty() {
                        let st = state.clone();
                        let em = emitter.clone();
                        tokio::spawn(async move {
                            for pair in pairs {
                                render_stitched_pair(st.clone(), &em, &pair, true).await;
                            }
                        });
                    }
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
    // Stitched 2-Dial Now Playing press: Left = Play/Pause, Right = Mute/Unmute + 3s Volume HUD
    if on_dial {
        let stitched_ctx = {
            let g = state.lock().await;
            g.stitched_now_playing_for(slot).map(|pair| {
                let master_settings = g.slots.get(&pair.left_slot).map(|i| &i.settings);
                let player = master_settings.and_then(|s| g.resolve_player(s).cloned());
                (pair, g.client.clone(), player)
            })
        };
        if let Some((pair, client, player_opt)) = stitched_ctx {
            let Some(player) = player_opt else {
                emitter.show_error(slot, 1);
                return;
            };
            if pair.is_left {
                let gen_before = state
                    .lock()
                    .await
                    .ws_update_gen
                    .load(Ordering::Relaxed);
                if client.player_command(&player.player_id, "play_pause").await.is_err() {
                    emitter.show_error(slot, 1);
                } else {
                    schedule_post_command_reconcile(state.clone(), emitter.clone(), gen_before);
                }
            } else {
                let new_muted = !player.volume_muted;
                {
                    let mut g = state.lock().await;
                    g.pending_volume_targets.remove(&player.player_id);
                    if let Some(p) = g.players.iter_mut().find(|p| p.player_id == player.player_id) {
                        p.volume_muted = new_muted;
                    }
                    g.arm_stitch_vol_hud(&pair.device_key);
                }
                render_stitched_pair(state.clone(), emitter, &pair, true).await;
                if client
                    .set_mute(&player.player_id, new_muted, player.is_group)
                    .await
                    .is_err()
                {
                    emitter.show_error(slot, 1);
                }
            }
            return;
        }
    }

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

    let gen_before = state
        .lock()
        .await
        .ws_update_gen
        .load(Ordering::Relaxed);

    let res = match stem {
        "NowPlayingAction" | "PlayPauseAction" => {
            client.player_command(&player.player_id, "play_pause").await
        }
        "PlayAction" => client.player_command(&player.player_id, "play").await,
        "PauseAction" => client.player_command(&player.player_id, "pause").await,
        "StopAction" => client.player_command(&player.player_id, "stop").await,
        "NextTrackAction" => client.player_command(&player.player_id, "next").await,
        "PreviousTrackAction" => client.player_command(&player.player_id, "previous").await,
        "VolumeAction" => {
            let new_muted = !player.volume_muted;
            {
                let mut g = state.lock().await;
                g.pending_volume_targets.remove(&player.player_id);
                if let Some(p) = g.players.iter_mut().find(|p| p.player_id == player.player_id) {
                    p.volume_muted = new_muted;
                }
            }
            render_all_slots(state.clone(), emitter).await;
            client
                .set_mute(&player.player_id, new_muted, player.is_group)
                .await
        }
        "VolumeUpAction" => {
            let step = inst
                .settings
                .get("volume_step")
                .and_then(|v| v.as_f64())
                .unwrap_or(5.0)
                .round() as i32;
            queue_volume_delta(state.clone(), emitter.clone(), &player.player_id, step, None).await;
            render_all_slots(state.clone(), emitter).await;
            Ok(())
        }
        "VolumeDownAction" => {
            let step = inst
                .settings
                .get("volume_step")
                .and_then(|v| v.as_f64())
                .unwrap_or(5.0)
                .round() as i32;
            queue_volume_delta(state.clone(), emitter.clone(), &player.player_id, -step, None).await;
            render_all_slots(state.clone(), emitter).await;
            Ok(())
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
    } else if matches!(
        stem,
        "NowPlayingAction"
            | "PlayPauseAction"
            | "PlayAction"
            | "PauseAction"
            | "StopAction"
            | "NextTrackAction"
            | "PreviousTrackAction"
            | "PlaylistAction"
    ) {
        schedule_post_command_reconcile(state, emitter.clone(), gen_before);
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

    // Stitched 2-Dial Now Playing turn:
    // Left dial = Prev/Next track (300ms debounced); Right dial = Volume ± + 3s Volume HUD
    if is_dial_slot(slot) {
        let stitched_ctx = {
            let g = state.lock().await;
            g.stitched_now_playing_for(slot).map(|pair| {
                let master_settings = g.slots.get(&pair.left_slot).map(|i| i.settings.clone());
                let player = master_settings
                    .as_ref()
                    .and_then(|s| g.resolve_player(s).cloned());
                (pair, g.client.clone(), master_settings.unwrap_or_default(), player)
            })
        };
        if let Some((pair, client, master_settings, player_opt)) = stitched_ctx {
            let Some(player) = player_opt else {
                return;
            };
            if pair.is_left {
                let allowed = {
                    let mut g = state.lock().await;
                    let now = Instant::now();
                    let ok = g
                        .stitch_last_track_skip
                        .get(&pair.device_key)
                        .map(|prev| now.duration_since(*prev) >= Duration::from_millis(300))
                        .unwrap_or(true);
                    if ok {
                        g.stitch_last_track_skip.insert(pair.device_key.clone(), now);
                    }
                    ok
                };
                if allowed {
                    let gen_before = state
                        .lock()
                        .await
                        .ws_update_gen
                        .load(Ordering::Relaxed);
                    let cmd_name = if delta > 0 { "next" } else { "previous" };
                    if client.player_command(&player.player_id, cmd_name).await.is_ok() {
                        schedule_post_command_reconcile(state.clone(), emitter.clone(), gen_before);
                    }
                }
            } else {
                let step = setting_f64(&master_settings, "volume_step", 5.0).round() as i32;
                queue_volume_delta(
                    state.clone(),
                    emitter.clone(),
                    &player.player_id,
                    delta * step,
                    Some(&pair.device_key),
                )
                .await;
                render_stitched_pair(state.clone(), emitter, &pair, true).await;
            }
            return;
        }
    }

    let ctx = {
        let g = state.lock().await;
        let Some(inst) = g.slots.get(slot).cloned() else {
            return;
        };
        let player = g.resolve_player(&inst.settings).cloned();
        (inst, player)
    };
    let (inst, player_opt) = ctx;
    let Some(player) = player_opt else {
        return;
    };

    let step = inst
        .settings
        .get("volume_step")
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0)
        .round() as i32;

    // Atomic optimistic update + coalesced serialized HTTP dispatch (prevents dial storms)
    queue_volume_delta(
        state.clone(),
        emitter.clone(),
        &player.player_id,
        delta * step,
        None,
    )
    .await;
    render_slot(state.clone(), emitter, slot).await;
}

async fn handle_touch_tap(
    state: Arc<Mutex<PluginState>>,
    emitter: &HostEmitter,
    slot: &str,
    norm_x: f64,
) {
    // On a Stitched 2-Dial Now Playing card, tapping either half mirrors its dial press
    // (Left half = Play/Pause, Right half = Mute/Unmute + 3s Volume HUD) with zero on-screen button clutter.
    if is_dial_slot(slot) && state.lock().await.stitched_now_playing_for(slot).is_some() {
        handle_press(state, emitter, slot).await;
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

    let stem = action_stem(&inst.action_id);
    if stem == "NowPlayingAction" {
        let Some(player) = player_opt else {
            return;
        };
        let gen_before = state
            .lock()
            .await
            .ws_update_gen
            .load(Ordering::Relaxed);
        let cmd = if norm_x < 0.33 {
            "previous"
        } else if norm_x > 0.67 {
            "next"
        } else {
            "play_pause"
        };
        if client.player_command(&player.player_id, cmd).await.is_err() {
            emitter.show_error(slot, 1);
        } else {
            schedule_post_command_reconcile(state, emitter.clone(), gen_before);
        }
    } else {
        handle_press(state, emitter, slot).await;
    }
}

fn players_media_changed(old: &[MassPlayer], fresh: &[MassPlayer]) -> bool {
    if old.len() != fresh.len() {
        return true;
    }
    for fp in fresh {
        let Some(op) = old.iter().find(|p| p.player_id == fp.player_id) else {
            return true;
        };
        if op.state != fp.state
            || op.media_title != fp.media_title
            || op.media_artist != fp.media_artist
            || op.media_album != fp.media_album
            || op.media_image_url != fp.media_image_url
        {
            return true;
        }
    }
    false
}

/// If an outbound HTTP playback command succeeds but no WebSocket push arrives within 900ms,
/// pull a fallback `players/all` snapshot over HTTP so the Now Playing card still updates.
fn schedule_post_command_reconcile(
    state: Arc<Mutex<PluginState>>,
    emitter: HostEmitter,
    gen_before: u64,
) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(900)).await;
        let (ws_gen, client) = {
            let g = state.lock().await;
            (g.ws_update_gen.clone(), g.client.clone())
        };
        if ws_gen.load(Ordering::Relaxed) != gen_before {
            return;
        }
        if let Ok(mut fresh_players) = client.get_players().await {
            let changed = {
                let mut g = state.lock().await;
                let now = Instant::now();
                for p in &mut fresh_players {
                    apply_volume_echo_guard(
                        p,
                        g.pending_volume_targets.get_mut(&p.player_id),
                        now,
                    );
                }
                let diff = players_media_changed(&g.players, &fresh_players);
                g.players = fresh_players;
                diff
            };
            if changed {
                eprintln!(
                    "[ballista-mass] Post-command HTTP fallback caught missed WS update — re-rendering"
                );
            }
            render_all_slots(state, &emitter).await;
        }
    });
}

/// Suppresses stale in-flight `volume_level` / `group_volume` WebSocket echoes while a
/// local dial turn or coalesced volume HTTP command is still settling.
/// Non-volume fields (track title, artwork, playback state, elapsed) always pass through.
fn apply_volume_echo_guard(
    incoming: &mut MassPlayer,
    pending: Option<&mut PendingVolumeOp>,
    now: Instant,
) {
    if let Some(op) = pending {
        if op.dirty || now < op.echo_guard_until {
            op.settled_server_vol = Some(incoming.volume_level);
            incoming.volume_level = op.target_vol;
            incoming.volume_muted = false;
        }
    }
}

/// Atomically applies `delta_vol` to the player's local volume state and schedules a
/// single serialized, coalesced HTTP volume worker per `player_id` so rapid dial spins
/// never flood Music Assistant with overlapping out-of-order requests.
async fn queue_volume_delta(
    state: Arc<Mutex<PluginState>>,
    emitter: HostEmitter,
    player_id: &str,
    delta_vol: i32,
    arm_stitch_device: Option<&str>,
) {
    let spawn_worker = {
        let mut g = state.lock().await;
        let now = Instant::now();
        let Some((cur_vol, is_group)) = g
            .players
            .iter()
            .find(|p| p.player_id == player_id)
            .map(|p| (p.volume_level, p.is_group))
        else {
            return;
        };
        let base_vol = g
            .pending_volume_targets
            .get(player_id)
            .filter(|op| op.dirty || now < op.echo_guard_until)
            .map(|op| op.target_vol)
            .unwrap_or(cur_vol);
        let new_vol = (base_vol as i32 + delta_vol).clamp(0, 100) as u8;
        if let Some(p) = g.players.iter_mut().find(|p| p.player_id == player_id) {
            p.volume_level = new_vol;
            p.volume_muted = false;
        }

        g.pending_volume_targets.insert(
            player_id.to_string(),
            PendingVolumeOp {
                target_vol: new_vol,
                is_group,
                dirty: true,
                last_input_at: now,
                echo_guard_until: now + Duration::from_millis(VOLUME_ECHO_GUARD_MS),
                settled_server_vol: None,
            },
        );
        if let Some(dk) = arm_stitch_device {
            g.arm_stitch_vol_hud(dk);
        }
        g.volume_workers_active.insert(player_id.to_string())
    };

    if !spawn_worker {
        return;
    }

    let pid = player_id.to_string();
    tokio::spawn(async move {
        let mut last_sent_at: Option<Instant> = None;
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;

            enum Step {
                Wait,
                Send(MassClient, u8, bool),
                Done(Option<u8>),
            }

            let step = {
                let mut g = state.lock().await;
                let now = Instant::now();
                let Some(op) = g.pending_volume_targets.get_mut(&pid) else {
                    g.volume_workers_active.remove(&pid);
                    return;
                };
                if op.dirty {
                    let idle_ready =
                        op.last_input_at.elapsed() >= Duration::from_millis(VOLUME_COALESCE_IDLE_MS);
                    let max_wait_ready = last_sent_at
                        .map(|t| t.elapsed() >= Duration::from_millis(VOLUME_COALESCE_MAX_WAIT_MS))
                        .unwrap_or(false);
                    if idle_ready || max_wait_ready {
                        let target = op.target_vol;
                        let is_group = op.is_group;
                        op.dirty = false;
                        op.settled_server_vol = None;
                        op.echo_guard_until = now + Duration::from_millis(VOLUME_ECHO_GUARD_MS);
                        Step::Send(g.client.clone(), target, is_group)
                    } else {
                        Step::Wait
                    }
                } else if now < op.echo_guard_until {
                    Step::Wait
                } else {
                    let settled = op.settled_server_vol.filter(|&sv| sv != op.target_vol);
                    g.pending_volume_targets.remove(&pid);
                    g.volume_workers_active.remove(&pid);
                    Step::Done(settled)
                }
            };

            match step {
                Step::Wait => continue,
                Step::Send(client, target_vol, is_group) => {
                    last_sent_at = Some(Instant::now());
                    if let Err(err) = client.set_volume(&pid, target_vol, is_group).await {
                        eprintln!(
                            "[ballista-mass] Volume update failed for '{pid}' (target={target_vol}%, group={is_group}): {err}"
                        );
                    }
                    let mut g = state.lock().await;
                    if let Some(op) = g.pending_volume_targets.get_mut(&pid) {
                        op.echo_guard_until =
                            Instant::now() + Duration::from_millis(VOLUME_SETTLE_GUARD_MS);
                    }
                }
                Step::Done(settled_vol_opt) => {
                    if let Some(sv) = settled_vol_opt {
                        let mut g = state.lock().await;
                        if let Some(p) = g.players.iter_mut().find(|p| p.player_id == pid) {
                            p.volume_level = sv;
                        }
                        drop(g);
                        render_all_slots(state, &emitter).await;
                    }
                    break;
                }
            }
        }
    });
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
    fn middle_dial_pair_and_slot_helpers_match_stream_deck_plus_and_xl() {
        assert_eq!(middle_dial_pair(4), Some((1, 2)));
        assert_eq!(middle_dial_pair(6), Some((2, 3)));
        assert_eq!(middle_dial_pair(1), None);

        assert_eq!(
            split_device_and_dial("sdplus_123::dial_1"),
            Some(("sdplus_123".to_string(), 1))
        );
        assert_eq!(
            split_device_and_dial("dial_2"),
            Some((String::new(), 2))
        );
        assert_eq!(split_device_and_dial("sdplus_123::key_0"), None);
        assert_eq!(compose_dial_slot("sdplus_123", 2), "sdplus_123::dial_2");
        assert_eq!(compose_dial_slot("", 1), "dial_1");
    }

    #[test]
    fn parse_player_extracts_track_duration_and_elapsed_time() {
        let item = json!({
            "player_id": "living_room",
            "display_name": "Living Room",
            "available": true,
            "playback_state": "paused",
            "volume_level": 64,
            "volume_muted": false,
            "current_media": {
                "title": "Livin' Loose",
                "artist": "George Clanton",
                "album": "Slide",
                "duration": 243.0,
                "elapsed_time": 102.0
            }
        });
        let p = mass_api::parse_player(&item, "http://localhost:8095").unwrap();
        assert_eq!(p.media_title, "Livin' Loose");
        assert_eq!(p.media_album, "Slide");
        assert_eq!(p.media_duration, Some(243.0));
        assert_eq!(p.media_elapsed, Some(102.0));
        assert_eq!(p.estimated_elapsed_secs(), Some(102.0));
    }

    #[test]
    fn base64_encoder_matches_rfc4648_vectors() {
        assert_eq!(protocol::encode_base64(b""), "");
        assert_eq!(protocol::encode_base64(b"f"), "Zg==");
        assert_eq!(protocol::encode_base64(b"fo"), "Zm8=");
        assert_eq!(protocol::encode_base64(b"foo"), "Zm9v");
        assert_eq!(protocol::encode_base64(b"foobar"), "Zm9vYmFy");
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

    #[test]
    fn ws_watchdog_detects_sleep_jump_idle_ping_and_pong_timeout() {
        use mass_api::{evaluate_ws_watchdog, WsWatchdogAction};

        // Healthy active traffic -> continue
        assert_eq!(
            evaluate_ws_watchdog(Some(Duration::from_secs(5)), Duration::from_secs(4), None),
            WsWatchdogAction::Continue
        );
        // Idle >= 20s with no pending ping -> send ping
        assert_eq!(
            evaluate_ws_watchdog(Some(Duration::from_secs(5)), Duration::from_secs(20), None),
            WsWatchdogAction::SendPing
        );
        // Pending ping < 10s -> wait for pong
        assert_eq!(
            evaluate_ws_watchdog(
                Some(Duration::from_secs(5)),
                Duration::from_secs(25),
                Some(Duration::from_secs(5))
            ),
            WsWatchdogAction::Continue
        );
        // Pending ping >= 10s -> dead/half-open socket -> reconnect
        assert_eq!(
            evaluate_ws_watchdog(
                Some(Duration::from_secs(5)),
                Duration::from_secs(30),
                Some(Duration::from_secs(10))
            ),
            WsWatchdogAction::ReconnectPongTimeout
        );
        // Host sleep/suspend jump (e.g. 4 hours across a 5s tick) -> immediate reconnect
        assert_eq!(
            evaluate_ws_watchdog(
                Some(Duration::from_secs(14400)),
                Duration::from_secs(1),
                None
            ),
            WsWatchdogAction::ReconnectSleepJump
        );
        // Backward NTP clock adjustment (None) -> never false-reconnect
        assert_eq!(
            evaluate_ws_watchdog(None, Duration::from_secs(2), None),
            WsWatchdogAction::Continue
        );
    }

    #[test]
    fn player_is_past_track_end_and_media_diff_detect_stalled_tracks() {
        let mut p = mk_player("home", "Home Speaker Group", "playing");
        p.media_title = "Astral Projection".into();
        p.media_duration = Some(200.0);
        p.media_elapsed = Some(195.0);
        p.media_elapsed_updated_at = Some(Instant::now());
        assert!(!p.is_past_track_end(2.5));

        // Simulate track running past duration + grace without server push
        p.media_elapsed = Some(203.0);
        assert!(p.is_past_track_end(2.5));

        // Paused player at end of track should not trigger stall reconciliation
        p.state = "paused".into();
        assert!(!p.is_past_track_end(2.5));

        let mut p2 = p.clone();
        assert!(!players_media_changed(&[p.clone()], &[p2.clone()]));
        p2.media_title = "Depths (Pt. I)".into();
        assert!(players_media_changed(&[p], &[p2]));
    }

    #[test]
    fn parse_player_prefers_group_volume_for_speaker_groups_and_individual_volume_otherwise() {
        let group_json = json!({
            "player_id": "home_group",
            "display_name": "Home Speaker Group",
            "type": "group",
            "available": true,
            "playback_state": "playing",
            "volume_level": 54,
            "volume_muted": false,
            "group_volume": 84,
            "group_volume_muted": true,
            "group_members": ["kitchen", "bedroom"]
        });
        let gp = mass_api::parse_player(&group_json, "http://localhost:8095").unwrap();
        assert!(gp.is_group);
        assert_eq!(gp.volume_level, 84);
        assert!(gp.volume_muted);

        let solo_json = json!({
            "player_id": "kitchen",
            "display_name": "Kitchen",
            "type": "player",
            "available": true,
            "playback_state": "playing",
            "volume_level": 62,
            "volume_muted": false,
            "group_volume": 84,
            "group_members": []
        });
        let sp = mass_api::parse_player(&solo_json, "http://localhost:8095").unwrap();
        assert!(!sp.is_group);
        assert_eq!(sp.volume_level, 62);
        assert!(!sp.volume_muted);
    }

    #[test]
    fn volume_echo_guard_blocks_stale_ws_echoes_but_preserves_track_updates_and_settles() {
        let now = Instant::now();
        let mut op = PendingVolumeOp {
            target_vol: 65,
            is_group: true,
            dirty: false,
            last_input_at: now,
            echo_guard_until: now + Duration::from_secs(1),
            settled_server_vol: None,
        };

        // Incoming stale Chromecast bounce (23%) with a brand-new song title
        let mut incoming = mk_player("home_group", "Home Speaker Group", "playing");
        incoming.volume_level = 23;
        incoming.volume_muted = true;
        incoming.media_title = "New Song".into();

        apply_volume_echo_guard(&mut incoming, Some(&mut op), now);
        assert_eq!(incoming.volume_level, 65, "must keep optimistic volume during guard window");
        assert!(!incoming.volume_muted);
        assert_eq!(incoming.media_title, "New Song", "non-volume updates must still flow");
        assert_eq!(op.settled_server_vol, Some(23));

        // Once guard expires and dirty == false, server updates pass through normally
        let after_guard = op.echo_guard_until + Duration::from_millis(10);
        let mut settled_in = mk_player("home_group", "Home Speaker Group", "playing");
        settled_in.volume_level = 64;
        apply_volume_echo_guard(&mut settled_in, Some(&mut op), after_guard);
        assert_eq!(settled_in.volume_level, 64);
    }

    #[test]
    fn wake_clears_stitched_dedup_signatures_per_device_and_globally() {
        let mut st = PluginState {
            plugin_dir: PathBuf::from("."),
            data_dir: PathBuf::from("."),
            cache_dir: PathBuf::from("."),
            client: MassClient::new(MassConfig::default(), PathBuf::from(".")),
            slots: HashMap::new(),
            players: Vec::new(),
            playlists: Vec::new(),
            playlist_track_counts: HashMap::new(),
            playlist_track_fetches_in_flight: HashSet::new(),
            dial_playlist_index: HashMap::new(),
            dial_playlist_launched_until: HashMap::new(),
            dial_player_index: HashMap::new(),
            device_dial_counts: HashMap::new(),
            stitch_vol_hud_until: HashMap::new(),
            stitch_vol_hud_was_active: HashMap::new(),
            stitch_last_track_skip: HashMap::new(),
            last_stitched_frame_sig: HashMap::new(),
            selected_player_id: None,
            pending_volume_targets: HashMap::new(),
            volume_workers_active: HashSet::new(),
            ws_update_gen: Arc::new(AtomicU64::new(0)),
            last_stalled_reconcile: None,
            connection_status: String::new(),
            login_status: String::new(),
            draft_username: String::new(),
            draft_password: String::new(),
        };
        st.device_dial_counts.insert("DECK_A".into(), 4);
        st.device_dial_counts.insert("DECK_B".into(), 4);
        for dev in ["DECK_A", "DECK_B"] {
            for dial in ["dial_1", "dial_2"] {
                st.slots.insert(
                    format!("{dev}::{dial}"),
                    SlotInstance {
                        action_id: format!("{PLUGIN_ID}::NowPlayingAction"),
                        settings: HashMap::new(),
                    },
                );
            }
            st.last_stitched_frame_sig
                .insert(dev.into(), format!("sig-{dev}"));
        }

        // Scoped wake on DECK_A clears only DECK_A's dedup sig and returns only DECK_A's pair
        let woke_a = st.clear_stitched_sigs_for_wake(Some("DECK_A"));
        assert_eq!(woke_a.len(), 1);
        assert_eq!(woke_a[0].device_key, "DECK_A");
        assert!(!st.last_stitched_frame_sig.contains_key("DECK_A"));
        assert!(st.last_stitched_frame_sig.contains_key("DECK_B"));

        // Global wake (no device key) clears remaining signatures and returns both stitched pairs
        st.last_stitched_frame_sig
            .insert("DECK_A".into(), "sig-A2".into());
        let woke_all = st.clear_stitched_sigs_for_wake(None);
        assert_eq!(woke_all.len(), 2);
        assert!(st.last_stitched_frame_sig.is_empty());
    }
}
