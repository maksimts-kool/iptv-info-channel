//! The stream gateway: `/c/:token[/:tag]/:id.m3u8` and the signed variant
//! playlists behind it.
//!
//! It re-resolves the customer's entitlement on EVERY manifest fetch, then
//! serves the provider's manifest with its URIs rewritten to absolute provider
//! URLs (no redirect — a cross-protocol 302 is refused by Android players).
//! Only the manifest passes through; segments go provider -> player.
//!
//! - Master playlists hand out their variants as signed `/c/…/<sig>/<ref>`
//!   links back here, so a revocation lands while the customer watches. A
//!   channel that is a plain media playlist is handed out as a one-variant
//!   master the same way. Each tune-in's links carry a play id of its own
//!   (`<tag>.<play>`): identical devices sharing one key refresh different
//!   links, which is how the device limit tells them apart.
//! - A refusal mid-view is a SPLICE (provider's last window + our own loop as
//!   the continuation), sticky until a fresh tune-in. A refusal at tune-in is
//!   a 302 to the customer's own info card (same origin, so no protocol issue).
//! - The device limit is enforced here (`playlist::devices`).
//! - Deliberately NOT gated on the gateway flag: playlists handed out while it
//!   was on stay in players and must keep working.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{KeyInit, Mac};
use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};
use sha2::Sha256;

use super::playlist::{media_stream_url, notice_stream_url, user_stream_url};
use super::{AppState, enc, manifest, redirect, text};
use crate::core::fetch::fetch_bounded;
use crate::core::util::{AccountStatus, account_status, make_token, now_ms};
use crate::data::model::DecoratedUser;
use crate::encode::liveloop::{LIVE_WINDOW_SEGMENTS, Segment, loop_segments};
use crate::encode::queue::Priority;
use crate::playlist::devices::{DeviceInfo, DeviceTracker, ListedDevice, device_key, device_tag};
use crate::playlist::diagnostics::{Diagnostics, Fetch, MediaInfo, Outcome};
use crate::playlist::hls::{
    MediaPlaylist, Splice, build_spliced_playlist, is_hls_url, is_master_playlist, parse_media_playlist,
    rewrite_hls_manifest,
};
use crate::playlist::model::{
    INFO_CHANNEL_ID, INFO_MEDIA_CHANNEL_ID, INFO_MEDIA_DEFAULT_NAME, Resolve, resolve_channel_access,
};
use crate::playlist::players::describe_player;
use crate::playlist::watch::{WatchHit, WatchRow, WatchTracker};

const SESSION_TTL_MS: i64 = 10 * 60 * 1000;

/// Playlist downloaders remembered per (customer, IP); cleared when exceeded.
const VIEWER_AGENTS_MAX: usize = 10_000;

/// Who downloaded the playlists: the User-Agent behind each device tag, and
/// per (customer, IP) the latest downloader, for URLs that carry no tag (the
/// built-in loops).
#[derive(Debug, Default)]
struct Agents {
    by_tag: HashMap<String, String>,
    by_viewer: HashMap<(i64, String), String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    Access,
    Devices,
}

#[derive(Debug, Clone)]
enum Session {
    Master {
        last_seen: i64,
    },
    Media {
        last_seen: i64,
        snapshot: MediaPlaylist,
        snapshot_text: String,
        splice: Option<(i64, Refusal)>,
    },
}

impl Session {
    fn last_seen(&self) -> i64 {
        match self {
            Self::Master { last_seen } | Self::Media { last_seen, .. } => *last_seen,
        }
    }

    /// A refresh arrives every target duration; a much longer gap is a new
    /// tune-in, which starts clean (and ends any cut-over).
    fn is_stale(&self, now: i64) -> bool {
        let td = match self {
            Self::Media { snapshot, .. } => snapshot.target_duration,
            Self::Master { .. } => 6.0,
        };
        now - self.last_seen() > 15_000_i64.max((3.0 * td * 1000.0) as i64)
    }
}

/// In-memory gateway state: device slots, per-player playlist sessions, the
/// viewing history still being recorded and the channel diagnostics.
#[derive(Debug)]
pub struct Gateway {
    devices: Mutex<DeviceTracker>,
    sessions: Mutex<HashMap<String, Session>>,
    watch: Mutex<WatchTracker>,
    agents: Mutex<Agents>,
    diagnostics: Mutex<Diagnostics>,
}

