use std::time::Duration;

use duke_link_client::status::{
    fetch_http_status, offline_status_snapshot, parse_status_json, query_direct_mc_slp,
    snapshot_from_live_payload, StatusError,
};
use duke_link_client::tunnel::ConnectionPathKind;
use shared_protocol::wire::ServerStatusSnapshot;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn parses_flat_live_status_json_with_player_names() {
    let raw = r#"{
        "online": true,
        "players_online": 2,
        "max_players": 20,
        "player_names": ["wilf54", "alice_mc"],
        "version": "26.4.1",
        "motd": "Dukes Horizon",
        "tps": 19.9,
        "horizon_rev": "fbf1ec3"
    }"#;

    let parsed = parse_status_json(raw).expect("valid flat status JSON");
    assert!(parsed.online);
    assert_eq!(parsed.players_online, 2);
    assert_eq!(parsed.max_players, 20);
    assert_eq!(parsed.player_names, vec!["wilf54", "alice_mc"]);
    assert_eq!(parsed.version, "26.4.1");
    assert_eq!(parsed.motd, "Dukes Horizon");
    assert_eq!(parsed.tps, Some(19.9));
    assert_eq!(parsed.horizon_rev.as_deref(), Some("fbf1ec3"));
}

#[test]
fn parses_minecraft_slp_json_with_sample_names() {
    let raw = r#"{
        "description": {"text": "Dukes Horizon 26.4.1"},
        "players": {
            "max": 20,
            "online": 1,
            "sample": [{"name": "wilf54", "id": "00000000-0000-0000-0000-000000000001"}]
        },
        "version": {"name": "26.4.1", "protocol": 779}
    }"#;

    let parsed = parse_status_json(raw).expect("valid SLP JSON");
    assert!(parsed.online);
    assert_eq!(parsed.players_online, 1);
    assert_eq!(parsed.max_players, 20);
    assert_eq!(parsed.player_names, vec!["wilf54"]);
    assert_eq!(parsed.version, "26.4.1");
    assert_eq!(parsed.motd, "Dukes Horizon 26.4.1");
}

#[test]
fn resolves_player_names_from_raw_json_fallback() {
    let snap = ServerStatusSnapshot {
        online: true,
        players_online: 2,
        max_players: 20,
        player_names: Vec::new(),
        motd: "Dukes Horizon".to_owned(),
        version: "26.4.1".to_owned(),
        tps: None,
        horizon_rev: Some("fbf1ec3".to_owned()),
        raw_json: Some(serde_json::json!({
            "online": true,
            "player_names": ["wilf54", "bob"]
        })),
    };

    assert_eq!(snap.resolved_player_names(), vec!["wilf54", "bob"]);
}

#[test]
fn offline_fallback_snapshot_has_zero_players_and_error() {
    let offline = offline_status_snapshot(
        "127.0.0.1:25565".to_owned(),
        "Dukes Horizon".to_owned(),
        "endpoint-id".to_owned(),
        "client-id".to_owned(),
        "Server Offline",
        Some("relay unreachable".to_owned()),
    );

    assert!(!offline.connected);
    assert!(!offline.server_online);
    assert_eq!(offline.players_online, 0);
    assert_eq!(offline.max_players, 0);
    assert!(offline.player_names.is_empty());
    assert_eq!(offline.path_kind, ConnectionPathKind::Unknown);
    assert_eq!(offline.last_error.as_deref(), Some("relay unreachable"));
}

#[test]
fn snapshot_from_live_payload_preserves_player_roster() {
    let payload = parse_status_json(
        r#"{"online":true,"players_online":3,"max_players":20,"player_names":["wilf54","sam","kai"],"version":"26.4.1"}"#,
    )
    .expect("valid payload");

    let snap = snapshot_from_live_payload(
        payload,
        "127.0.0.1:25565".to_owned(),
        "Dukes Horizon".to_owned(),
        "srv-id".to_owned(),
        "cli-id".to_owned(),
        ConnectionPathKind::Direct,
        Some(12),
    );

    assert!(snap.connected);
    assert!(snap.server_online);
    assert_eq!(snap.players_online, 3);
    assert_eq!(snap.max_players, 20);
    assert_eq!(snap.player_names, vec!["wilf54", "sam", "kai"]);
    assert_eq!(snap.rtt_ms, Some(12));
}

