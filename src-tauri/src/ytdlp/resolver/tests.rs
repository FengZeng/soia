use super::{client, discovery, Mode, Preferences, Server, Track, resolve_media, resolve_cast};
use super::super::{ResolvedCastStreams, ResolvedMedia, YtdlpFormatSettings, YtdlpVideoCodec};
use serde_json::{json, Value};
use std::sync::Arc;

const ID: &str = "8ca6f502-93bf-4db4-a9ae-263564b46885";
const PAGE: &str = "https://1.1.1.1/watch?v=test&p=2";

fn server(address: &str) -> Server {
    Server { instance_id: ID.to_string(), name: "Test".to_string(), address: address.to_string(),
        auth: "none".to_string(), route: "direct".to_string(), discovered: false, credential_id: None }
}

#[test]
fn mode_and_identity_are_explicit() {
    let prefs = |mode| Preferences { mode, selected: Some(ID.into()), servers: vec![server("http://192.168.1.10:9800")] };
    assert!(prefs(Mode::Remote).active(true).unwrap().is_some());
    assert!(prefs(Mode::Auto).active(false).unwrap().is_some());
    #[cfg(desktop)]
    assert!(prefs(Mode::Auto).active(true).unwrap().is_none());
    assert!(prefs(Mode::Off).active(true).is_err());
    let mut p = prefs(Mode::Remote);
    p.selected = Some("missing".into());
    assert!(p.active(true).is_err());
}

#[test]
fn addresses_keep_prefix_and_reject_credentials() {
    for (input, expected) in [
        ("192.168.1.10", "http://192.168.1.10:9800/"),
        ("nas.local:1111", "http://nas.local:1111/"),
        ("nas.local/path", "http://nas.local:9800/path"),
        ("https://nas.home.arpa/resolver", "https://nas.home.arpa/resolver"),
    ] {
        assert_eq!(client::normalize_address(input).unwrap().as_str(), expected);
    }
    for input in ["ftp://host", "http://user:password@nas", "http://nas/?token=secret", "[::1]"] {
        assert!(client::normalize_address(input).is_err());
    }
    for url in ["file:///secret", "http://127.1", "http://192.168.1.11/", "https://[::1]/", "http://host.local",
        "http://169.254.169.254/", "http://user:password@example.org", "edl://evil"] {
        assert!(client::public_host(url).is_none());
    }
}

fn info(id: &str) -> Value {
    json!({"instance_id":id, "api_version":"1.2", "server_version":"0.3.0", "auth":"none", "ready":true,
        "engine":{"version":"test"}, "capabilities":{"extract":true,"resolve":true,"playlist":true,
            "routes":["direct"], "future":true}, "limits":{"playlist_page_size":2}})
}

#[test]
fn saved_instance_must_match_before_sending_media_or_tokens() {
    let info: client::Info = serde_json::from_value(info(ID)).unwrap();
    let mut saved = server("http://127.0.0.1");
    assert!(info.verify(&saved).is_ok());
    saved.auth = "token".into();
    assert_eq!(info.verify(&saved).unwrap_err(), "resolver:identity");
    saved.auth = "none".into();
    saved.route = "obsolete".into();
    assert_eq!(info.verify(&saved).unwrap_err(), "resolver:route_forbidden");
    saved.instance_id = "foreign".into();
    assert_eq!(info.verify(&saved).unwrap_err(), "resolver:identity");
}