/// One device as the admin sees it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DeviceView {
    pub ip: String,
    pub user_agent: String,
    pub player: String,
    pub channel: String,
    pub first_seen: String,
    pub last_seen: String,
    pub allowed: bool,
    /// Counts against the limit; a device only on a built-in loop does not.
    pub slot: bool,
}

fn iso_ms(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .map(crate::core::util::iso)
        .unwrap_or_default()
}

impl Gateway {
    pub fn new(idle_seconds: u64) -> Self {
        let idle_ms = i64::try_from(idle_seconds).unwrap_or(60) * 1000;
        Self {
            devices: Mutex::new(DeviceTracker::new(idle_ms)),
            sessions: Mutex::default(),
            watch: Mutex::default(),
            agents: Mutex::default(),
            diagnostics: Mutex::new(Diagnostics::new(idle_ms)),
        }
    }

    /// The channel diagnostics (the Диагностика page and its register).
    pub fn diagnostics(&self) -> std::sync::MutexGuard<'_, Diagnostics> {
        self.diagnostics.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn agents(&self) -> std::sync::MutexGuard<'_, Agents> {
        self.agents.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The stored tag -> User-Agent pairs, at startup.
    pub fn load_player_agents(&self, rows: Vec<(String, String)>) {
        self.agents().by_tag.extend(rows);
    }

    /// A playlist was downloaded. Returns the `(tag, user agent)` pair when it
    /// is new, for the caller to store.
    pub fn note_playlist(&self, user_id: i64, ip: &str, user_agent: &str) -> Option<(String, String)> {
        let user_agent: String = user_agent.trim().chars().take(300).collect();
        if user_agent.is_empty() {
            return None;
        }
        let tag = device_tag(&user_agent);
        let mut agents = self.agents();
        if agents.by_viewer.len() >= VIEWER_AGENTS_MAX {
            agents.by_viewer.clear();
        }
        agents.by_viewer.insert((user_id, ip.to_owned()), user_agent.clone());
        if agents.by_tag.get(&tag) == Some(&user_agent) {
            return None;
        }
        agents.by_tag.insert(tag.clone(), user_agent.clone());
        Some((tag, user_agent))
    }

    /// The User-Agent of the app behind a request: by its URL's device tag,
    /// else the latest playlist download by that customer from that IP.
    pub fn app_agent(&self, user_id: i64, ip: &str, tag: &str) -> Option<String> {
        let agents = self.agents();
        if tag.is_empty() {
            agents.by_viewer.get(&(user_id, ip.to_owned())).cloned()
        } else {
            agents.by_tag.get(tag).cloned()
        }
    }

    fn watch(&self) -> std::sync::MutexGuard<'_, WatchTracker> {
        self.watch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note that a device is playing a channel (any manifest or loop file).
    pub fn record_watch(&self, hit: &WatchHit<'_>) {
        self.watch().touch(hit, now_ms());
    }

    /// The watches changed since the last call, for the history table.
    pub fn take_watch_rows(&self) -> Vec<WatchRow> {
        self.watch().take_dirty(now_ms())
    }

    /// Rows whose write failed, to be retried.
    pub fn requeue_watch_rows(&self, rows: Vec<WatchRow>) {
        self.watch().requeue(rows);
    }

    /// The watches not written to the history yet (or not to their end).
    pub fn open_watches(&self) -> Vec<WatchRow> {
        self.watch().open()
    }

    /// The watches in progress right now: what each device listed by
    /// [`Self::devices_of`] is playing, by the same idle window.
    pub fn live_watches(&self) -> Vec<WatchRow> {
        let now = now_ms();
        let idle_ms = self.devices().idle_ms();
        self.watch()
            .live(now)
            .into_iter()
            .filter(|r| now - r.ended <= idle_ms)
            .collect()
    }

    /// A device is playing a built-in loop (listed as watching, no slot).
    pub fn view_loop(&self, user_id: i64, key: &str, info: DeviceInfo) {
        self.devices().view(user_id, key, info, now_ms());
    }

    fn devices(&self) -> std::sync::MutexGuard<'_, DeviceTracker> {
        self.devices.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Session>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Who is watching one customer right now, oldest first.
    pub fn devices_of(&self, user: &DecoratedUser) -> Vec<DeviceView> {
        self.devices()
            .list(user.id, user.device_limit, now_ms())
            .into_iter()
            .map(|ListedDevice { device, allowed, slot }| DeviceView {
                ip: device.info.ip,
                user_agent: device.info.ua,
                player: device.info.player,
                channel: device.info.channel,
                first_seen: iso_ms(device.first_seen),
                last_seen: iso_ms(device.last_seen),
                allowed,
                slot,
            })
            .collect()
    }

