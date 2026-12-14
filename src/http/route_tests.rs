//! End-to-end pass through the real routers: import an upstream playlist via
//! the admin API, curate it, personalise a customer, and check the `.m3u` and
//! the stream gateway answers a player actually gets — including the expiry
//! gate, the mid-view splice, signed variants and the device limit. Runs
//! against its own PostgreSQL schema and a stub provider.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::http::header;
use axum::routing::get;
use serde_json::{Value, json};

use crate::config::Config;
use crate::data::db::testing::TestDb;

const UPSTREAM: &str = "#EXTM3U url-tvg=\"http://provider/epg.xml\"\n\
#EXTINF:-1 tvg-id=\"s1\" tvg-logo=\"http://p/1.png\" group-title=\"Спорт\",Sport 1\nhttp://provider/1.ts\n\
#EXTINF:-1 tvg-id=\"s2\" group-title=\"Спорт\",Sport 2\nhttp://provider/2.ts\n\
#EXTINF:-1 tvg-id=\"n1\" group-title=\"Новости\",News 1\nhttp://provider/3.ts\n";

const MEDIA: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:6.000,\nseg_001.ts\n#EXTINF:6.000,\nseg_002.ts\n";
const MASTER: &str = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"ru\",URI=\"audio/ru.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO=\"aud\"\nv1/index.m3u8?token=abc\n";

struct Harness {
    base: String,
    http: reqwest::Client,
    cookie: String,
    csrf: String,
    upstream: String,
    data_dir: std::path::PathBuf,
    state: crate::http::AppState,
    _tmp: tempfile::TempDir,
}

struct Res {
    status: u16,
    location: Option<String>,
    text: String,
}

impl Res {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
}

impl Harness {
    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Res {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header(header::COOKIE, &self.cookie)
            .header("x-csrf-token", &self.csrf);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await.unwrap();
        let status = res.status().as_u16();
        let location = res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        Res {
            status,
            location,
            text: res.text().await.unwrap(),
        }
    }
    async fn get(&self, path: &str) -> Res {
        self.call(reqwest::Method::GET, path, None).await
    }
    async fn post(&self, path: &str, body: Value) -> Res {
        self.call(reqwest::Method::POST, path, Some(body)).await
    }
    async fn patch(&self, path: &str, body: Value) -> Res {
        self.call(reqwest::Method::PATCH, path, Some(body)).await
    }
    async fn delete(&self, path: &str) -> Res {
        self.call(reqwest::Method::DELETE, path, None).await
    }
    async fn playlist(&self, token: &str) -> String {
        self.get(&format!("/u/{token}/playlist.m3u")).await.text
    }
    /// A stand-in for an encoded info loop (no ffmpeg here) to cut over to.
    fn write_info_loop(&self, user_id: i64) {
        let dir = self.data_dir.join("hls").join(user_id.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:6\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:6.000000,\nseg_000.ts\n#EXTINF:6.000000,\nseg_001.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        for f in ["seg_000.ts", "seg_001.ts"] {
            std::fs::write(dir.join(f), "ts").unwrap();
        }
    }
}

fn extinf_count(text: &str) -> usize {
    text.lines().filter(|l| l.starts_with("#EXTINF")).count()
}

fn days_from_now(n: i64) -> String {
    jiff::Zoned::now()
        .date()
        .checked_add(jiff::Span::new().days(n))
        .unwrap()
        .to_string()
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap()
    });
    format!("http://{addr}")
}

