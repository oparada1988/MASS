use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, RwLock};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MassConfig {
    pub server_url: String,
    pub token: String,
    #[serde(default = "default_true")]
    pub allow_insecure_tls: bool,
    #[serde(default)]
    pub selected_player_id: Option<String>,
}

fn default_true() -> bool {
    true
}

impl Default for MassConfig {
    fn default() -> Self {
        Self {
            server_url: "http://localhost:8095".to_string(),
            token: String::new(),
            allow_insecure_tls: true,
            selected_player_id: None,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct MassPlayer {
    pub player_id: String,
    pub name: String,
    pub available: bool,
    pub is_group: bool,
    pub state: String, // "playing", "paused", "idle"
    pub volume_level: u8,
    pub volume_muted: bool,
    pub media_title: String,
    pub media_artist: String,
    pub media_album: String,
    pub media_image_url: Option<String>,
    pub media_duration: Option<f64>,
    pub media_elapsed: Option<f64>,
    pub media_elapsed_updated_at: Option<Instant>,
}

impl MassPlayer {
    /// Estimates current playback position in seconds, advancing live while `state == "playing"`.
    pub fn estimated_elapsed_secs(&self) -> Option<f64> {
        let base = self.media_elapsed?;
        let mut secs = base.max(0.0);
        if self.state == "playing" {
            if let Some(updated_at) = self.media_elapsed_updated_at {
                secs += updated_at.elapsed().as_secs_f64();
            }
        }
        if let Some(dur) = self.media_duration.filter(|&d| d > 0.0) {
            secs = secs.min(dur);
        }
        Some(secs)
    }

    /// Returns true if the track is marked `playing` and local elapsed estimation has
    /// run past `media_duration + grace_secs` without a fresh server update (indicates a
    /// missed track-boundary event or stale WebSocket).
    pub fn is_past_track_end(&self, grace_secs: f64) -> bool {
        if self.state != "playing" {
            return false;
        }
        let (Some(dur), Some(base), Some(updated_at)) = (
            self.media_duration.filter(|&d| d > 0.0),
            self.media_elapsed,
            self.media_elapsed_updated_at,
        ) else {
            return false;
        };
        let raw_elapsed = base.max(0.0) + updated_at.elapsed().as_secs_f64();
        raw_elapsed >= dur + grace_secs.max(0.0)
    }
}

#[derive(Debug, Clone, Default)]
pub struct MassPlaylist {
    pub uri: String,
    pub item_id: String,
    pub provider: String,
    pub name: String,
    pub image_url: Option<String>,
    pub track_count: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum MassWsUpdate {
    ReplaceAll(Vec<MassPlayer>),
    UpsertPlayer(MassPlayer),
    QueueElapsed { player_id: String, elapsed: f64 },
}

#[derive(Clone)]
pub struct MassClient {
    config: Arc<RwLock<MassConfig>>,
    cache_dir: PathBuf,
    ws_wakeup: Arc<Notify>,
}

const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const WS_WATCHDOG_TICK: Duration = Duration::from_secs(5);
const WS_PING_IDLE_SECS: u64 = 20;
const WS_PONG_TIMEOUT_SECS: u64 = 10;
/// If wall-clock time advances by more than this across a 5-second watchdog tick,
/// the host suspended/slept and any TCP WebSocket is likely half-open.
const WS_SLEEP_JUMP_SECS: u64 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WsWatchdogAction {
    Continue,
    SendPing,
    ReconnectSleepJump,
    ReconnectPongTimeout,
}

pub(crate) fn evaluate_ws_watchdog(
    wall_elapsed: Option<Duration>,
    since_last_rx: Duration,
    pending_ping_elapsed: Option<Duration>,
) -> WsWatchdogAction {
    if let Some(w) = wall_elapsed {
        if w >= Duration::from_secs(WS_SLEEP_JUMP_SECS) {
            return WsWatchdogAction::ReconnectSleepJump;
        }
    }
    if let Some(p) = pending_ping_elapsed {
        if p >= Duration::from_secs(WS_PONG_TIMEOUT_SECS) {
            return WsWatchdogAction::ReconnectPongTimeout;
        }
        return WsWatchdogAction::Continue;
    }
    if since_last_rx >= Duration::from_secs(WS_PING_IDLE_SECS) {
        return WsWatchdogAction::SendPing;
    }
    WsWatchdogAction::Continue
}

impl MassClient {
    pub fn new(config: MassConfig, cache_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(cache_dir.join("covers"));
        Self {
            config: Arc::new(RwLock::new(config)),
            cache_dir,
            ws_wakeup: Arc::new(Notify::new()),
        }
    }

    /// Signals `run_ws_loop` (e.g. on system wake/unlock via `device_sleep`) to immediately
    /// verify/reconnect the WebSocket and pull a fresh player snapshot.
    pub fn trigger_ws_resync(&self) {
        self.ws_wakeup.notify_one();
    }

    pub async fn get_config(&self) -> MassConfig {
        self.config.read().await.clone()
    }

    pub async fn set_config(&self, cfg: MassConfig) {
        *self.config.write().await = cfg;
    }

    fn normalize_base_url(raw: &str) -> String {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return String::new();
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed.to_string()
        } else {
            format!("http://{trimmed}")
        }
    }

    fn build_http(allow_insecure: bool, timeout_secs: u64) -> Result<reqwest::Client, String> {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .danger_accept_invalid_certs(allow_insecure)
            .user_agent("Ballista-MASS/1.0")
            .build()
            .map_err(|e| format!("HTTP client error: {e}"))
    }

    async fn send_http(
        &self,
        endpoint: &str,
        method: reqwest::Method,
        payload: Option<Value>,
        override_token: Option<&str>,
        timeout_secs: u64,
    ) -> Result<Value, String> {
        let cfg = self.get_config().await;
        let base = Self::normalize_base_url(&cfg.server_url);
        if base.is_empty() {
            return Err("Server URL is not configured".to_string());
        }

        let client = Self::build_http(cfg.allow_insecure_tls, timeout_secs)?;
        let url = format!("{base}{endpoint}");
        let mut req = client.request(method, &url);

        let tok = override_token.unwrap_or(cfg.token.as_str()).trim();
        if !tok.is_empty() {
            req = req.bearer_auth(tok);
        }
        if let Some(body) = payload {
            req = req.json(&body);
        }

        let resp = req.send().await.map_err(|e| format!("Request failed: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("HTTP {} on {}: {}", status.as_u16(), endpoint, text));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).or_else(|_| Ok(Value::String(text)))
    }

    pub async fn send_command(
        &self,
        command: &str,
        args: Value,
        override_token: Option<&str>,
    ) -> Result<Value, String> {
        let payload = json!({
            "message_id": Uuid::new_v4().to_string(),
            "command": command,
            "args": args,
        });
        let res = self
            .send_http("/api", reqwest::Method::POST, Some(payload), override_token, 8)
            .await?;

        if let Some(obj) = res.as_object() {
            if let Some(err) = obj.get("error").filter(|v| !v.is_null()) {
                return Err(format!("RPC error on '{command}': {err}"));
            }
            if let Some(result) = obj.get("result") {
                return Ok(result.clone());
            }
        }
        Ok(res)
    }

    pub async fn test_connection(&self) -> (bool, String, Vec<MassPlayer>) {
        let cfg = self.get_config().await;
        if cfg.server_url.trim().is_empty() {
            return (false, "Server URL is required".into(), Vec::new());
        }

        let version_str = match self
            .send_http("/info", reqwest::Method::GET, None, None, 5)
            .await
        {
            Ok(v) => v
                .get("server_version")
                .and_then(|s| s.as_str())
                .unwrap_or("2.x")
                .to_string(),
            Err(_) => "2.x".to_string(),
        };

        match self.get_players().await {
            Ok(players) => (
                true,
                format!(
                    "Connected to Music Assistant v{} • {} player(s)",
                    version_str,
                    players.len()
                ),
                players,
            ),
            Err(e) => {
                let hint = if cfg.server_url.contains(":8123") {
                    " (Port 8123 is Home Assistant — Music Assistant uses port 8095)"
                } else {
                    ""
                };
                (false, format!("Connection failed: {e}{hint}"), Vec::new())
            }
        }
    }

    pub async fn login_and_create_token(
        &self,
        username: &str,
        password: &str,
    ) -> Result<String, String> {
        let login_body = json!({
            "username": username,
            "password": password,
        });

        let mut session_token: Option<String> = None;
        if let Ok(v) = self
            .send_http("/auth/login", reqwest::Method::POST, Some(login_body.clone()), Some(""), 8)
            .await
        {
            session_token = v
                .get("access_token")
                .or_else(|| v.get("token"))
                .and_then(|s| s.as_str())
                .map(|s| s.to_string());
        }

        if session_token.is_none() {
            if let Ok(v) = self.send_command("auth/login", login_body, Some("")).await {
                session_token = v
                    .get("access_token")
                    .or_else(|| v.get("token"))
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string());
            }
        }

        let session_tok = session_token.ok_or_else(|| {
            if self
                .config
                .try_read()
                .map(|c| c.server_url.contains(":8123"))
                .unwrap_or(false)
            {
                "Login failed — Port 8123 is Home Assistant; use Music Assistant port 8095 (e.g. http://host:8095)".to_string()
            } else {
                "Login failed — check credentials and Server URL (default port 8095)".to_string()
            }
        })?;

        // Mint a persistent long-lived token named "Ballista"
        let long_lived = match self
            .send_command(
                "auth/create_token",
                json!({ "name": "Ballista" }),
                Some(&session_tok),
            )
            .await
        {
            Ok(Value::String(s)) if !s.is_empty() => Some(s),
            Ok(Value::Object(map)) => map
                .get("token")
                .or_else(|| map.get("access_token"))
                .and_then(|s| s.as_str())
                .map(|s| s.to_string()),
            _ => None,
        };

        let final_tok = long_lived.unwrap_or(session_tok);
        {
            let mut guard = self.config.write().await;
            guard.token = final_tok.clone();
        }
        Ok(final_tok)
    }

    pub async fn get_players(&self) -> Result<Vec<MassPlayer>, String> {
        let base = Self::normalize_base_url(&self.get_config().await.server_url);
        let res = self.send_command("players/all", json!({}), None).await?;
        let arr = res
            .as_array()
            .ok_or_else(|| "Unexpected response from players/all".to_string())?;
        let mut players: Vec<MassPlayer> = arr
            .iter()
            .filter_map(|item| parse_player(item, &base))
            .collect();

        // Fallback: if any active player lacks duration/elapsed on `players/all`, hydrate from `player_queues/all`.
        let needs_queue_timing = players.iter().any(|p| {
            (p.state == "playing" || p.state == "paused")
                && (p.media_duration.is_none() || p.media_elapsed.is_none())
        });
        if needs_queue_timing {
            if let Ok(q_res) = self.send_command("player_queues/all", json!({}), None).await {
                if let Some(q_arr) = q_res.as_array() {
                    apply_queue_timings(&mut players, q_arr);
                }
            }
        }
        Ok(players)
    }

    pub async fn get_playlists(&self) -> Result<Vec<MassPlaylist>, String> {
        let base = Self::normalize_base_url(&self.get_config().await.server_url);
        let res = match self
            .send_command("music/playlists/library_items", json!({ "limit": 200 }), None)
            .await
        {
            Ok(v) => v,
            Err(_) => {
                self.send_command("music/playlists", json!({ "limit": 200 }), None)
                    .await?
            }
        };

        let items = if let Some(arr) = res.as_array() {
            arr.as_slice()
        } else if let Some(arr) = res.get("items").and_then(|v| v.as_array()) {
            arr.as_slice()
        } else {
            &[]
        };

        let mut list = Vec::new();
        for item in items {
            if let Some(pl) = parse_playlist(item, &base) {
                list.push(pl);
            }
        }
        Ok(list)
    }

    /// Fetches the song/track count for a Music Assistant playlist via `music/playlists/playlist_tracks`.
    pub async fn get_playlist_track_count(&self, pl: &MassPlaylist) -> Option<usize> {
        if let Some(n) = pl.track_count {
            return Some(n);
        }
        if pl.item_id.is_empty() || pl.provider.is_empty() {
            return None;
        }
        let res = match self
            .send_command(
                "music/playlists/playlist_tracks",
                json!({
                    "item_id": pl.item_id,
                    "provider_instance_id_or_domain": pl.provider,
                    "in_library_only": false,
                }),
                None,
            )
            .await
        {
            Ok(v) => v,
            Err(_) => self
                .send_command(
                    "music/playlists/playlist_tracks",
                    json!({
                        "item_id": pl.item_id,
                        "provider_instance_id_or_domain": pl.provider,
                    }),
                    None,
                )
                .await
                .ok()?,
        };
        parse_track_count_response(&res)
    }

    /// Strictly passes only `player_id` to `players/cmd/*` and only `queue_id` to `player_queues/*`
    /// (fixes Music Assistant v2.3+ strict schema validation).
    pub async fn player_command(&self, player_id: &str, action: &str) -> Result<(), String> {
        if player_id.is_empty() {
            return Err("Missing player_id".into());
        }
        let (primary_cmd, primary_key, fallback_cmd, fallback_key) = match action {
            "play" => ("players/cmd/play", "player_id", "player_queues/play", "queue_id"),
            "pause" => ("players/cmd/pause", "player_id", "player_queues/pause", "queue_id"),
            "play_pause" => ("players/cmd/play_pause", "player_id", "player_queues/play_pause", "queue_id"),
            "stop" => ("players/cmd/stop", "player_id", "player_queues/stop", "queue_id"),
            "next" => ("players/cmd/next", "player_id", "player_queues/next", "queue_id"),
            "previous" => ("players/cmd/previous", "player_id", "player_queues/previous", "queue_id"),
            other => return Err(format!("Unsupported player command: {other}")),
        };

        if self
            .send_command(primary_cmd, json!({ primary_key: player_id }), None)
            .await
            .is_ok()
        {
            return Ok(());
        }
        self.send_command(fallback_cmd, json!({ fallback_key: player_id }), None)
            .await
            .map(|_| ())
    }

    pub async fn set_volume(
        &self,
        player_id: &str,
        volume_level: u8,
        is_group: bool,
    ) -> Result<(), String> {
        let lvl = volume_level.min(100);
        if is_group
            && self
                .send_command(
                    "players/cmd/group_volume",
                    json!({ "player_id": player_id, "volume_level": lvl }),
                    None,
                )
                .await
                .is_ok()
        {
            return Ok(());
        }
        self.send_command(
            "players/cmd/volume_set",
            json!({ "player_id": player_id, "volume_level": lvl }),
            None,
        )
        .await
        .map(|_| ())
    }

    pub async fn set_mute(
        &self,
        player_id: &str,
        muted: bool,
        is_group: bool,
    ) -> Result<(), String> {
        if is_group
            && self
                .send_command(
                    "players/cmd/group_volume_mute",
                    json!({ "player_id": player_id, "muted": muted }),
                    None,
                )
                .await
                .is_ok()
        {
            return Ok(());
        }
        self.send_command(
            "players/cmd/volume_mute",
            json!({ "player_id": player_id, "muted": muted }),
            None,
        )
        .await
        .map(|_| ())
    }

    pub async fn play_playlist(
        &self,
        player_id: &str,
        playlist_uri: &str,
        option: &str,
    ) -> Result<(), String> {
        if self
            .send_command(
                "player_queues/play_media",
                json!({
                    "queue_id": player_id,
                    "media": playlist_uri,
                    "option": option,
                }),
                None,
            )
            .await
            .is_ok()
        {
            return Ok(());
        }

        self.send_command(
            "players/cmd/play_media",
            json!({
                "player_id": player_id,
                "uri": playlist_uri,
                "option": option,
            }),
            None,
        )
        .await
        .map(|_| ())
    }

    pub async fn download_artwork(&self, image_url: &str) -> Option<PathBuf> {
        if image_url.trim().is_empty() {
            return None;
        }
        let covers_dir = self.cache_dir.join("covers");
        let _ = std::fs::create_dir_all(&covers_dir);

        let mut hasher = Sha256::new();
        hasher.update(image_url.as_bytes());
        let hash_hex = format!("{:x}", hasher.finalize());
        let dest = covers_dir.join(format!("{}.png", &hash_hex[..24]));

        if dest.is_file() && std::fs::metadata(&dest).map(|m| m.len() > 0).unwrap_or(false) {
            return Some(dest);
        }

        let cfg = self.get_config().await;
        let base = Self::normalize_base_url(&cfg.server_url);
        let client = Self::build_http(cfg.allow_insecure_tls, 10).ok()?;
        let mut req = client.get(image_url);
        if !cfg.token.is_empty() && !base.is_empty() && image_url.starts_with(&base) {
            req = req.bearer_auth(&cfg.token);
        }

        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        if bytes.is_empty() {
            return None;
        }

        // Normalize downloaded JPEG/WebP/PNG to clean PNG for reliable GTK & hardware decoding
        let tmp = covers_dir.join(format!("{}.tmp.png", &hash_hex[..24]));
        if let Ok(img) = image::load_from_memory(&bytes) {
            if img.save_with_format(&tmp, image::ImageFormat::Png).is_ok() {
                let _ = std::fs::rename(&tmp, &dest);
                return Some(dest);
            }
        }
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &dest);
            return Some(dest);
        }
        None
    }

    /// Persistent Music Assistant WebSocket (`/ws`) listener pushing real-time
    /// `player_updated` / `queue_updated` / `queue_time_updated` updates into the plugin state.
    /// Includes client-initiated Ping/Pong keepalive, wall-clock suspend/resume detection,
    /// and host `device_sleep` wake recovery so half-open sockets never freeze Now Playing.
    pub async fn run_ws_loop<F>(&self, mut on_update: F)
    where
        F: FnMut(MassWsUpdate) + Send + 'static,
    {
        let mut backoff_secs = 2u64;
        loop {
            let cfg = self.get_config().await;
            let base = Self::normalize_base_url(&cfg.server_url);
            if base.is_empty() {
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }

            let ws_url = if let Some(rest) = base.strip_prefix("https://") {
                format!("wss://{rest}/ws")
            } else if let Some(rest) = base.strip_prefix("http://") {
                format!("ws://{rest}/ws")
            } else {
                format!("ws://{base}/ws")
            };

            let connect_res =
                tokio::time::timeout(WS_CONNECT_TIMEOUT, tokio_tungstenite::connect_async(&ws_url))
                    .await;

            match connect_res {
                Ok(Ok((ws_stream, _))) => {
                    backoff_secs = 2;
                    let connected_at = Instant::now();
                    eprintln!("[ballista-mass] Connected to Music Assistant WebSocket ({ws_url})");
                    let (mut write, mut read) = ws_stream.split();

                    // Authenticate WebSocket session when token is set (Music Assistant v2.7+)
                    let mut auth_msg_id: Option<String> = None;
                    if !cfg.token.trim().is_empty() {
                        let mid = format!("auth_{}", Uuid::new_v4());
                        let auth_msg = json!({
                            "message_id": mid,
                            "command": "auth",
                            "args": { "token": cfg.token.trim() }
                        });
                        auth_msg_id = Some(mid);
                        if !matches!(
                            tokio::time::timeout(
                                WS_WRITE_TIMEOUT,
                                write.send(Message::Text(auth_msg.to_string().into())),
                            )
                            .await,
                            Ok(Ok(()))
                        ) {
                            eprintln!("[ballista-mass] WebSocket auth send failed; reconnecting");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            continue;
                        }
                    }

                    // Initial players snapshot
                    if let Ok(players) = self.get_players().await {
                        on_update(MassWsUpdate::ReplaceAll(players));
                    }

                    // Also request players/all over WS in case HTTP needed WS auth first
                    let players_msg = json!({
                        "message_id": "init_players",
                        "command": "players/all",
                        "args": {}
                    });
                    if !matches!(
                        tokio::time::timeout(
                            WS_WRITE_TIMEOUT,
                            write.send(Message::Text(players_msg.to_string().into())),
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        eprintln!("[ballista-mass] WebSocket init_players send failed; reconnecting");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }

                    let cfg_snapshot = cfg.clone();
                    let mut config_poll = tokio::time::interval(Duration::from_secs(3));
                    config_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    let mut watchdog_tick = tokio::time::interval(WS_WATCHDOG_TICK);
                    watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    // Consume initial immediate ticks so we don't fire on t=0
                    config_poll.tick().await;
                    watchdog_tick.tick().await;

                    let mut last_rx = Instant::now();
                    let mut pending_ping_sent: Option<Instant> = None;
                    let mut last_wall = SystemTime::now();

                    loop {
                        tokio::select! {
                            _ = config_poll.tick() => {
                                let latest = self.get_config().await;
                                if latest.server_url != cfg_snapshot.server_url || latest.token != cfg_snapshot.token {
                                    eprintln!("[ballista-mass] Server URL or token changed; reconnecting WebSocket");
                                    break;
                                }
                            }
                            _ = self.ws_wakeup.notified() => {
                                // Debounce bursty wake signals (e.g. multiple Stream Decks waking simultaneously)
                                if connected_at.elapsed() >= Duration::from_secs(2) {
                                    eprintln!("[ballista-mass] Wake/resync signal received — reconnecting WebSocket & refreshing state");
                                    break;
                                }
                            }
                            _ = watchdog_tick.tick() => {
                                let now_wall = SystemTime::now();
                                let wall_elapsed = now_wall.duration_since(last_wall).ok();
                                last_wall = now_wall;

                                let action = evaluate_ws_watchdog(
                                    wall_elapsed,
                                    last_rx.elapsed(),
                                    pending_ping_sent.map(|t| t.elapsed()),
                                );
                                match action {
                                    WsWatchdogAction::Continue => {}
                                    WsWatchdogAction::ReconnectSleepJump => {
                                        eprintln!(
                                            "[ballista-mass] Detected system sleep/clock jump ({}s) — reconnecting WebSocket",
                                            wall_elapsed.map(|d| d.as_secs()).unwrap_or(0)
                                        );
                                        break;
                                    }
                                    WsWatchdogAction::ReconnectPongTimeout => {
                                        eprintln!(
                                            "[ballista-mass] WebSocket Ping timed out after {}s (dead/half-open socket) — reconnecting",
                                            WS_PONG_TIMEOUT_SECS
                                        );
                                        break;
                                    }
                                    WsWatchdogAction::SendPing => {
                                        match tokio::time::timeout(
                                            WS_WRITE_TIMEOUT,
                                            write.send(Message::Ping(Vec::new().into())),
                                        )
                                        .await
                                        {
                                            Ok(Ok(())) => {
                                                pending_ping_sent = Some(Instant::now());
                                            }
                                            Ok(Err(e)) => {
                                                eprintln!("[ballista-mass] WebSocket Ping send error ({e}) — reconnecting");
                                                break;
                                            }
                                            Err(_) => {
                                                eprintln!("[ballista-mass] WebSocket Ping send timed out — reconnecting");
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            msg_opt = read.next() => {
                                let Some(msg_res) = msg_opt else {
                                    eprintln!("[ballista-mass] WebSocket stream ended (EOF) — reconnecting");
                                    break;
                                };
                                match msg_res {
                                    Ok(Message::Text(txt)) => {
                                        last_rx = Instant::now();
                                        pending_ping_sent = None;
                                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                            if let Some(ref aid) = auth_msg_id {
                                                if val.get("message_id").and_then(|v| v.as_str()) == Some(aid.as_str()) {
                                                    if let Some(err_code) = val.get("error_code") {
                                                        eprintln!(
                                                            "[ballista-mass] WebSocket auth error: code={} details={}",
                                                            err_code,
                                                            val.get("details").and_then(|v| v.as_str()).unwrap_or("")
                                                        );
                                                    }
                                                }
                                            }
                                            if val.get("message_id").and_then(|v| v.as_str()) == Some("init_players") {
                                                if let Some(arr) = val.get("result").and_then(|v| v.as_array()) {
                                                    let parsed: Vec<MassPlayer> = arr
                                                        .iter()
                                                        .filter_map(|p| parse_player(p, &base))
                                                        .collect();
                                                    if !parsed.is_empty() {
                                                        on_update(MassWsUpdate::ReplaceAll(parsed));
                                                    }
                                                }
                                            } else if let Some(ev) = val.get("event").and_then(|v| v.as_str()) {
                                                if ev == "player_updated" || ev == "player_added" {
                                                    if let Some(data) = val.get("data") {
                                                        if let Some(p) = parse_player(data, &base) {
                                                            on_update(MassWsUpdate::UpsertPlayer(p));
                                                        }
                                                    }
                                                } else if ev == "queue_time_updated" {
                                                    if let (Some(pid), Some(elapsed)) = (
                                                        val.get("object_id").and_then(|v| v.as_str()),
                                                        val.get("data").and_then(json_to_f64),
                                                    ) {
                                                        if elapsed >= 0.0 {
                                                            on_update(MassWsUpdate::QueueElapsed {
                                                                player_id: pid.to_string(),
                                                                elapsed,
                                                            });
                                                        }
                                                    }
                                                } else if ev == "queue_updated" {
                                                    if let Ok(players) = self.get_players().await {
                                                        on_update(MassWsUpdate::ReplaceAll(players));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    Ok(Message::Ping(p)) => {
                                        last_rx = Instant::now();
                                        pending_ping_sent = None;
                                        if !matches!(
                                            tokio::time::timeout(
                                                WS_WRITE_TIMEOUT,
                                                write.send(Message::Pong(p)),
                                            )
                                            .await,
                                            Ok(Ok(()))
                                        ) {
                                            eprintln!("[ballista-mass] WebSocket Pong reply failed — reconnecting");
                                            break;
                                        }
                                    }
                                    Ok(Message::Pong(_)) | Ok(Message::Binary(_)) => {
                                        last_rx = Instant::now();
                                        pending_ping_sent = None;
                                    }
                                    Ok(Message::Close(frame)) => {
                                        eprintln!("[ballista-mass] WebSocket closed by server ({frame:?}) — reconnecting");
                                        break;
                                    }
                                    Err(e) => {
                                        eprintln!("[ballista-mass] WebSocket read error ({e}) — reconnecting");
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }

                    // Guard against tight reconnect loops if the server immediately drops connections
                    if connected_at.elapsed() < Duration::from_secs(2) {
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                        backoff_secs = (backoff_secs * 2).min(15);
                    }
                }
                Ok(Err(e)) => {
                    eprintln!("[ballista-mass] WebSocket connect failed ({e}); retrying in {backoff_secs}s");
                    if let Ok(players) = self.get_players().await {
                        on_update(MassWsUpdate::ReplaceAll(players));
                    }
                    tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                    backoff_secs = (backoff_secs * 2).min(15);
                }
                Err(_) => {
                    eprintln!("[ballista-mass] WebSocket connect timed out; retrying in {backoff_secs}s");
                    if let Ok(players) = self.get_players().await {
                        on_update(MassWsUpdate::ReplaceAll(players));
                    }
                    tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                    backoff_secs = (backoff_secs * 2).min(15);
                }
            }
        }
    }
}

pub fn parse_playlist(item: &Value, base_url: &str) -> Option<MassPlaylist> {
    let uri = item.get("uri").and_then(|v| v.as_str())?.to_string();
    let name = item
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Untitled Playlist")
        .to_string();
    let item_id = item
        .get("item_id")
        .and_then(|v| {
            v.as_str()
                .map(|s| s.to_string())
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uri.rsplit('/').next().unwrap_or("").to_string());

    let provider = item
        .get("provider")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            item.get("provider_mappings")
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.first())
                .and_then(|m| {
                    m.get("provider_instance")
                        .or_else(|| m.get("provider_domain"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                })
        })
        .unwrap_or_else(|| uri.split("://").next().unwrap_or("library").to_string());

    let track_count = item
        .get("total_tracks")
        .or_else(|| item.get("track_count"))
        .or_else(|| item.get("items_count"))
        .or_else(|| item.get("metadata").and_then(|m| m.get("track_count")))
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .or_else(|| {
            item.get("tracks")
                .and_then(|v| v.as_array())
                .map(|arr| arr.len())
        });

    let image_url = resolve_image_url(item, base_url);
    Some(MassPlaylist {
        uri,
        item_id,
        provider,
        name,
        image_url,
        track_count,
    })
}

pub fn parse_track_count_response(res: &Value) -> Option<usize> {
    if let Some(arr) = res.as_array() {
        return Some(arr.len());
    }
    if let Some(obj) = res.as_object() {
        if let Some(total) = obj
            .get("total")
            .or_else(|| obj.get("count"))
            .and_then(|v| v.as_u64())
        {
            return Some(total as usize);
        }
        if let Some(arr) = obj.get("items").and_then(|v| v.as_array()) {
            return Some(arr.len());
        }
    }
    None
}

pub fn parse_player(item: &Value, base_url: &str) -> Option<MassPlayer> {
    let player_id = item.get("player_id")?.as_str()?.to_string();
    let name = item
        .get("display_name")
        .or_else(|| item.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or(&player_id)
        .to_string();
    let available = item
        .get("available")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let player_type = item
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let has_group_members = item
        .get("group_members")
        .or_else(|| item.get("group_childs"))
        .and_then(|v| v.as_array())
        .map(|arr| !arr.is_empty())
        .unwrap_or(false);
    let is_group = player_type == "group" || has_group_members;
    let state = item
        .get("playback_state")
        .or_else(|| item.get("state"))
        .and_then(|v| v.as_str())
        .unwrap_or("idle")
        .to_lowercase();
    let volume_level = if is_group {
        item.get("group_volume")
            .or_else(|| item.get("volume_level"))
            .and_then(json_to_f64)
            .map(|n| n.round().clamp(0.0, 100.0) as u8)
            .unwrap_or(50)
    } else {
        item.get("volume_level")
            .and_then(json_to_f64)
            .map(|n| n.round().clamp(0.0, 100.0) as u8)
            .unwrap_or(50)
    };
    let volume_muted = if is_group {
        item.get("group_volume_muted")
            .or_else(|| item.get("volume_muted"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    } else {
        item.get("volume_muted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    };

    let cm = item.get("current_media");
    let media_title = cm
        .and_then(|m| m.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let media_artist = cm
        .and_then(|m| m.get("artist"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let media_album = cm
        .and_then(|m| m.get("album"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let media_image_url = cm
        .and_then(|m| {
            m.get("image_url")
                .and_then(|v| v.as_str())
                .map(|s| normalize_img_str(s, base_url))
                .or_else(|| resolve_image_url(m, base_url))
        })
        .or_else(|| resolve_image_url(item, base_url));

    let media_duration = cm
        .and_then(|m| m.get("duration"))
        .or_else(|| item.get("media_duration"))
        .and_then(json_to_f64)
        .filter(|&d| d > 0.0);

    let raw_elapsed = cm
        .and_then(|m| m.get("elapsed_time"))
        .or_else(|| item.get("elapsed_time"))
        .and_then(json_to_f64)
        .filter(|&e| e >= 0.0);

    let elapsed_last_updated = cm
        .and_then(|m| m.get("elapsed_time_last_updated"))
        .or_else(|| item.get("elapsed_time_last_updated"))
        .and_then(json_to_f64);

    let (media_elapsed, media_elapsed_updated_at) =
        normalize_elapsed_timing(raw_elapsed, elapsed_last_updated, &state, media_duration);

    Some(MassPlayer {
        player_id,
        name,
        available,
        is_group,
        state,
        volume_level,
        volume_muted,
        media_title,
        media_artist,
        media_album,
        media_image_url,
        media_duration,
        media_elapsed,
        media_elapsed_updated_at,
    })
}

fn json_to_f64(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_i64().map(|n| n as f64))
        .or_else(|| v.as_u64().map(|n| n as f64))
}

fn normalize_elapsed_timing(
    raw_elapsed: Option<f64>,
    last_updated_epoch: Option<f64>,
    state: &str,
    duration: Option<f64>,
) -> (Option<f64>, Option<Instant>) {
    let Some(mut elapsed) = raw_elapsed else {
        return (None, None);
    };
    if state == "playing" {
        if let Some(ts) = last_updated_epoch.filter(|&t| t > 1_000_000_000.0) {
            if let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) {
                let age = (now.as_secs_f64() - ts).clamp(0.0, 3600.0);
                elapsed += age;
            }
        }
    }
    if let Some(dur) = duration.filter(|&d| d > 0.0) {
        elapsed = elapsed.min(dur);
    }
    (Some(elapsed.max(0.0)), Some(Instant::now()))
}

fn apply_queue_timings(players: &mut [MassPlayer], queues: &[Value]) {
    for q in queues {
        let Some(qid) = q.get("queue_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(p) = players.iter_mut().find(|p| p.player_id == qid) else {
            continue;
        };
        if p.media_duration.is_none() {
            p.media_duration = q
                .get("current_item")
                .and_then(|ci| {
                    ci.get("duration")
                        .or_else(|| ci.get("media_item").and_then(|mi| mi.get("duration")))
                })
                .and_then(json_to_f64)
                .filter(|&d| d > 0.0);
        }
        if p.media_elapsed.is_none() {
            let raw_el = q.get("elapsed_time").and_then(json_to_f64);
            let ts = q.get("elapsed_time_last_updated").and_then(json_to_f64);
            let (el, at) = normalize_elapsed_timing(raw_el, ts, &p.state, p.media_duration);
            if el.is_some() {
                p.media_elapsed = el;
                p.media_elapsed_updated_at = at;
            }
        }
    }
}

fn normalize_img_str(s: &str, base_url: &str) -> String {
    if s.starts_with("http://") || s.starts_with("https://") {
        s.to_string()
    } else if s.starts_with('/') {
        format!("{base_url}{s}")
    } else {
        format!(
            "{base_url}/imageproxy?path={}&size=256",
            url_encode_basic(s)
        )
    }
}

pub fn resolve_image_url(item: &Value, base_url: &str) -> Option<String> {
    // 1. metadata.images[0]
    if let Some(images) = item
        .get("metadata")
        .and_then(|m| m.get("images"))
        .and_then(|v| v.as_array())
    {
        if let Some(first) = images.first() {
            if let Some(url) = extract_image_entry(first, base_url) {
                return Some(url);
            }
        }
    }
    // 2. direct image property
    if let Some(img) = item.get("image") {
        if let Some(url) = extract_image_entry(img, base_url) {
            return Some(url);
        }
    }
    None
}

fn extract_image_entry(entry: &Value, base_url: &str) -> Option<String> {
    if let Some(s) = entry.as_str() {
        if !s.trim().is_empty() {
            return Some(normalize_img_str(s.trim(), base_url));
        }
    }
    if let Some(obj) = entry.as_object() {
        if let Some(proxy_id) = obj.get("proxy_id").and_then(|v| v.as_str()) {
            if !proxy_id.is_empty() {
                return Some(format!("{base_url}/imageproxy/{proxy_id}?size=256"));
            }
        }
        if let Some(path) = obj.get("path").and_then(|v| v.as_str()) {
            if !path.is_empty() {
                if path.starts_with("http://") || path.starts_with("https://") {
                    return Some(path.to_string());
                }
                let provider = obj
                    .get("provider")
                    .and_then(|v| v.as_str())
                    .unwrap_or("library");
                return Some(format!(
                    "{base_url}/imageproxy?path={}&provider={}&size=256",
                    url_encode_basic(path),
                    url_encode_basic(provider)
                ));
            }
        }
    }
    None
}

fn url_encode_basic(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub fn load_saved_config(data_dir: &Path) -> MassConfig {
    let path = data_dir.join("settings.json");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(cfg) = serde_json::from_str::<MassConfig>(&raw) {
            return cfg;
        }
    }
    MassConfig::default()
}

pub fn save_config(data_dir: &Path, cfg: &MassConfig) {
    let _ = std::fs::create_dir_all(data_dir);
    let path = data_dir.join("settings.json");
    if let Ok(raw) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(path, raw);
    }
}