// A real loopback HTTP peer also checks the prefix, payload and request order.
async fn peer(actions: Vec<(&'static str, Value, Value)>) -> (Server, tokio::task::JoinHandle<()>) {
    peer_with_cache(actions, "").await
}

async fn peer_with_cache(actions: Vec<(&'static str, Value, Value)>, cache: &'static str) -> (Server, tokio::task::JoinHandle<()>) {
    peer_with_hook(actions, cache, |_| {}).await
}

async fn peer_with_hook(
    actions: Vec<(&'static str, Value, Value)>, cache: &'static str, before_reply: impl Fn(&str) + Send + 'static,
) -> (Server, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let saved = server(&format!("http://{}/prefix", listener.local_addr().unwrap()));
    let handle = tokio::spawn(async move {
        for (path, expected, response) in actions {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line.split_whitespace().nth(1).unwrap(), format!("/prefix/v1/{path}"));
            let mut length = 0;
            loop {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" || line.is_empty() { break; }
                let lower = line.to_ascii_lowercase();
                assert!(!lower.starts_with("authorization:") && !lower.starts_with("cookie:"));
                if let Some(n) = lower.strip_prefix("content-length:") { length = n.trim().parse().unwrap(); }
            }
            if length > 0 {
                let mut body = vec![0; length];
                reader.read_exact(&mut body).await.unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
            } else { assert!(expected.is_null()); }
            before_reply(path);
            let data = response.to_string();
            let header = if cache.is_empty() { String::new() } else { format!("X-Resolver-Cache: {cache}\r\n") };
            let reply = format!("HTTP/1.1 200 OK\r\n{header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len());
            reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    });
    (saved, handle)
}

#[tokio::test]
async fn playlist_crosses_empty_pages_and_rejects_stuck_cursor() {
    for next in [Value::Null, json!(2)] {
        let (s, task) = peer(vec![
            ("info", Value::Null, info(ID)),
            ("playlist", json!({"url":PAGE,"route":"direct","limit":2,"offset":0}),
                json!({"title":"test","entries":[],"next_offset":2})),
            ("playlist", json!({"url":PAGE,"route":"direct","limit":2,"offset":2}),
                json!({"entries":[{"url":PAGE,"index":2},{"url":"file:///secret","index":3}],"next_offset":next})),
        ]).await;
        let list = super::playlist(s, PAGE).await;
        task.await.unwrap();
        if next.is_null() {
            let result = list.unwrap();
            assert_eq!(result.entries.len(), 1);
            assert_eq!(result.entries[0].url, PAGE);
        } else { assert_eq!(list.err().unwrap(), "resolver:pagination"); }
    }
}

// These tests exercise the same process-wide current-item cache.
static SELECTION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn track(media: &ResolvedMedia, index: usize) -> &Arc<Track> {
    media.streams[index].resolver_track.as_ref().unwrap()
}

#[derive(Default)]
struct TestTokens {
    entries: std::collections::HashMap<String, String>,
    locked: Option<String>,
}

impl super::credentials::TokenStore for TestTokens {
    async fn store(&mut self, server: &Server, secret: String) -> Result<(), String> {
        let account = super::credentials::account(server);
        assert!(!self.entries.contains_key(&account), "never overwrite a live token");
        self.entries.insert(account, secret);
        Ok(())
    }

    async fn remove(&mut self, server: &Server) -> Result<(), String> {
        let account = super::credentials::account(server);
        if self.locked.as_ref() == Some(&account) { return Err("resolver:keyring".into()); }
        self.entries.remove(&account);
        Ok(())
    }
}

fn protected_prefs() -> (Preferences, TestTokens) {
    let mut saved = server("http://192.168.1.2:9800");
    saved.auth = "token".into();
    let mut tokens = TestTokens::default();
    tokens.entries.insert(format!("{ID}@{}", saved.address), "original".into());
    (Preferences { mode: Mode::Remote, selected: Some(ID.into()), servers: vec![saved] }, tokens)
}

#[tokio::test]
async fn a_failed_settings_write_rolls_back_only_the_staged_token() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing/yt_resolver.json");
    for new_server in [false, true] {
        let (mut prefs, mut tokens) = protected_prefs();
        let target = prefs.servers[0].clone();
        if new_server {
            prefs = Preferences::default();
            tokens.entries.clear();
        }
        let original = tokens.entries.clone();
        let error = super::commit_selection(&missing, prefs, target, Some("replacement".into()), &mut tokens)
            .await.err().unwrap();
        assert_eq!(error, "resolver:settings");
        assert_eq!(tokens.entries, original);
        assert!(!missing.exists());
    }
}

#[tokio::test]
async fn rotating_a_token_commits_the_new_account_and_retires_the_old_one() {
    let _guard = SELECTION.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("yt_resolver.json");
    let (prefs, mut tokens) = protected_prefs();
    crate::store::json_io::write_json(&path, &prefs).unwrap();
    let target = prefs.servers[0].clone();
    let result = super::commit_selection(&path, prefs, target, Some("replacement".into()), &mut tokens)
        .await.unwrap();
    assert!(matches!(result, super::Selection::Selected { old_token_retained: false, .. }));
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(!file.contains("replacement"));
    let stored: Preferences = serde_json::from_str(&file).unwrap();
    let selected = stored.active(true).unwrap().unwrap();
    assert!(selected.credential_id.is_some());
    assert_eq!(tokens.entries.len(), 1);
    assert_eq!(tokens.entries[&super::credentials::account(&selected)], "replacement");
    assert!(!super::reset(&path, &mut tokens).await.unwrap().cleanup_incomplete);
    assert!(tokens.entries.is_empty());
}

#[tokio::test]
async fn reset_recovers_corrupt_settings_and_continues_past_locked_tokens() {
    let _guard = SELECTION.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("yt_resolver.json");
    let (mut prefs, mut tokens) = protected_prefs();
    tokens.locked = Some(super::credentials::account(&prefs.servers[0]));
    let mut other = prefs.servers[0].clone();
    other.instance_id = uuid::Uuid::new_v4().to_string();
    tokens.entries.insert(super::credentials::account(&other), "second".into());
    prefs.servers.push(other);
    crate::store::json_io::write_json(&path, &prefs).unwrap();
    let reset = super::reset(&path, &mut tokens).await.unwrap();
    assert!(reset.cleanup_incomplete);
    assert!(reset.prefs == Preferences::default());
    assert!(!path.exists());
    assert_eq!(tokens.entries.len(), 1);
    assert!(tokens.entries.contains_key(tokens.locked.as_ref().unwrap()));

    std::fs::write(&path, b"{broken").unwrap();
    let reset = super::reset(&path, &mut tokens).await.unwrap();
    assert!(reset.cleanup_incomplete);
    assert!(!path.exists());
    assert!(!super::reset(&path, &mut tokens).await.unwrap().cleanup_incomplete);
}

#[tokio::test]
async fn selecting_a_discovered_server_persists_the_default_route_after_one_info_request() {
    let _guard = SELECTION.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("yt_resolver.json");
    let mut response = info(ID);
    response["capabilities"]["routes"] = json!(["direct", "default"]);
    let (s, task) = peer(vec![("info", Value::Null, response)]).await;
    let target = serde_json::from_value(json!({
        "address":s.address, "instanceId":ID, "auth":"none", "discovered":true,
    })).unwrap();
    let result = super::select(&settings, target, None, false).await.unwrap();
    task.await.unwrap();
    assert_eq!(serde_json::to_value(result).unwrap()["status"], "selected");
    let prefs: Preferences = serde_json::from_slice(&std::fs::read(settings).unwrap()).unwrap();
    let active = prefs.active(true).unwrap().unwrap();
    assert_eq!(active.address, s.address);
    assert_eq!(active.route, "default");
    assert!(active.discovered);
}

#[tokio::test]
async fn authentication_and_changed_endpoints_leave_the_previous_selection_intact() {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("yt_resolver.json");
    let previous = Preferences {
        mode: Mode::Remote, selected: Some(ID.into()), servers: vec![server("http://192.168.1.2:9800")],
    };
    let before = serde_json::to_vec(&previous).unwrap();
    std::fs::write(&settings, &before).unwrap();
    let mut protected = info(ID);
    protected["auth"] = json!("token");
    let (s, task) = peer(vec![
        ("info", Value::Null, protected.clone()), ("info", Value::Null, protected),
        ("info", Value::Null, info(ID)),
    ]).await;
    let manual = serde_json::from_value(json!({"address":s.address})).unwrap();
    let change = super::select(&settings, manual, None, false).await.unwrap();
    let change = serde_json::to_value(change).unwrap();
    assert_eq!(change["status"], "confirmChange");
    let confirmed = serde_json::from_value(change["server"].clone()).unwrap();
    let challenge = super::select(&settings, confirmed, None, true).await.unwrap();
    let challenge = serde_json::to_value(challenge).unwrap();
    assert_eq!(challenge["status"], "tokenRequired");
    assert_eq!(challenge["server"]["route"], "direct");
    let bound = serde_json::from_value(challenge["server"].clone()).unwrap();
    let error = super::select(&settings, bound, Some("test-token".into()), true).await.err().unwrap();
    assert_eq!(error, "resolver:identity");
    assert_eq!(std::fs::read(settings).unwrap(), before);
    task.await.unwrap();
}

#[tokio::test]
async fn extract_has_no_preferences_and_never_uses_an_incompatible_combined_track() {
    let _guard = SELECTION.lock().await;
    let data = json!({"is_live":false, "duration":110.5,"formats":[
        {"id":"c","type":"combined","protocol":"http","url":"https://1.1.1.1/movie","headers":{},"video_codec":"avc1","height":1080},
        {"id":"v","type":"video","protocol":"http","url":"https://1.1.1.1/video","headers":{"Referer":"https://video.example/","Cookie":"bad"},"video_codec":"av01.0","height":1080},
        {"id":"a","type":"audio","protocol":"http","url":"https://1.1.1.1/aac","headers":{"User-Agent":"audio"},"audio_codec":"mp4a.40.2","audio_bitrate_kbps":128},
        {"id":"o","type":"audio","protocol":"http","url":"https://1.1.1.1/opus","headers":{"Authorization":"bad"},"audio_codec":"opus","audio_bitrate_kbps":160},
        {"id":"e","type":"combined","protocol":"http","url":"https://1.1.1.1/expired","headers":{},"video_codec":"av01","height":1080,"expires_at":1}
    ]});
    let request = json!({"url":PAGE,"route":"direct","refresh":false});
    let (s, task) = peer(vec![
        ("info", Value::Null, info(ID)), ("extract", request, data),
    ]).await;
    let prefs = YtdlpFormatSettings { video_codec: YtdlpVideoCodec::Av1, ..Default::default() };
    let local = resolve_media(s.clone(), PAGE, &prefs).await.unwrap();
    assert_eq!(local.streams.len(), 2);
    assert!(local.streams[0].url.ends_with("/video"));
    assert_eq!(local.streams[0].headers.len(), 1);
    assert!(local.streams[1].url.ends_with("/opus"));
    assert!(local.streams[1].headers.is_empty());
    assert!(!local.retry.unwrap().was_denied());
    // Cast and a codec change must work even after the peer has stopped serving.
    let changed = resolve_media(s.clone(), PAGE, &YtdlpFormatSettings {
        video_codec: YtdlpVideoCodec::H264, ..Default::default()
    }).await.unwrap();
    assert_eq!(changed.streams.len(), 1);
    assert!(changed.streams[0].url.ends_with("/movie"));
    let cast = resolve_cast(s, PAGE, &prefs).await.unwrap();
    let ResolvedCastStreams::VideoAudio { video_url, audio_url, public_only: true, .. } = cast else { panic!() };
    assert!(video_url.ends_with("/video") && audio_url.ends_with("/aac"));
    task.await.unwrap();
}

#[tokio::test]
async fn a_failed_gateway_registration_never_exposes_a_remote_stream_to_mpv() {
    let _guard = SELECTION.lock().await;
    let data = json!({"is_live":false,"formats":[
        {"id":"c","type":"combined","protocol":"http","url":"https://1.1.1.1/movie","headers":{},"video_codec":"avc1"},
        {"id":"v","type":"video","protocol":"http","url":"https://1.1.1.1/video","headers":{},"video_codec":"av01"},
        {"id":"a","type":"audio","protocol":"http","url":"https://1.1.1.1/audio","headers":{}}
    ]});
    let (s, task) = peer(vec![
        ("info", Value::Null, info(ID)),
        ("extract", json!({"url":PAGE, "route":"direct", "refresh":false}), data),
    ]).await;
    for (video_codec, count) in [(YtdlpVideoCodec::H264, 1), (YtdlpVideoCodec::Av1, 2)] {
        let prefs = YtdlpFormatSettings { video_codec, ..Default::default() };
        let mut media = resolve_media(s.clone(), PAGE, &prefs).await.unwrap();
        assert_eq!(media.streams.len(), count);
        assert!(media.streams.iter().all(|s| s.resolver_track.is_some()));
        // Force registration to return None even when another test has started the global listener.
        media.streams.last_mut().unwrap().url = "invalid:unregisterable".into();
        let error = crate::mpv::adapt_resolved_media(media).err().unwrap();
        assert_eq!(error, "Could not open YtResolver media through the Soia media gateway.");
    }
    task.await.unwrap();
}

#[tokio::test]
async fn resolve_only_negotiation_keeps_manifest_and_live_status() {
    let _guard = SELECTION.lock().await;
    let mut old = info(ID);
    old["capabilities"]["extract"] = json!(false);
    let (s, task) = peer(vec![
        ("info", Value::Null, old),
        ("resolve", json!({"url":PAGE,"route":"direct","refresh":false,"max_height":1080,"preferred_video_codec":"auto"}),
            json!({"is_live":true,"duration":null,"alternatives":null,"streams":[
                {"id":"m","type":"manifest","protocol":"hls","url":"https://1.1.1.1/stream.m3u8","headers":{}}
            ]})),
    ]).await;
    let local = resolve_media(s, PAGE, &Default::default()).await.unwrap();
    assert!(local.is_live_playback);
    assert_eq!(local.streams.len(),1);
    task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a trusted local server and a public sample"]
async fn lan_playback() {
    crate::logging::init();
    let address = std::env::var("SOIA_TEST_RESOLVER").unwrap();
    let url = std::env::var("SOIA_TEST_PAGE").unwrap();
    let (api, info) = client::Api::connect(&address).await.unwrap();
    assert!(info.ready && info.auth == "none");
    let mut s = server(&api.base);
    s.instance_id = info.instance_id;
    s.route = std::env::var("SOIA_TEST_ROUTE").unwrap_or_else(|_| "default".to_string());
    if std::env::var_os("SOIA_TEST_PLAYLIST").is_some() {
        let list = super::playlist(s, &url).await.unwrap();
        println!("playlist entries={}", list.entries.len());
        assert!(!list.entries.is_empty());
        return;
    }
    let prefs = YtdlpFormatSettings { max_height:720, video_codec:YtdlpVideoCodec::H264 };
    let resolved = resolve_media(s.clone(), &url, &prefs).await.unwrap();
    let cast = resolve_cast(s, &url, &prefs).await.unwrap();
    println!("playback tracks={} cast split={} live={}", resolved.streams.len(),
        matches!(cast, ResolvedCastStreams::VideoAudio { .. }), resolved.is_live_playback);
    let listener = crate::media_gateway::loopback_for_test().await;
    let media = crate::mpv::adapt_resolved_media(resolved).unwrap();
    assert!(media.url.starts_with("edl://") || crate::media_gateway::is_loopback_media_url(&media.url));
    tokio::task::spawn_blocking(move || crate::mpv::check_audio_video(&media.url)).await.unwrap();
    listener.abort();
    log::logger().flush();
}

#[tokio::test]
#[ignore = "needs mDNS on the test LAN"]
async fn lan_discovery() {
    let address = std::env::var("SOIA_TEST_RESOLVER").unwrap();
    let (api, info) = client::Api::connect(&address).await.unwrap();
    let entries = discovery::discover_resolvers().await.unwrap();
    assert!(entries.iter().any(|e| e.instance_id == info.instance_id && e.address == api.base && e.auth == info.auth));
}

#[test]
fn direct_media_and_signed_downloads_do_not_need_a_page_resolver() {
    use super::super::is_likely_direct_stream_url as direct;
    for url in [
        "https://example.org/clip.M4S?start=10", "https://example.org/stream.M3U8",
        "https://example.org/file?X-Amz-Signature=example", "https://v.bilivideo.com/resource",
        "https://sample.googlevideo.com/videoplayback?id=123", "https://example.org/dash/manifest.mpd",
    ] {
        assert!(direct(url));
    }
    assert!(!direct("https://www.bilibili.com/video/BV1ms411Q7vw/?p=4"));
    assert!(!direct("https://www.youtube.com/watch?v=test"));
}

#[tokio::test]
async fn rejected_candidates_are_replaced_as_a_set_and_expiry_limits_reuse() {
    let _guard = SELECTION.lock().await;
    let request = |refresh: bool| json!({"url":PAGE, "route":"direct", "refresh":refresh});
    let data = |suffix: &str| json!({"is_live":false, "formats":[
        {"id":"v","type":"video","protocol":"http","url":format!("https://1.1.1.1/v/{suffix}"),"headers":{}},
        {"id":"a","type":"audio","protocol":"http","url":format!("https://1.1.1.1/a/{suffix}"),"headers":{}}
    ]});
    let (s, task) = peer(vec![
        ("info", Value::Null, info(ID)), ("extract", request(false), data("old")),
        ("info", Value::Null, info(ID)), ("extract", request(true), data("new")),
    ]).await;
    let prefs = Default::default();
    let first = resolve_media(s.clone(), PAGE, &prefs).await.unwrap();
    assert!(first.streams.iter().all(|t| t.url.ends_with("old")));
    super::cache::extract(&s, PAGE, &prefs, false, true).await.unwrap();
    task.await.unwrap();
    let next = resolve_media(s, PAGE, &prefs).await.unwrap();
    assert!(next.streams.iter().all(|t| t.url.ends_with("new")));
    let mut expiring = data("short");
    expiring["formats"][1]["expires_at"] = json!(chrono::Utc::now().timestamp() + 15);
    let media: super::selection::Media = serde_json::from_value(expiring).unwrap();
    assert!(media.cache_lifetime().is_none());
}

#[tokio::test]
async fn a_rejected_audio_url_cannot_silently_turn_a_sound_video_into_a_silent_one() {
    let mut media: super::selection::Media = serde_json::from_value(json!({"is_live":false, "formats":[
        {"id":"v","type":"video","protocol":"http","url":"https://1.1.1.1/video","headers":{}},
        {"id":"a","type":"audio","protocol":"http","url":"http://localhost/audio","headers":{}}
    ]})).unwrap();
    assert_eq!(media.validate().await.unwrap_err(), "resolver:format_unavailable");
}

#[tokio::test]
async fn a_youtube_denial_retries_once_and_reopening_has_its_own_retry() {
    let _guard = SELECTION.lock().await;
    let page = "https://youtu.be/abcdefghijk";
    let request = |refresh| json!({"url":page, "route":"direct", "refresh":refresh});
    let data = |suffix: &str| json!({"is_live":false,"formats":[
        {"id":"v","type":"video","protocol":"http","url":format!("https://1.1.1.1/v/{suffix}"),"headers":{}},
        {"id":"a","type":"audio","protocol":"http","url":format!("https://1.1.1.1/a/{suffix}"),"headers":{}}
    ]});
    let (server, task) = peer_with_cache(vec![
        ("info", Value::Null, info(ID)), ("extract", request(false), data("original")),
        ("info", Value::Null, info(ID)), ("extract", request(true), data("refreshed")),
        ("info", Value::Null, info(ID)), ("extract", request(true), data("reopened")),
    ], "miss").await;
    let prefs = Default::default();
    let first = resolve_media(server.clone(), page, &prefs).await.unwrap();
    let late = resolve_media(server.clone(), page, &prefs).await.unwrap();
    let retry = first.retry.as_ref().unwrap();
    assert!(!retry.was_denied() && !retry.retried());
    let watch = retry.youtube_attempt().unwrap();
    track(&first, 1).final_status(403);
    assert_eq!(watch.denial_status(), Some(403));
    assert!(retry.was_denied() && !retry.retried());

    let next = super::selection::resolve_local(&server, page, &prefs, true).await.unwrap();
    assert!(next.streams.iter().all(|t| t.url.ends_with("/refreshed")));
    track(&late, 0).final_status(403);
    let hit = resolve_media(server.clone(), page, &prefs).await.unwrap();
    assert!(hit.streams.iter().all(|t| t.url.ends_with("/refreshed")));
    track(&next, 1).final_status(403);
    track(&next, 0).final_status(410);
    let refreshed = next.retry.unwrap();
    assert!(refreshed.was_denied() && refreshed.retried());
    let reopened = resolve_media(server, page, &prefs).await.unwrap();
    assert!(reopened.streams.iter().all(|t| t.url.ends_with("/reopened")));
    track(&reopened, 0).response(Some(206), "1.1.1.1", Some(0), "initial", std::time::Duration::ZERO, 0);
    track(&reopened, 0).final_status(410);
    let retry = reopened.retry.unwrap();
    assert!(retry.was_denied() && !retry.retried());
    task.await.unwrap();
}

#[tokio::test]
async fn cached_legacy_and_live_media_retain_one_refresh() {
    let _guard = SELECTION.lock().await;
    for (cache, live, client_hit) in [
        ("hit", false, false), ("", false, false), ("miss", true, false),
        ("miss", false, true), ("merged", false, false),
    ] {
        let page = "https://youtu.be/abcdefghijk";
        let data = json!({"is_live":live, "formats":[
            {"id":"av","type":"combined","protocol":"http","url":"https://1.1.1.1/movie","headers":{}}
        ]});
        let (server, task) = peer_with_cache(vec![
            ("info", Value::Null, info(ID)),
            ("extract", json!({"url":page, "route":"direct", "refresh":false}), data),
        ], cache).await;
        let mut media = resolve_media(server.clone(), page, &Default::default()).await.unwrap();
        if client_hit { media = resolve_media(server, page, &Default::default()).await.unwrap(); }
        assert!(media.preview.is_none());
        track(&media, 0).final_status(403);
        let retry = media.retry.unwrap();
        assert_eq!(retry.youtube_attempt().is_some(), !live);
        assert!(retry.was_denied() && !retry.retried(), "{cache} live={live} client={client_hit}");
        task.await.unwrap();
    }
}

#[tokio::test]
async fn a_late_denial_marks_only_its_page_and_survives_a_failed_refresh() {
    let _guard = SELECTION.lock().await;
    let other = "https://1.1.1.1/other";
    let request = |page: &str, refresh| json!({"url":page, "route":"direct", "refresh":refresh});
    let data = json!({"is_live":false,"formats":[
        {"id":"av","type":"combined","protocol":"http","url":"https://1.1.1.1/movie","headers":{}}
    ]});
    let (server, task) = peer(vec![
        ("info", Value::Null, info(ID)), ("extract", request(PAGE, false), data.clone()),
        ("info", Value::Null, info(ID)), ("extract", request(other, false), data.clone()),
        ("info", Value::Null, info(ID)), ("extract", request(PAGE, true), Value::Null),
        ("info", Value::Null, info(ID)), ("extract", request(PAGE, true), data),
    ]).await;
    let prefs = Default::default();
    let first = resolve_media(server.clone(), PAGE, &prefs).await.unwrap();
    resolve_media(server.clone(), other, &prefs).await.unwrap();
    track(&first, 0).final_status(401);
    let retry = first.retry.unwrap();
    assert!(retry.was_denied() && !retry.retried());
    // The other page still hits the client cache. The next network request must be for PAGE.
    resolve_media(server.clone(), other, &prefs).await.unwrap();
    assert!(resolve_media(server.clone(), PAGE, &prefs).await.is_err());
    resolve_media(server.clone(), PAGE, &prefs).await.unwrap();
    task.await.unwrap();
    resolve_media(server, PAGE, &prefs).await.unwrap();
}

#[tokio::test]
async fn a_replaced_batch_and_a_cleared_batch_cannot_reject_new_media() {
    let _guard = SELECTION.lock().await;
    let request = |refresh| json!({"url":PAGE, "route":"direct", "refresh":refresh});
    let data = json!({"is_live":false,"formats":[
        {"id":"av","type":"combined","protocol":"http","url":"https://1.1.1.1/movie","headers":{}}
    ]});
    let (server, task) = peer(vec![
        ("info", Value::Null, info(ID)), ("extract", request(false), data.clone()),
        ("info", Value::Null, info(ID)), ("extract", request(true), data.clone()),
        ("info", Value::Null, info(ID)), ("extract", request(false), data),
    ]).await;
    let prefs = Default::default();
    let old = resolve_media(server.clone(), PAGE, &prefs).await.unwrap();
    let new = super::selection::resolve_local(&server, PAGE, &prefs, true).await.unwrap();
    track(&old, 0).final_status(403);
    resolve_media(server.clone(), PAGE, &prefs).await.unwrap();
    super::cache::clear();
    track(&new, 0).final_status(403);
    resolve_media(server, PAGE, &prefs).await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn resolve_only_keeps_bypassing_cache_until_the_streams_are_playable() {
    let _guard = SELECTION.lock().await;
    let mut old = info(ID);
    old["capabilities"]["extract"] = json!(false);
    let request = |refresh| json!({"url":PAGE,"route":"direct","refresh":refresh,
        "max_height":1080,"preferred_video_codec":"auto"});
    let movie = json!({"is_live":false,"streams":[
        {"id":"av","type":"combined","protocol":"http","url":"https://1.1.1.1/av","headers":{}}
    ]});
    let empty = json!({"is_live":false,"streams":[]});
    let reversed = json!({"is_live":false,"streams":[
        {"id":"a","type":"audio","protocol":"http","url":"https://1.1.1.1/audio","headers":{}},
        {"id":"v","type":"video","protocol":"http","url":"https://1.1.1.1/video","headers":{}}
    ]});
    let (server, task) = peer(vec![
        ("info", Value::Null, old.clone()), ("resolve", request(false), movie.clone()),
        ("info", Value::Null, old.clone()), ("resolve", request(true), empty),
        ("info", Value::Null, old.clone()), ("resolve", request(true), reversed),
        ("info", Value::Null, old.clone()), ("resolve", request(true), movie.clone()),
        ("info", Value::Null, old), ("resolve", request(false), movie),
    ]).await;
    let prefs = Default::default();
    let first = resolve_media(server.clone(), PAGE, &prefs).await.unwrap();
    track(&first, 0).final_status(403);
    let refresh = super::selection::resolve_local(&server, PAGE, &prefs, true).await;
    assert_eq!(refresh.err().as_deref(), Some("resolver:format_unavailable"));
    let reopened = resolve_media(server.clone(), PAGE, &prefs).await;
    assert_eq!(reopened.err().as_deref(), Some("resolver:format_unavailable"));
    resolve_media(server.clone(), PAGE, &prefs).await.unwrap();
    resolve_media(server, PAGE, &prefs).await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn diagnostic_width_cannot_break_format_selection() {
    let _guard = SELECTION.lock().await;
    let movie = json!({"is_live":false,"formats":[
        {"id":"av","type":"combined","protocol":"http","url":"https://1.1.1.1/av","headers":{},"height":1080,"width":"1920"},
        {"id":"low","type":"combined","protocol":"http","url":"https://1.1.1.1/low","headers":{},"height":360,"width":{}}
    ]});
    let (server, task) = peer(vec![
        ("info", Value::Null, info(ID)),
        ("extract", json!({"url":PAGE,"route":"direct","refresh":false}), movie),
    ]).await;
    let media = resolve_media(server, PAGE, &Default::default()).await.unwrap();
    assert_eq!(media.streams[0].url, "https://1.1.1.1/av");
    task.await.unwrap();
}

#[tokio::test]
async fn cast_discards_a_link_denied_during_extraction_without_retrying() {
    let _guard = SELECTION.lock().await;
    let request = |refresh| json!({"url":PAGE,"route":"direct","refresh":refresh});
    // The short lifetime forces another extraction while the original track is still open.
    let data = json!({"is_live":false,"formats":[
        {"id":"av","type":"combined","protocol":"http","url":"https://1.1.1.1/denied",
            "headers":{},"expires_at":chrono::Utc::now().timestamp() + 25}
    ]});
    let fresh = json!({"is_live":false,"formats":[
        {"id":"av","type":"combined","protocol":"http","url":"https://1.1.1.1/fresh","headers":{}}
    ]});
    let (selected, during_fetch) = std::sync::mpsc::channel::<Arc<Track>>();
    let (server, task) = peer_with_hook(vec![
        ("info", Value::Null, info(ID)), ("extract", request(false), data.clone()),
        ("info", Value::Null, info(ID)), ("extract", request(false), data),
        ("info", Value::Null, info(ID)), ("extract", request(true), fresh),
    ], "hit", move |path| {
        if path == "extract" {
            if let Ok(track) = during_fetch.try_recv() { track.final_status(403); }
        }
    }).await;
    let prefs = Default::default();
    let first = resolve_media(server.clone(), PAGE, &prefs).await.unwrap();
    selected.send(track(&first, 0).clone()).unwrap();
    let cast = resolve_cast(server.clone(), PAGE, &prefs).await;
    assert_eq!(cast.err().as_deref(), Some("resolver:format_unavailable"));
    assert!(first.retry.unwrap().was_denied());
    let reopened = resolve_media(server, PAGE, &prefs).await.unwrap();
    assert_eq!(reopened.streams[0].url, "https://1.1.1.1/fresh");
    task.await.unwrap();
}