async fn harness(db: &TestDb) -> Harness {
    let upstream = serve(
        Router::new()
            .route("/list.m3u", get(|| async { UPSTREAM }))
            .route("/master/index.m3u8", get(|| async { MASTER }))
            .fallback(get(|| async { MEDIA })),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = Config::load(tmp.path().to_path_buf());
    config.admin_password = "test-password".into();
    config.session_secret = "test-secret".into();
    config.public_base_url = "https://iptv.example".into();
    config.epg.foss.enabled = false;
    // Encodes fire and forget on user edits; make them fail instantly.
    config.ffmpeg_path = "ffmpeg-absent-in-tests".into();
    config.notify.dry_run = true;
    config.ensure_dirs().unwrap();
    let data_dir = config.data_dir.clone();
    let config = Arc::new(config);
    let cookie = format!(
        "{}={}",
        crate::http::auth::COOKIE_NAME,
        crate::http::auth::session_value(&config)
    );
    let csrf = crate::http::auth::csrf_token(&config);
    let state = crate::build_state(config, db.pool.clone()).await.unwrap();
    let base = serve(crate::app(state.clone())).await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    Harness {
        base,
        http,
        cookie,
        csrf,
        upstream,
        data_dir,
        state,
        _tmp: tmp,
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn catalog_playlist_gateway_and_payments_end_to_end() {
    let db = TestDb::new().await;
    let h = harness(&db).await;

    // Auth: no cookie -> 401; a forged write -> 403.
    let anon = h.http.get(format!("{}/admin/api/state", h.base)).send().await.unwrap();
    assert_eq!(anon.status().as_u16(), 401);
    let forged = h
        .http
        .post(format!("{}/admin/api/users", h.base))
        .header(header::COOKIE, &h.cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status().as_u16(), 403);

    // A fresh catalog: only Информация with its two channels.
    let cat = h.get("/admin/api/catalog").await.json();
    assert_eq!(cat["categories"].as_array().unwrap().len(), 1);
    assert_eq!(cat["totals"]["channels"], 2);

    // Import.
    let src = h
        .post(
            "/admin/api/catalog/sources",
            json!({"name": "Провайдер", "url": format!("{}/list.m3u", h.upstream)}),
        )
        .await;
    assert_eq!(src.status, 201);
    let source_id = src.json()["id"].as_str().unwrap().to_owned();
    let refreshed = h
        .post(&format!("/admin/api/catalog/sources/{source_id}/refresh"), json!({}))
        .await;
    assert_eq!(refreshed.json()["stats"]["added"], 3);
    let cat = h.get("/admin/api/catalog").await.json();
    let names: Vec<&str> = cat["categories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Информация", "Спорт", "Новости"]);
    assert_eq!(cat["sources"][0]["epg_url"], "http://provider/epg.xml");
    let id_of = |n: &str| {
        cat["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == n)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (sport, news) = (id_of("Спорт"), id_of("Новости"));

    // A dead source is reported.
    let dead = h
        .post(
            "/admin/api/catalog/sources",
            json!({"name": "Мёртвый", "url": "http://127.0.0.1:1/none.m3u"}),
        )
        .await
        .json();
    let dead_id = dead["id"].as_str().unwrap();
    assert_eq!(
        h.post(&format!("/admin/api/catalog/sources/{dead_id}/refresh"), json!({}))
            .await
            .status,
        502
    );
    assert_eq!(
        h.delete(&format!("/admin/api/catalog/sources/{dead_id}")).await.status,
        200
    );

    // Информация is protected.
    assert_eq!(
        h.patch("/admin/api/catalog/categories/info", json!({"enabled": false}))
            .await
            .status,
        400
    );
    assert_eq!(h.delete("/admin/api/catalog/categories/info").await.status, 400);

    // A plan grants categories.
    let plan = h.get("/admin/api/state").await.json()["plans"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let p = h
        .patch(
            &format!("/admin/api/plans/{plan}"),
            json!({"category_ids": [sport, news]}),
        )
        .await
        .json();
    assert_eq!(p["features"], json!(["Спорт", "Новости"]));
    assert_eq!(
        h.patch(&format!("/admin/api/plans/{plan}"), json!({"category_ids": ["nope"]}))
            .await
            .status,
        400
    );

    // A customer gets them.
    let u = h
        .post(
            "/admin/api/users",
            json!({"username": "ivan", "plan_id": plan, "expires_at": days_from_now(60)}),
        )
        .await;
    assert_eq!(u.status, 201);
    let (uid, token) = (
        u.json()["id"].as_i64().unwrap(),
        u.json()["token"].as_str().unwrap().to_owned(),
    );
    let pl = h.playlist(&token).await;
    assert!(pl.contains("group-title=\"Спорт\",Sport 1") && pl.contains("group-title=\"Новости\",News 1"));
    assert!(pl.contains(&format!(
        "url-tvg=\"https://iptv.example/u/{token}/epg.xml,http://provider/epg.xml\""
    )));
    assert_eq!(extinf_count(&pl), 4);

    // Rename + move.
    let rows = h
        .get(&format!("/admin/api/catalog/channels?category={sport}"))
        .await
        .json();
    let sport1 = rows["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "Sport 1")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.patch(
        &format!("/admin/api/catalog/channels/{sport1}"),
        json!({"name": "Спорт Первый", "category_id": news}),
    )
    .await;
    let pl = h.playlist(&token).await;
    assert!(pl.contains("group-title=\"Новости\",Спорт Первый") && !pl.contains("Sport 1"));

    // Global kill switch.
    h.patch(
        &format!("/admin/api/catalog/categories/{news}"),
        json!({"enabled": false}),
    )
    .await;
    assert!(!h.playlist(&token).await.contains("group-title=\"Новости\""));
    h.patch(
        &format!("/admin/api/catalog/categories/{news}"),
        json!({"enabled": true}),
    )
    .await;

    // A personal pin affects this customer only, and is counted.
    let other = h
        .post(
            "/admin/api/users",
            json!({"username": "petr", "plan_id": plan, "expires_at": days_from_now(60)}),
        )
        .await
        .json();
    h.patch(
        &format!("/admin/api/users/{uid}/channels"),
        json!({"categories": {sport.clone(): false}}),
    )
    .await;
    assert!(!h.playlist(&token).await.contains("group-title=\"Спорт\""));
    assert!(
        h.playlist(other["token"].as_str().unwrap())
            .await
            .contains("group-title=\"Спорт\",Sport 2")
    );
    let state = h.get("/admin/api/state").await.json();
    assert_eq!(
        state["users"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == uid)
            .unwrap()["personal_overrides"],
        1
    );
    h.post(&format!("/admin/api/users/{uid}/channels/reset"), json!({}))
        .await;

    // The expiry gate, and renewal.
    h.patch(
        &format!("/admin/api/users/{uid}"),
        json!({"expires_at": days_from_now(-1)}),
    )
    .await;
    assert_eq!(extinf_count(&h.playlist(&token).await), 1);
    let view = h.get(&format!("/admin/api/users/{uid}/channels")).await.json();
    assert_eq!(
        (view["locked"].as_bool(), view["visibleCount"].as_u64()),
        (Some(true), Some(1))
    );
    h.patch(
        &format!("/admin/api/users/{uid}"),
        json!({"expires_at": days_from_now(30)}),
    )
    .await;
    assert_eq!(extinf_count(&h.playlist(&token).await), 4);
    h.patch(&format!("/admin/api/users/{uid}"), json!({"active": false}))
        .await;
    assert_eq!(extinf_count(&h.playlist(&token).await), 1);
    h.patch(&format!("/admin/api/users/{uid}"), json!({"active": true}))
        .await;

    // Bulk by filter.
    let bulk = h
        .post(
            "/admin/api/catalog/channels/bulk",
            json!({"enabled": false, "filter": {"category": sport}}),
        )
        .await;
    assert!(bulk.json()["changed"].as_u64().unwrap() >= 1);
    assert!(!h.playlist(&token).await.contains("Sport 2"));
    h.post(
        "/admin/api/catalog/channels/bulk",
        json!({"enabled": true, "filter": {"category": sport}}),
    )
    .await;

    // A re-import keeps the edits.
    h.post(&format!("/admin/api/catalog/sources/{source_id}/refresh"), json!({}))
        .await;
    assert!(
        h.playlist(&token)
            .await
            .contains("group-title=\"Новости\",Спорт Первый")
    );

    // ---- The stream gateway ----
    let hls = h
        .post(
            "/admin/api/catalog/channels",
            json!({"name": "HLS Channel", "url": format!("{}/live/1.m3u8", h.upstream), "category_id": sport}),
        )
        .await
        .json();
    let hls_id = hls["id"].as_str().unwrap().to_owned();
    assert_eq!(
        h.patch("/admin/api/gateway", json!({"enabled": true})).await.json()["enabled"],
        true
    );
    let info_stream = format!("https://iptv.example/hls/{token}/index.m3u8");
    let pl = h.playlist(&token).await;
    let re = regex::Regex::new(&format!(
        r"(?m)^https://iptv\.example(/c/{token}/[A-Za-z0-9_-]+/{hls_id}\.m3u8)$"
    ))
    .unwrap();
    let gate = re.captures(&pl).expect("tagged gate link")[1].to_owned();
    assert!(pl.lines().any(|l| l == "http://provider/2.ts"), "raw TS stays direct");

    // A media playlist channel is handed out as a one-variant master: the
    // player refreshes a link of this tune-in's own.
    let variant_of = |master: &str| -> String {
        let links: Vec<&str> = master
            .lines()
            .filter(|l| l.starts_with("https://iptv.example/c/"))
            .collect();
        assert_eq!(links.len(), 1, "{master}");
        links[0].replace("https://iptv.example", "")
    };
    let entry = h.get(&gate).await;
    assert_eq!(entry.status, 200);
    assert!(entry.text.contains("#EXT-X-STREAM-INF:BANDWIDTH="), "{}", entry.text);
    let media = variant_of(&entry.text);
    assert!(
        std::path::Path::new(&media).extension().is_some_and(|e| e == "m3u8"),
        "{media}"
    );
    assert_ne!(
        variant_of(&h.get(&gate).await.text),
        media,
        "each tune-in has its own link"
    );
    let m = h.get(&media).await;
    assert_eq!(m.status, 200);
    assert!(m.text.contains(&format!("{}/live/seg_001.ts", h.upstream)));
    assert!(m.text.contains(&format!("URI=\"{}/live/key.bin\"", h.upstream)));

    // The device is watching at once; too short yet to count as history.
    let now_watching = |all: Value| -> Vec<(String, String, bool)> {
        all["clients"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["user_id"] == uid)
            .flat_map(|c| c["devices"].as_array().unwrap().clone())
            .map(|d| {
                (
                    d["channel"].as_str().unwrap().to_owned(),
                    d["player"].as_str().unwrap().to_owned(),
                    d["slot"].as_bool().unwrap(),
                )
            })
            .collect()
    };
    let watching = now_watching(h.get("/admin/api/devices").await.json());
    assert_eq!(watching.len(), 1, "{watching:?}");
    assert_eq!((watching[0].0.as_str(), watching[0].2), ("HLS Channel", true));
    let state = h.get("/admin/api/state").await.json();
    let me = state["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["id"] == uid)
        .unwrap();
    assert_eq!(me["devices_active"], 1);
    let viewing = h.get(&format!("/admin/api/stats?days=1&user={uid}")).await.json();
    assert_eq!(viewing["totals"]["sessions"], 0);
    assert_eq!(viewing["daily"].as_array().unwrap().len(), 1);
    assert_eq!(viewing["daily"][0]["hours"].as_array().unwrap().len(), 24);
    // The player is named after the app that downloaded the playlist, not the
    // TV's media stack that fetches the stream.
    let app_pl = h
        .http
        .get(format!("{}/u/{token}/playlist.m3u", h.base))
        .header(header::USER_AGENT, "OTT-play/1.6.2 (Linux; Tizen)")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let app_gate = re.captures(&app_pl).expect("tagged gate link")[1].to_owned();
    assert_ne!(app_gate, gate);
    let tv = h
        .http
        .get(format!("{}{app_gate}", h.base))
        .header(header::USER_AGENT, "samsung-agent/1.1")
        .send()
        .await
        .unwrap();
    assert_eq!(tv.status().as_u16(), 200);
    let players: Vec<String> = now_watching(h.get("/admin/api/devices").await.json())
        .into_iter()
        .map(|d| d.1)
        .collect();
    assert!(players.iter().any(|p| p == "OTT Play · Samsung TV"), "{players:?}");
    // The customer's own device list names it the same way.
    let devices = h.get(&format!("/admin/api/users/{uid}/devices")).await.json();
    assert!(
        devices["devices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["player"] == "OTT Play · Samsung TV" && d["user_agent"] == "samsung-agent/1.1"),
        "{devices}"
    );
    assert_eq!(h.get("/admin/api/stats?days=0").await.status, 400);
    assert_eq!(h.get("/admin/api/stats?user=999999").await.status, 404);

    // Revoked mid-view: spliced onto the info card.
    h.write_info_loop(uid);
    // A device on the info channel is watching too, but holds no slot.
    let info = h
        .http
        .get(format!("{}/hls/{token}/index.m3u8", h.base))
        .header(header::USER_AGENT, "VLC/3.0.21 LibVLC/3.0.21")
        .send()
        .await
        .unwrap();
    assert_eq!(info.status().as_u16(), 200);
    let watching = now_watching(h.get("/admin/api/devices").await.json());
    assert_eq!(watching.iter().filter(|d| !d.2).count(), 1, "{watching:?}");
    let state = h.get("/admin/api/state").await.json();
    let me = state["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["id"] == uid)
        .unwrap();
    assert_eq!(me["devices_active"], watching.len());
    h.patch(
        &format!("/admin/api/users/{uid}/channels"),
        json!({"channels": {hls_id.clone(): false}}),
    )
    .await;
    let cut = h.get(&media).await;
    assert!(cut.text.contains(&format!("{}/live/seg_002.ts", h.upstream)));
    let splice = regex::Regex::new(&format!(r"#EXT-X-DISCONTINUITY\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:6\.000000,\nhttps://iptv\.example/hls/{token}/seg_000\.ts\?s=\d+")).unwrap();
    assert!(splice.is_match(&cut.text), "{}", cut.text);
    let tune = h.get(&format!("/c/{token}/tune1/{hls_id}.m3u8")).await;
    assert_eq!(
        (tune.status, tune.location.as_deref()),
        (302, Some(info_stream.as_str()))
    );
    // Sticky until a fresh tune-in.
    h.post(&format!("/admin/api/users/{uid}/channels/reset"), json!({}))
        .await;
    assert!(h.get(&media).await.text.contains("/hls/"));
    let tune2 = variant_of(&h.get(&format!("/c/{token}/tune2/{hls_id}.m3u8")).await.text);
    assert!(
        h.get(&tune2)
            .await
            .text
            .contains(&format!("{}/live/seg_001.ts", h.upstream))
    );
    // Legacy links keep working; unknown token / channel behave.
    assert_eq!(h.get(&format!("/c/{token}/{hls_id}")).await.status, 200);
    assert_eq!(h.get(&format!("/c/unknown-token/{hls_id}.m3u8")).await.status, 404);
    assert_eq!(
        h.get(&format!("/c/{token}/gone")).await.location.as_deref(),
        Some(info_stream.as_str())
    );

    // Master playlists gate their variants with signed links.
    let master = h
        .post(
            "/admin/api/catalog/channels",
            json!({"name": "Master", "url": format!("{}/master/index.m3u8", h.upstream), "category_id": sport}),
        )
        .await
        .json();
    let master_id = master["id"].as_str().unwrap().to_owned();
    let mtext = h.get(&format!("/c/{token}/tvA/{master_id}.m3u8")).await.text;
    let links: Vec<String> = regex::Regex::new(r#"https://iptv\.example/c/[^\s"]+\.m3u8"#)
        .unwrap()
        .find_iter(&mtext)
        .map(|m| m.as_str().to_owned())
        .collect();
    assert_eq!(links.len(), 2);
    let variant = links
        .iter()
        .find(|u| !mtext.contains(&format!("URI=\"{u}\"")))
        .unwrap()
        .replace("https://iptv.example", "");
    assert!(
        h.get(&variant)
            .await
            .text
            .contains(&format!("{}/master/v1/seg_001.ts", h.upstream))
    );
    let mut parts: Vec<String> = variant.split('/').map(str::to_owned).collect();
    parts[5] = "A".repeat(parts[5].len());
    assert_eq!(h.get(&parts.join("/")).await.status, 404, "the signature binds the URL");

    // The device limit.
    let one = h
        .post(
            "/admin/api/plans",
            json!({"name": "Один экран", "price_eur": 3, "category_ids": [sport], "max_devices": 1}),
        )
        .await
        .json();
    let ou = h
        .post(
            "/admin/api/users",
            json!({"username": "one-screen", "plan_id": one["id"], "expires_at": days_from_now(30)}),
        )
        .await
        .json();
    let (oid, otok) = (ou["id"].as_i64().unwrap(), ou["token"].as_str().unwrap().to_owned());
    h.write_info_loop(oid);
    let tv = format!("/c/{otok}/tv/{hls_id}.m3u8");
    let phone = format!("/c/{otok}/phone/{hls_id}.m3u8");
    let tv_media = variant_of(&h.get(&tv).await.text);
    assert_eq!(h.get(&tv_media).await.status, 200);
    assert_eq!(
        h.get(&phone).await.location.as_deref(),
        Some("https://iptv.example/notice/devices/index.m3u8")
    );
    let devices = h.get(&format!("/admin/api/users/{oid}/devices")).await.json();
    let allowed: Vec<bool> = devices["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["allowed"].as_bool().unwrap())
        .collect();
    assert_eq!(allowed, [true, false]);
    assert_eq!(
        h.patch(&format!("/admin/api/users/{oid}"), json!({"max_devices": 2}))
            .await
            .json()["device_limit"],
        2
    );
    let phone_media = variant_of(&h.get(&phone).await.text);
    assert_eq!(h.get(&phone_media).await.status, 200);
    assert_eq!(
        h.patch(&format!("/admin/api/users/{oid}"), json!({"max_devices": null}))
            .await
            .json()["device_limit"],
        1
    );
    assert!(
        h.get(&phone_media)
            .await
            .text
            .contains(&format!("{}/live/seg_002.ts", h.upstream)),
        "later device cut over mid-view"
    );
    assert!(!h.get(&tv_media).await.text.contains("#EXT-X-DISCONTINUITY"));
    assert_eq!(
        h.patch(&format!("/admin/api/users/{oid}"), json!({"max_devices": "x"}))
            .await
            .status,
        400
    );

    // Gateway off: new playlists are direct, old links keep working.
    h.patch("/admin/api/gateway", json!({"enabled": false})).await;
    assert!(
        h.playlist(&token)
            .await
            .contains(&format!("{}/live/1.m3u8", h.upstream))
    );
    assert_eq!(h.get(&gate).await.status, 200);

    // ---- Payments ----
    h.patch(&format!("/admin/api/plans/{plan}"), json!({"billing_period": "month"}))
        .await;
    h.patch(&format!("/admin/api/users/{uid}"), json!({"expires_at": "2099-03-15"}))
        .await;
    let pay = h
        .post(&format!("/admin/api/users/{uid}/payment"), json!({}))
        .await
        .json();
    assert_eq!(
        (pay["period"].as_str(), pay["user"]["expires_at"].as_str()),
        (Some("month"), Some("2099-04-15"))
    );
    let three = h
        .post(&format!("/admin/api/users/{uid}/payment"), json!({"count": 3}))
        .await
        .json();
    assert_eq!(three["user"]["expires_at"], "2099-07-15");
    assert_eq!(
        h.post(&format!("/admin/api/users/{uid}/payment"), json!({"count": 0}))
            .await
            .status,
        400
    );
    assert_eq!(h.post("/admin/api/users/999999/payment", json!({})).await.status, 404);
    let ledger = h.get("/admin/api/payments").await.json();
    let mine: Vec<&Value> = ledger["payments"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["user_id"] == uid)
        .collect();
    assert_eq!(mine.len(), 2);
    let price = h.get("/admin/api/state").await.json()["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == plan)
        .unwrap()["price_cents"]
        .as_i64()
        .unwrap();
    assert_eq!(mine[0]["amount_cents"].as_i64(), Some(price * 3));
    // Only the latest can be undone.
    let older = mine[1]["id"].as_str().unwrap();
    assert_eq!(h.delete(&format!("/admin/api/payments/{older}")).await.status, 409);
    let newest = mine[0]["id"].as_str().unwrap();
    let undone = h.delete(&format!("/admin/api/payments/{newest}")).await.json();
    assert_eq!(undone["user"]["expires_at"], "2099-04-15");

    // Deleting a category drops it from plans.
    let temp = h
        .post("/admin/api/catalog/categories", json!({"name": "Временная"}))
        .await
        .json();
    let temp_id = temp["id"].as_str().unwrap().to_owned();
    h.patch(
        &format!("/admin/api/plans/{plan}"),
        json!({"category_ids": [sport, news, temp_id]}),
    )
    .await;
    h.delete(&format!("/admin/api/catalog/categories/{temp_id}")).await;
    let ids = h.get("/admin/api/state").await.json()["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == plan)
        .unwrap()["category_ids"]
        .clone();
    assert_eq!(ids, json!([sport, news]));

    db.drop().await;
}

/// The encode queue through the admin API: edits and a bulk rebuild queue
/// jobs, a failure is retried and then reported, and the panel can retry,
/// cancel and clear — plus the live feed's first event.
#[tokio::test]
async fn encode_queue_admin_api() {
    let db = TestDb::new().await;
    let h = harness(&db).await;
    let anon = h.http.get(format!("{}/admin/api/jobs", h.base)).send().await.unwrap();
    assert_eq!(anon.status().as_u16(), 401);

    let plan = h.get("/admin/api/state").await.json()["plans"][0]["id"].clone();
    let u = h
        .post(
            "/admin/api/users",
            json!({"username": "queue", "plan_id": plan, "expires_at": days_from_now(30)}),
        )
        .await;
    assert_eq!(u.status, 201);

    let bulk = h.post("/admin/api/regenerate-all", json!({})).await.json();
    assert_eq!(bulk["queued"], 1);
    let jobs = h.get("/admin/api/jobs").await.json();
    assert_eq!(jobs["queue"]["workers"], 2);
    assert_eq!(jobs["queue"]["batches"][0]["reason"], "admin manual bulk regeneration");

    // ffmpeg is absent here: the encode fails, is retried once, then lands in
    // the recent list as a failure (with the batch counting it).
    let mut failed = Value::Null;
    for _ in 0..100 {
        let jobs = h.get("/admin/api/jobs").await.json();
        if let Some(f) = jobs["queue"]["recent"]
            .as_array()
            .and_then(|r| r.iter().find(|j| j["outcome"] == "failed"))
        {
            assert_eq!(f["attempt"], 2);
            assert_eq!(f["label"], "queue");
            failed = f.clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let failed_id = failed["id"].as_u64().expect("a failed job in the recent list");
    let status = h.get("/admin/api/generation-status").await.json();
    assert!(status.get("active").is_some() && status.get("queue").is_some());

    assert_eq!(
        h.post(&format!("/admin/api/jobs/{failed_id}/retry"), json!({}))
            .await
            .status,
        200
    );
    assert_eq!(h.post("/admin/api/jobs/999999/cancel", json!({})).await.status, 404);
    let cleared = h.post("/admin/api/jobs/clear", json!({})).await;
    assert_eq!(cleared.status, 200);
    assert!(cleared.json()["dropped"].is_u64());

    let mut feed = h
        .http
        .get(format!("{}/admin/api/jobs/events", h.base))
        .header(header::COOKIE, &h.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        feed.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    let first = feed.chunk().await.unwrap().unwrap();
    let first = String::from_utf8_lossy(&first);
    assert!(first.starts_with("event: jobs\n"), "{first}");
    assert!(first.contains("\"queue\""));
    drop(feed);

    db.drop().await;
}

/// Channel diagnostics through the real gateway: a watched channel shows up
/// live, a channel the provider cannot serve lands in the problem register
/// (and the menu badge) with its way out under way, a failed check holds it
/// there, and it leaves on its own (here: deleted from the catalog).
#[tokio::test]
async fn diagnostics_live_view_register_and_way_out() {
    let db = TestDb::new().await;
    let h = harness(&db).await;
    let cat = h
        .post("/admin/api/catalog/categories", json!({"name": "Спорт"}))
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let add = |name: &'static str, url: String| {
        let cat = cat.clone();
        let h = &h;
        async move {
            h.post(
                "/admin/api/catalog/channels",
                json!({"name": name, "url": url, "category_id": cat}),
            )
            .await
            .json()["id"]
                .as_str()
                .unwrap()
                .to_owned()
        }
    };
    let good = add("Рабочий", format!("{}/live/1.m3u8", h.upstream)).await;
    let dead = add("Мёртвый", "http://127.0.0.1:1/dead.m3u8".to_owned()).await;
    let plan = h
        .post(
            "/admin/api/plans",
            json!({"name": "Спорт", "price_eur": 5, "category_ids": [cat]}),
        )
        .await
        .json();
    let user = h
        .post(
            "/admin/api/users",
            json!({"username": "viewer", "plan_id": plan["id"], "expires_at": days_from_now(30)}),
        )
        .await
        .json();
    let token = user["token"].as_str().unwrap().to_owned();
    h.patch("/admin/api/gateway", json!({"enabled": true})).await;

    // Tune in and refresh the quality once: watched, healthy.
    let entry = h.get(&format!("/c/{token}/tv/{good}.m3u8")).await;
    assert_eq!(entry.status, 200);
    let variant = entry
        .text
        .lines()
        .find(|l| l.starts_with("https://iptv.example/c/"))
        .unwrap()
        .replace("https://iptv.example", "");
    assert_eq!(h.get(&variant).await.status, 200);
    let all = h.get("/admin/api/diagnostics").await.json();
    let live = &all["channels"][0];
    assert_eq!(live["channel_id"], good.as_str());
    assert_eq!(live["name"], "Рабочий");
    assert_eq!(live["group"], "Спорт");
    assert_eq!(live["state"], "ok");
    assert_eq!(live["viewers"][0]["username"], "viewer");
    assert_eq!(live["viewers"][0]["state"], "ok");
    assert_eq!(live["minutes"].as_array().unwrap().len(), 30);
    assert!(all["problems"].as_array().unwrap().is_empty());

    // The provider cannot serve the other one: it never opens, once the
    // player's retry has had its chance.
    assert_eq!(h.get(&format!("/c/{token}/tv/{dead}.m3u8")).await.status, 502);
    assert!(
        h.get("/admin/api/diagnostics").await.json()["problems"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    h.state.gateway.diagnostics().tick(crate::core::util::now_ms() + 30_000);
    let all = h.get("/admin/api/diagnostics").await.json();
    let problem = &all["problems"][0];
    assert_eq!(problem["channel_id"], dead.as_str());
    assert_eq!(problem["kinds"], json!(["no_open"]));
    assert_eq!(
        (problem["count"].as_u64(), problem["clients"].as_u64()),
        (Some(1), Some(1))
    );
    assert_eq!(problem["ongoing"], true);
    assert_eq!(problem["verification"]["checkable"], true);
    assert_eq!(problem["verification"]["probes_ok"], 0);
    assert_eq!(all["verify"]["probes"], 3);
    assert_eq!(h.get("/admin/api/devices").await.json()["problem_channels"], 1);
    let detail = h.get(&format!("/admin/api/diagnostics/channels/{dead}")).await.json();
    assert_eq!(detail["history"][0]["kind"], "no_open");
    assert_eq!(detail["history"][0]["detail"], "connect");
    assert_eq!(detail["checkable"], true);
    let check = h
        .post(&format!("/admin/api/diagnostics/channels/{dead}/check"), json!({}))
        .await
        .json();
    assert_eq!(check["verdict"], "error");
    assert_eq!(check["steps"][0]["step"], "playlist");
    assert_eq!(check["steps"][0]["error"], "connect");
    // The failed check counts against its way out.
    let detail = h.get(&format!("/admin/api/diagnostics/channels/{dead}")).await.json();
    assert_eq!(detail["verification"]["last_probe"]["passed"], false);
    assert_eq!(detail["verification"]["last_probe"]["error"], "connect");
    assert!(detail["last_resolved"].is_null());
    // No manual way out any more.
    assert_eq!(
        h.post(&format!("/admin/api/diagnostics/channels/{dead}/resolve"), json!({}))
            .await
            .status,
        404
    );

    // Stored by the background flush; the job keeps it while it is not
    // shown to work.
    crate::http::diagnostics::flush_incidents(&h.state).await;
    crate::http::diagnostics::verify_register(&h.state).await;
    assert_eq!(
        h.get("/admin/api/diagnostics").await.json()["problems"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // Deleted from the catalog: it leaves, recorded; badge too.
    assert_eq!(
        h.delete(&format!("/admin/api/catalog/channels/{dead}")).await.status,
        200
    );
    crate::http::diagnostics::verify_register(&h.state).await;
    let all = h.get("/admin/api/diagnostics").await.json();
    assert!(all["problems"].as_array().unwrap().is_empty());
    let resolved = &all["resolved"][0];
    assert_eq!(resolved["channel_id"], dead.as_str());
    assert_eq!(resolved["name"], "Мёртвый");
    assert_eq!(resolved["how"], "removed");
    assert_eq!(resolved["kinds"], json!(["no_open"]));
    assert_eq!(
        (resolved["count"].as_i64(), resolved["clients"].as_i64()),
        (Some(1), Some(1))
    );
    assert_eq!(h.get("/admin/api/devices").await.json()["problem_channels"], 0);
    let detail = h.get(&format!("/admin/api/diagnostics/channels/{dead}")).await.json();
    assert_eq!(detail["count"], 0);
    assert!(detail["verification"].is_null());
    assert_eq!(detail["last_resolved"]["how"], "removed");
    assert_eq!(
        h.post("/admin/api/diagnostics/channels/nope/check", json!({}))
            .await
            .status,
        404
    );
    db.drop().await;
}

#[tokio::test]
async fn mirror_source_shares_edits_and_routes_plans_and_clients() {
    let db = TestDb::new().await;
    // Bind upstream first so its playlists can carry absolute URLs pointing back to it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_base = format!("http://{}", listener.local_addr().unwrap());
    let up_full = format!(
        "#EXTM3U url-tvg=\"http://provider/full-epg.xml\"\n\
         #EXTINF:-1 tvg-id=\"ch1\" group-title=\"1. Federal\",Первый\n{up_base}/hls/full/ch1.m3u8\n\
         #EXTINF:-1 tvg-id=\"ch2\" group-title=\"1. Federal\",Россия\n{up_base}/hls/full/ch2.m3u8\n\
         #EXTINF:-1 tvg-id=\"ch3\" group-title=\"9. Sport\",Матч ТВ\n{up_base}/hls/full/ch3.m3u8\n"
    );
    let up_nosport = format!(
        "#EXTM3U url-tvg=\"http://provider/nosport-epg.xml\"\n\
         #EXTINF:-1 tvg-id=\"ch1\" group-title=\"2. Federal\",Первый\n{up_base}/hls/nosport/ch1.m3u8\n\
         #EXTINF:-1 tvg-id=\"ch2\" group-title=\"2. Federal\",Россия\n{up_base}/hls/nosport/ch2.m3u8\n"
    );
    let up_est = format!("#EXTM3U\n#EXTINF:-1 group-title=\"Estonia\",ETV\n{up_base}/hls/est/etv.m3u8\n");
    let provider = Router::new()
        .route(
            "/full.m3u",
            get(move || {
                let b = up_full.clone();
                async move { b }
            }),
        )
        .route(
            "/nosport.m3u",
            get(move || {
                let b = up_nosport.clone();
                async move { b }
            }),
        )
        .route(
            "/estonia.m3u",
            get(move || {
                let b = up_est.clone();
                async move { b }
            }),
        )
        .route(
            "/hls/full/ch1.m3u8",
            get(|| async { "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.000,\nfull_seg_001.ts\n" }),
        )
        .route(
            "/hls/nosport/ch1.m3u8",
            get(|| async {
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.000,\nnosport_seg_001.ts\n"
            }),
        )
        .route(
            "/hls/full/ch3.m3u8",
            get(|| async { "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.000,\nsport_seg_001.ts\n" }),
        );
    tokio::spawn(async move {
        axum::serve(listener, provider.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });

    let h = harness(&db).await;
    h.patch("/admin/api/gateway", json!({"enabled": true})).await;

    // 1. Add primary source (tvteam) + independent source (estonia).
    let src_full = h
        .post(
            "/admin/api/catalog/sources",
            json!({ "name": "tvteam", "url": format!("{up_base}/full.m3u") }),
        )
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        h.post(&format!("/admin/api/catalog/sources/{src_full}/refresh"), json!({}))
            .await
            .status,
        200
    );

    let src_est = h
        .post(
            "/admin/api/catalog/sources",
            json!({ "name": "estonia", "url": format!("{up_base}/estonia.m3u") }),
        )
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        h.post(&format!("/admin/api/catalog/sources/{src_est}/refresh"), json!({}))
            .await
            .status,
        200
    );

    // 2. Curate tvteam: rename category, rename ch1, disable ch2.
    let cat = h.get("/admin/api/catalog").await.json();
    let cats = cat["categories"].as_array().unwrap();
    let fed_id = cats.iter().find(|c| c["name"] == "1. Federal").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sport_id = cats.iter().find(|c| c["name"] == "9. Sport").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let est_id = cats.iter().find(|c| c["name"] == "Estonia").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        h.patch(
            &format!("/admin/api/catalog/categories/{fed_id}"),
            json!({ "name": "Федеральные" })
        )
        .await
        .status,
        200
    );
    assert_eq!(
        h.patch(
            &format!("/admin/api/catalog/categories/{sport_id}"),
            json!({ "name": "Спорт" })
        )
        .await
        .status,
        200
    );

    let ch_rows = h.get("/admin/api/catalog/channels?pageSize=50").await.json();
    let rows = ch_rows["rows"].as_array().unwrap();
    let ch1_id = rows.iter().find(|c| c["name"] == "Первый").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ch2_id = rows.iter().find(|c| c["name"] == "Россия").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sport_ch_id = rows.iter().find(|c| c["name"] == "Матч ТВ").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        h.patch(
            &format!("/admin/api/catalog/channels/{ch1_id}"),
            json!({ "name": "Первый HD" })
        )
        .await
        .status,
        200
    );
    assert_eq!(
        h.patch(
            &format!("/admin/api/catalog/channels/{ch2_id}"),
            json!({ "enabled": false })
        )
        .await
        .status,
        200
    );

    // 3. Add mirror source pointing to tvteam and refresh.
    let src_nosport = h
        .post(
            "/admin/api/catalog/sources",
            json!({ "name": "tvteam non sport", "url": format!("{up_base}/nosport.m3u"), "mirror_of": src_full }),
        )
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        h.post(&format!("/admin/api/catalog/sources/{src_nosport}/refresh"), json!({}))
            .await
            .status,
        200
    );

    // No duplicate categories or channels created!
    let cat_after = h.get("/admin/api/catalog").await.json();
    assert_eq!(cat_after["categories"].as_array().unwrap().len(), 4); // Информация + Федеральные + Спорт + Estonia
    assert_eq!(cat_after["totals"]["channels"].as_u64(), Some(6)); // 2 builtins + 3 tvteam + 1 estonia
    let mirror_src_view = cat_after["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == src_nosport)
        .unwrap();
    assert_eq!(mirror_src_view["matched_count"].as_u64(), Some(2));
    assert_eq!(mirror_src_view["exclusive_count"].as_u64(), Some(0));

    // Primary cannot be deleted while mirror exists.
    assert_eq!(
        h.delete(&format!("/admin/api/catalog/sources/{src_full}")).await.status,
        409
    );

    // 4. Configure plans: Standard -> tvteam non sport, Pro -> tvteam (default).
    assert_eq!(
        h.patch(
            "/admin/api/plans/standard",
            json!({ "category_ids": [fed_id, sport_id, est_id], "source_overrides": { src_full.clone(): src_nosport.clone() } }),
        )
        .await
        .status,
        200
    );
    assert_eq!(
        h.patch(
            "/admin/api/plans/pro",
            json!({ "category_ids": [fed_id, sport_id, est_id] })
        )
        .await
        .status,
        200
    );

    // Create 2 clients: Anna on Standard (non-sport mirror), Boris on Pro (full primary).
    let anna = h
        .post(
            "/admin/api/users",
            json!({ "username": "Anna", "plan_id": "standard", "expires_at": days_from_now(30) }),
        )
        .await
        .json();
    let boris = h
        .post(
            "/admin/api/users",
            json!({ "username": "Boris", "plan_id": "pro", "expires_at": days_from_now(30) }),
        )
        .await
        .json();
    let anna_tok = anna["token"].as_str().unwrap();
    let boris_tok = boris["token"].as_str().unwrap();

    // Verify playlists: identical renamed names & categories; Anna has no Sport and gets nosport EPG.
    let anna_m3u = h.playlist(anna_tok).await;
    let boris_m3u = h.playlist(boris_tok).await;
    assert!(anna_m3u.contains("group-title=\"Федеральные\",Первый HD"));
    assert!(boris_m3u.contains("group-title=\"Федеральные\",Первый HD"));
    assert!(!anna_m3u.contains("Россия") && !boris_m3u.contains("Россия"));
    assert!(!anna_m3u.contains("Матч ТВ") && boris_m3u.contains("group-title=\"Спорт\",Матч ТВ"));
    assert!(anna_m3u.contains("ETV") && boris_m3u.contains("ETV"));
    assert!(anna_m3u.contains("nosport-epg.xml") && !anna_m3u.contains("full-epg.xml"));
    assert!(boris_m3u.contains("full-epg.xml") && !boris_m3u.contains("nosport-epg.xml"));

    // Verify gateway serves nosport upstream for Anna and full upstream for Boris on the SAME channel id!
    let anna_master = h.get(&format!("/c/{anna_tok}/tv/{ch1_id}.m3u8")).await;
    assert_eq!(anna_master.status, 200);
    let anna_var = anna_master
        .text
        .lines()
        .find(|l| l.starts_with("http"))
        .unwrap()
        .replace("https://iptv.example", "");
    let anna_media = h.get(&anna_var).await;
    assert_eq!(anna_media.status, 200);
    assert!(anna_media.text.contains("nosport_seg_001.ts"));

    let boris_master = h.get(&format!("/c/{boris_tok}/tv/{ch1_id}.m3u8")).await;
    assert_eq!(boris_master.status, 200);
    let boris_var = boris_master
        .text
        .lines()
        .find(|l| l.starts_with("http"))
        .unwrap()
        .replace("https://iptv.example", "");
    let boris_media = h.get(&boris_var).await;
    assert_eq!(boris_media.status, 200);
    assert!(boris_media.text.contains("full_seg_001.ts"));

    // Anna is refused Sport at the gateway (302 to info loop), Boris gets it!
    let anna_sport = h.get(&format!("/c/{anna_tok}/tv/{sport_ch_id}.m3u8")).await;
    assert_eq!(anna_sport.status, 302);
    let boris_sport = h.get(&format!("/c/{boris_tok}/tv/{sport_ch_id}.m3u8")).await;
    assert_eq!(boris_sport.status, 200);

    // Personal client override: pin Anna back to primary (tvteam) even though her plan uses mirror.
    let anna_id = anna["id"].as_i64().unwrap();
    assert_eq!(
        h.patch(
            &format!("/admin/api/users/{anna_id}"),
            json!({ "source_overrides": { src_full.clone(): src_full.clone() } })
        )
        .await
        .status,
        200
    );
    let anna_m3u_after = h.playlist(anna_tok).await;
    assert!(anna_m3u_after.contains("Матч ТВ"));

    // Delete mirror cleans up plan/user overrides cleanly.
    assert_eq!(
        h.delete(&format!("/admin/api/catalog/sources/{src_nosport}"))
            .await
            .status,
        200
    );
    let state = h.get("/admin/api/state").await.json();
    let std_plan = state["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "standard")
        .unwrap();
    assert_eq!(std_plan["source_overrides"], json!({}));

    db.drop().await;
}