    /// How many of one customer's devices are watching (not turned away).
    pub fn watching_count(&self, user: &DecoratedUser) -> usize {
        self.devices()
            .list(user.id, user.device_limit, now_ms())
            .iter()
            .filter(|d| d.allowed)
            .count()
    }

    /// Drop a customer's devices and sessions (deleted account, new token).
    pub fn forget(&self, user_id: i64) {
        self.devices().forget(user_id);
        self.watch().forget(user_id);
        self.agents().by_viewer.retain(|(id, _), _| *id != user_id);
        let prefix = format!("{user_id}|");
        self.sessions().retain(|k, _| !k.starts_with(&prefix));
    }

    /// Periodic cleanup of abandoned sessions.
    pub fn sweep(&self) {
        let cutoff = now_ms() - SESSION_TTL_MS;
        self.sessions().retain(|_, s| s.last_seen() >= cutoff);
    }
}

fn variant_signature(secret: &str, token: &str, channel_id: &str, url: &str) -> String {
    let Ok(mut mac) = hmac::Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return String::new();
    };
    mac.update(format!("gate:{token}:{channel_id}:{url}").as_bytes());
    let mut sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    sig.truncate(22);
    sig
}

/// Characters in a play id (see the module docs).
const PLAY_ID_LEN: usize = 10;

fn variant_gate_url(st: &AppState, user: &DecoratedUser, tag: &str, play: &str, channel_id: &str, url: &str) -> String {
    let tag = if tag.is_empty() { "_" } else { tag };
    let tag = if play.is_empty() {
        tag.to_owned()
    } else {
        format!("{tag}.{play}")
    };
    format!(
        "{}/c/{}/{}/{}/{}/{}.m3u8",
        st.config.public_base_url,
        enc(&user.token),
        enc(&tag),
        enc(channel_id),
        variant_signature(&st.config.session_secret, &user.token, channel_id, url),
        URL_SAFE_NO_PAD.encode(url)
    )
}

/// Verify a signed variant link; without the signature the route would be an
/// open fetch proxy.
fn decode_variant(st: &AppState, user: &DecoratedUser, channel_id: &str, sig: &str, reference: &str) -> Option<String> {
    let raw = reference
        .strip_suffix(".m3u8")
        .or_else(|| reference.strip_suffix(".M3U8"))
        .unwrap_or(reference);
    let url = String::from_utf8(URL_SAFE_NO_PAD.decode(raw.trim_end_matches('=')).ok()?).ok()?;
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return None;
    }
    let expected = variant_signature(&st.config.session_secret, &user.token, channel_id, &url);
    constant_time_eq(expected.as_bytes(), sig.as_bytes()).then_some(url)
}

/// The name a built-in channel is listed under in the statistics (the
/// account channel's playlist name is per customer, so it gets a fixed one).
pub fn builtin_channel_name(st: &AppState, channel_id: &str) -> String {
    let name = st.catalog.channel(channel_id).map(|c| c.name).unwrap_or_default();
    match channel_id {
        _ if !name.is_empty() => name,
        INFO_CHANNEL_ID => "Инфоканал".to_owned(),
        INFO_MEDIA_CHANNEL_ID => INFO_MEDIA_DEFAULT_NAME.to_owned(),
        _ => channel_id.to_owned(),
    }
}