#[tokio::test]
async fn fetch_http_status_parses_200_and_rejects_503() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    let server = tokio::spawn(async move {
        for idx in 0..2 {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let resp = if idx == 0 {
                let body = r#"{"online":true,"players_online":1,"max_players":20,"player_names":["wilf54"],"version":"26.4.1"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let body = r#"{"online":false}"#;
                format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            sock.write_all(resp.as_bytes()).await.expect("write resp");
        }
    });

    let url = format!("http://{addr}/api/status");
    let ok = fetch_http_status(&url, Duration::from_secs(2))
        .await
        .expect("200 OK status");
    assert!(ok.online);
    assert_eq!(ok.players_online, 1);
    assert_eq!(ok.player_names, vec!["wilf54"]);

    let err = fetch_http_status(&url, Duration::from_secs(2))
        .await
        .expect_err("503 should fail");
    assert!(matches!(err, StatusError::HttpStatus(503)));

    server.await.expect("server join");
}

#[tokio::test]
async fn query_direct_mc_slp_parses_loopback_response() {
    fn pack_varint(mut v: u32, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut req = [0u8; 256];
        let _ = sock.read(&mut req).await;

        let json = r#"{"description":"Dukes Horizon","players":{"max":20,"online":2,"sample":[{"name":"wilf54","id":"1"},{"name":"duke","id":"2"}]},"version":{"name":"26.4.1","protocol":779}}"#;
        let mut body = Vec::new();
        pack_varint(0, &mut body); // packet id 0
        pack_varint(json.len() as u32, &mut body);
        body.extend_from_slice(json.as_bytes());

        let mut frame = Vec::new();
        pack_varint(body.len() as u32, &mut frame);
        frame.extend_from_slice(&body);
        sock.write_all(&frame).await.expect("write SLP frame");
    });

    let slp = query_direct_mc_slp(&addr.to_string(), Duration::from_secs(2))
        .await
        .expect("SLP query ok");
    assert!(slp.online);
    assert_eq!(slp.players_online, 2);
    assert_eq!(slp.max_players, 20);
    assert_eq!(slp.player_names, vec!["wilf54", "duke"]);
    assert_eq!(slp.version, "26.4.1");

    server.await.expect("server join");
}

#[tokio::test]
#[ignore = "hits live Omen 16 Iroh relay over network"]
async fn live_omen_relay_status_poll_returns_online() {
    use duke_link_client::settings::DEFAULT_OMEN_RELAY_TICKET;
    use duke_link_client::tunnel::{build_endpoint_addr, poll_status};
    use iroh::endpoint::presets;
    use iroh::{Endpoint, SecretKey};
    use shared_protocol::allowlist::InviteTicket;

    let t0 = std::time::Instant::now();
    let ticket = InviteTicket::decode(DEFAULT_OMEN_RELAY_TICKET).expect("valid baked ticket");
    let addr = build_endpoint_addr(&ticket).expect("valid endpoint addr");
    let ep = Endpoint::builder(presets::N0)
        .secret_key(SecretKey::generate())
        .bind()
        .await
        .expect("bind client endpoint");
    println!("bind done in {:?}", t0.elapsed());
    let _ = tokio::time::timeout(Duration::from_secs(5), ep.online()).await;
    println!("online done in {:?}", t0.elapsed());

    let (snap, path_kind, rtt_ms) = poll_status(&ep, &addr)
        .await
        .expect("live relay status/1 poll");
    println!("poll_status done in {:?}", t0.elapsed());
    ep.close().await;

    println!(
        "LIVE OMEN RELAY STATUS: online={} players={}/{} names={:?} version={} path={:?} rtt={:?}ms",
        snap.online,
        snap.players_online,
        snap.max_players,
        snap.resolved_player_names(),
        snap.version,
        path_kind,
        rtt_ms
    );
    assert!(snap.online, "expected live Omen 16 server to be online");
    assert!(snap.max_players > 0);
}