/// Record a request for one of the built-in loops: in the history, and in
/// the device list (watching, but the loops take no slot).
pub fn record_builtin_watch(st: &AppState, user: &DecoratedUser, channel_id: &str, ip: &str, user_agent: &str) {
    let app_agent = st.gateway.app_agent(user.id, ip, "");
    let device = device_key(ip, "", user_agent);
    let channel_name = builtin_channel_name(st, channel_id);
    st.gateway.view_loop(
        user.id,
        &device,
        DeviceInfo {
            ip: ip.to_owned(),
            ua: user_agent.to_owned(),
            player: describe_player(app_agent.as_deref(), user_agent),
            channel: channel_name.clone(),
            play: String::new(),
        },
    );
    st.gateway.record_watch(&WatchHit {
        user_id: user.id,
        device: &device,
        channel_id,
        channel_name: &channel_name,
        user_agent,
        app_agent: app_agent.as_deref(),
        ip,
    });
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether the account is expired or deactivated (the expiry gate).
pub fn is_locked(st: &AppState, user: &DecoratedUser) -> bool {
    matches!(
        account_status(
            user.active,
            user.expires_at.as_deref(),
            st.config.expiring_threshold_days,
            jiff::Timestamp::now(),
            &st.config.tz
        ),
        AccountStatus::Expired | AccountStatus::Disabled
    )
}

struct Filler {
    segments: Vec<Segment>,
    base: String,
}

/// The loop a refused viewer is cut over to, or `None` while it is not
/// encoded yet (an encode is started meanwhile).
fn filler_for(st: &AppState, user: &DecoratedUser, refusal: Refusal) -> Option<Filler> {
    let (dir, base): (PathBuf, String) = match refusal {
        Refusal::Devices => (
            st.channels.notice_hls_dir(),
            format!("{}/notice/devices/", st.config.public_base_url),
        ),
        Refusal::Access => (
            st.channels.user_hls_dir(user.id),
            format!("{}/hls/{}/", st.config.public_base_url, enc(&user.token)),
        ),
    };
    if let Some(segments) = loop_segments(&dir) {
        return Some(Filler { segments, base });
    }
    let channels = std::sync::Arc::clone(&st.channels);
    let user_id = user.id;
    tokio::spawn(async move {
        let result = match refusal {
            Refusal::Devices => channels.ensure_device_notice(false).await.map(|_| ()),
            Refusal::Access => channels
                .generate_with(user_id, "gateway filler", Priority::Viewer, false)
                .await
                .map(|_| ()),
        };
        if let Err(e) = result {
            tracing::error!(target: "gateway", user_id, error = %e, "filler loop generation failed");
        }
    });
    None
}

/// A master playlist with one variant: a media playlist channel handed out
/// through a link of the tune-in's own. The bandwidth is nominal (there is
/// nothing to choose between).
fn single_variant_master(uri: &str) -> String {
    format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000\n{uri}\n")
}

/// The gate's inputs, from the route.
#[derive(Debug)]
pub struct GateRequest<'a> {
    pub token: &'a str,
    pub tag: &'a str,
    /// The tune-in a variant link was handed to (empty on entry links).
    pub play: &'a str,
    pub channel_id: &'a str,
    pub variant: Option<(&'a str, &'a str)>,
    pub ip: String,
    pub user_agent: String,
}

pub async fn gate(st: &AppState, req: GateRequest<'_>) -> Response {
    let Some(user) = st.store.user_by_token(req.token) else {
        tracing::warn!(target: "gateway", channel_id = req.channel_id, "channel requested with unknown token");
        return text(StatusCode::NOT_FOUND, "Unknown token");
    };
    let upstream = match req.variant {
        Some((sig, reference)) => match decode_variant(st, &user, req.channel_id, sig, reference) {
            Some(url) => Some(url),
            None => return text(StatusCode::NOT_FOUND, "Unknown playlist"),
        },
        None => None,
    };

    let now = now_ms();
    let device = device_key(&req.ip, req.tag, &req.user_agent);
    let prefix = format!("{}|{device}|{}|", user.id, req.channel_id);
    let session_key = format!("{prefix}{}|{}", req.play, upstream.as_deref().unwrap_or(""));
    let session = {
        let mut sessions = st.gateway.sessions();
        if sessions.get(&session_key).is_some_and(|s| s.is_stale(now)) {
            sessions.remove(&session_key);
        }
        let current = sessions.get(&session_key).cloned();
        // The entry URL of a master is only fetched at tune-in: this is a zap
        // back onto the channel, so its variants start over. Those of a play
        // id are its own (another device may share the key); links handed
        // out without one are this key's.
        if req.variant.is_none() && !matches!(current, Some(Session::Media { .. })) {
            let unplayed = format!("{prefix}|");
            sessions.retain(|k, _| !k.starts_with(&unplayed) || *k == session_key);
        }
        current
    };

    let (allowed, reason, channel_name, channel_url, is_info, is_media) = {
        let catalog = st.catalog.read();
        let plan = user.plan_category_set();
        let overrides = st.catalog.overrides(user.id);
        let access = resolve_channel_access(
            &catalog,
            req.channel_id,
            Resolve {
                overrides: Some(&overrides),
                locked: is_locked(st, &user),
                plan: Some(&plan),
                sources: Some(&user.effective_source_overrides),
            },
        );
        let ch = access.channel;
        (
            access.allowed,
            access.reason,
            ch.map(|c| {
                if c.name.is_empty() {
                    c.id.clone()
                } else {
                    c.name.clone()
                }
            })
            .unwrap_or_default(),
            access
                .stream
                .map(|s| s.url.to_owned())
                .or_else(|| ch.map(|c| c.url.clone()))
                .unwrap_or_default(),
            ch.is_some_and(|c| c.id == INFO_CHANNEL_ID),
            ch.is_some_and(|c| c.id == INFO_MEDIA_CHANNEL_ID),
        )
    };
    let base = &st.config.public_base_url;
    if allowed && is_info {
        return redirect(&user_stream_url(&user.token, base));
    }
    if allowed && is_media {
        return redirect(&media_stream_url(&user.token, base));
    }
    // Non-HLS: nothing to rewrite. New playlists no longer point here for
    // those, but links already in players keep doing what they always did.
    if allowed && req.variant.is_none() && !is_hls_url(&channel_url) {
        return redirect(&channel_url);
    }

    let app_agent = st.gateway.app_agent(user.id, &req.ip, req.tag);
    let player = describe_player(app_agent.as_deref(), &req.user_agent);
    let mut watch_device = device.clone();
    let existing_splice = match &session {
        Some(Session::Media { splice, .. }) => *splice,
        _ => None,
    };
    let info = DeviceInfo {
        ip: req.ip.clone(),
        ua: req.user_agent.clone(),
        player,
        channel: channel_name.clone(),
        play: req.play.to_owned(),
    };
    let player = info.player.clone();
    let refusal = if !allowed {
        Some(Refusal::Access)
    } else if let Some((_, r)) = existing_splice {
        if r == Refusal::Devices {
            // Still there: listed over the limit, and known if it tunes in again.
            st.gateway
                .devices()
                .admit(user.id, &device, user.device_limit, info, now);
        }
        Some(r)
    } else {
        let mut slot = st
            .gateway
            .devices()
            .admit(user.id, &device, user.device_limit, info.clone(), now);
        if let Some(contest) = slot.contest.take() {
            // Whose tune-in this is shows within a refresh (bounded by
            // CONTEST_MS): hold it until then.
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let settled = st
                    .gateway
                    .devices()
                    .settle(user.id, user.device_limit, &info, &contest, now_ms());
                if let Some(settled) = settled {
                    slot = settled;
                    break;
                }
            }
        }
        watch_device = slot.slot;
        (!slot.allowed).then_some(Refusal::Devices)
    };

    if let Some(refusal) = refusal {
        // Mid-view: continue the stream into our own loop instead of breaking it.
        if let Some(Session::Media {
            snapshot,
            snapshot_text,
            splice,
            ..
        }) = session
        {
            let (at, why) = splice.unwrap_or((now, refusal));
            if splice.is_none() {
                tracing::info!(target: "gateway", user_id = user.id, username = %user.username, channel_id = req.channel_id, reason = reason.as_str(),
                    "{}", if why == Refusal::Devices { "device limit reached; cutting the viewer over to the notice" } else { "channel revoked mid-view; cutting the viewer over to the info channel" });
            }
            st.gateway.sessions().insert(
                session_key,
                Session::Media {
                    last_seen: now,
                    snapshot: snapshot.clone(),
                    snapshot_text: snapshot_text.clone(),
                    splice: Some((at, why)),
                },
            );
            let Some(filler) = filler_for(st, &user, why) else {
                return manifest(snapshot_text);
            };
            let uri = |seg: &Segment, seq: i64| format!("{}{}?s={seq}", filler.base, seg.file);
            return manifest(build_spliced_playlist(&Splice {
                provider: &snapshot,
                filler: &filler.segments,
                filler_uri: &uri,
                start_index: 0,
                elapsed_seconds: (now - at) as f64 / 1000.0,
                window: LIVE_WINDOW_SEGMENTS as usize,
            }));
        }
        // Tune-in: send them to the card that explains it (a 403 reads as a
        // broken server in a player).
        tracing::info!(target: "gateway", user_id = user.id, username = %user.username, channel_id = req.channel_id, reason = reason.as_str(),
            "{}", if refusal == Refusal::Devices { "device limit reached" } else { "channel denied" });
        if refusal == Refusal::Devices {
            let channels = std::sync::Arc::clone(&st.channels);
            tokio::spawn(async move {
                if let Err(e) = channels.ensure_device_notice(false).await {
                    tracing::error!(target: "gateway", error = %e, "device-limit notice failed");
                }
            });
            return redirect(&notice_stream_url(base));
        }
        return redirect(&user_stream_url(&user.token, base));
    }

    if st.config.gateway.log_requests {
        tracing::info!(target: "gateway", user_id = user.id, username = %user.username, channel = %channel_name, ua = %req.user_agent,
            "{}", if req.variant.is_some() { "variant refreshed" } else { "channel opened" });
    }

    let url = upstream.unwrap_or(channel_url);
    let mut headers = HeaderMap::new();
    // Providers routinely gate on the User-Agent; forward the player's.
    let ua = if req.user_agent.is_empty() {
        "VLC/3.0.20 LibVLC/3.0.20"
    } else {
        req.user_agent.as_str()
    };
    if let Ok(v) = HeaderValue::from_str(ua) {
        headers.insert(USER_AGENT, v);
    }
    let started = std::time::Instant::now();
    let fetched = fetch_bounded(
        &st.http,
        &url,
        headers,
        Duration::from_millis(st.config.gateway.manifest_timeout_ms),
        st.config.gateway.manifest_max_bytes,
    )
    .await;
    let latency_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let diagnose = |play: &str, outcome: Outcome| {
        st.gateway.diagnostics().record(
            &Fetch {
                channel_id: req.channel_id,
                channel_name: &channel_name,
                user_id: user.id,
                device: &watch_device,
                player: &player,
                ip: &req.ip,
                play,
                tune_in: req.variant.is_none(),
                upstream: &url,
                latency_ms,
                outcome,
            },
            now_ms(),
        );
    };
    match fetched {
        Ok(f) => {
            st.gateway.record_watch(&WatchHit {
                user_id: user.id,
                device: &watch_device,
                channel_id: req.channel_id,
                channel_name: &channel_name,
                user_agent: &req.user_agent,
                app_agent: app_agent.as_deref(),
                ip: &req.ip,
            });
            let body = f.text();
            // A tune-in: its own play id for the links it is handed.
            let play = if req.variant.is_none() {
                make_token(PLAY_ID_LEN)
            } else {
                req.play.to_owned()
            };
            let gate = |abs: &str| variant_gate_url(st, &user, req.tag, &play, req.channel_id, abs);
            if is_master_playlist(&body) {
                diagnose(&play, Outcome::Ok { media: None });
                st.gateway
                    .sessions()
                    .insert(session_key, Session::Master { last_seen: now });
                return manifest(rewrite_hls_manifest(&body, &f.final_url, Some(&gate)));
            }
            if req.variant.is_none() {
                diagnose(&play, Outcome::Ok { media: None });
                // Refreshed through a link of this tune-in's own, like a
                // master's variants. The channel URL, not where it
                // redirected: that is what every refresh fetched so far.
                st.gateway
                    .sessions()
                    .insert(session_key, Session::Master { last_seen: now });
                return manifest(single_variant_master(&gate(&url)));
            }
            let rewritten = rewrite_hls_manifest(&body, &f.final_url, None);
            let snapshot = parse_media_playlist(&rewritten);
            diagnose(
                &play,
                Outcome::Ok {
                    media: Some(MediaInfo {
                        sequence: snapshot.media_sequence,
                        last_segment: snapshot.last_segment_id(),
                        target_ms: (snapshot.target_duration * 1000.0) as i64,
                        ended: rewritten.contains("#EXT-X-ENDLIST"),
                    }),
                },
            );
            st.gateway.sessions().insert(
                session_key,
                Session::Media {
                    last_seen: now,
                    snapshot,
                    snapshot_text: rewritten.clone(),
                    splice: None,
                },
            );
            manifest(rewritten)
        }
        Err(e) => {
            diagnose(req.play, Outcome::Failed(e.code()));
            tracing::error!(target: "gateway", user_id = user.id, channel_id = req.channel_id, error = %e, "upstream manifest fetch failed");
            text(StatusCode::BAD_GATEWAY, "Upstream unavailable")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_bind_token_channel_and_url() {
        let a = variant_signature("s", "tok", "ch", "http://p/v.m3u8");
        assert_eq!(a.len(), 22);
        assert_ne!(a, variant_signature("s", "tok2", "ch", "http://p/v.m3u8"));
        assert_ne!(a, variant_signature("s", "tok", "ch2", "http://p/v.m3u8"));
        assert_ne!(a, variant_signature("s", "tok", "ch", "http://evil/"));
        assert!(
            constant_time_eq(b"abc", b"abc") && !constant_time_eq(b"abc", b"abd") && !constant_time_eq(b"a", b"ab")
        );
    }
}
