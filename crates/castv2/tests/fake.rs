//! The `castv2` rules of ARCHITECTURE.md 3.4, each one against a script of the fake receiver.

use std::time::Duration;

use castv2::frame;
use castv2::{
    CastError, Client, Config, Event, IdleReason, Media, NS_HEARTBEAT, NS_MEDIA, PlayerState,
    TextTrack,
};
use fake_cast::{FakeCast, Peer, SESSION_ID, TRANSPORT_ID, media_status, receiver_status};
use serde_json::json;
use tokio::sync::mpsc::Receiver;
use tokio::time::timeout;

type R = Result<(), Box<dyn std::error::Error>>;

/// Fast PING, and a `lost_after` long enough for a loaded machine.
fn fast() -> Config {
    Config {
        ping_interval: Duration::from_millis(100),
        lost_after: Duration::from_secs(5),
        request_timeout: Duration::from_secs(2),
    }
}

/// Connects a client and runs the normal handshake on the fake.
async fn session(
    cfg: Config,
) -> Result<(FakeCast, Peer, Client, Receiver<Event>), Box<dyn std::error::Error>> {
    let fake = FakeCast::start().await?;
    let addr = fake.addr()?;
    let client = tokio::spawn(async move {
        let (c, ev) = castv2::connect(addr, cfg).await?;
        c.launch().await?;
        Ok::<_, CastError>((c, ev))
    });
    let mut peer = fake.accept().await?;
    peer.handshake().await?;
    let (c, ev) = client.await??;
    Ok((fake, peer, c, ev))
}

async fn next(ev: &mut Receiver<Event>) -> Option<Event> {
    timeout(Duration::from_secs(3), ev.recv())
        .await
        .ok()
        .flatten()
}

fn video() -> Media {
    Media {
        url: "http://127.0.0.1:1/v".into(),
        content_type: "video/mp4".into(),
        ..Default::default()
    }
}

/// REQ-CST-001
#[tokio::test]
async fn normal_play() -> R {
    let (_f, mut peer, c, mut ev) = session(fast()).await?;
    let load = tokio::spawn({
        let c = c.clone();
        async move { c.load(&video()).await }
    });
    let m = peer.expect("LOAD").await?;
    assert_eq!(
        (m.namespace.as_str(), m.destination.as_str()),
        (NS_MEDIA, TRANSPORT_ID)
    );
    assert_eq!(m.payload["sessionId"], SESSION_ID);
    assert_eq!(m.payload["media"]["contentId"], "http://127.0.0.1:1/v");
    peer.reply(&m, media_status(7, "PLAYING", None)).await?;
    load.await??;
    match next(&mut ev).await {
        Some(Event::Status(s)) => {
            assert_eq!((s.media_session_id, s.state), (7, PlayerState::Playing))
        }
        e => panic!("expected a status, got {e:?}"),
    }

    // Commands after LOAD carry the media session.
    let pause = tokio::spawn({
        let c = c.clone();
        async move { c.pause().await }
    });
    let m = peer.expect("PAUSE").await?;
    assert_eq!(m.payload["mediaSessionId"], 7);
    peer.reply(&m, media_status(7, "PAUSED", None)).await?;
    pause.await??;

    // The end of the media.
    peer.send(
        NS_MEDIA,
        TRANSPORT_ID,
        "*",
        media_status(7, "IDLE", Some("FINISHED")),
    )
    .await?;
    assert!(matches!(next(&mut ev).await, Some(Event::Status(_))));
    assert!(matches!(next(&mut ev).await, Some(Event::Status(_))));
    assert!(matches!(
        next(&mut ev).await,
        Some(Event::Ended {
            media_session_id: 7,
            reason: IdleReason::Finished
        })
    ));
    // With no media, PLAY is refused without a message to the device.
    assert!(matches!(c.play().await, Err(CastError::NoMedia)));

    c.close().await;
    assert_eq!(peer.expect("CLOSE").await?.destination, TRANSPORT_ID);
    assert_eq!(peer.expect("CLOSE").await?.destination, "receiver-0");
    Ok(())
}

/// REQ-CST-004
#[tokio::test]
async fn load_failed_names_the_reason() -> R {
    let (_f, mut peer, c, _ev) = session(fast()).await?;
    let load = tokio::spawn(async move { c.load(&video()).await });
    let m = peer.expect("LOAD").await?;
    peer.reply(
        &m,
        json!({"type": "LOAD_FAILED", "reason": "MEDIA_SRC_NOT_SUPPORTED"}),
    )
    .await?;
    let err = load.await?.err();
    assert!(
        matches!(&err, Some(CastError::LoadFailed(Some(r))) if r == "MEDIA_SRC_NOT_SUPPORTED"),
        "{err:?}"
    );
    Ok(())
}

/// REQ-CST-004
#[tokio::test]
async fn other_device_errors_are_mapped() -> R {
    let (_f, mut peer, c, _ev) = session(fast()).await?;
    for (kind, check) in [
        (
            "LOAD_CANCELLED",
            (|e: &CastError| matches!(e, CastError::LoadCancelled(_))) as fn(&CastError) -> bool,
        ),
        ("INVALID_REQUEST", |e| {
            matches!(e, CastError::InvalidRequest(_))
        }),
    ] {
        let load = tokio::spawn({
            let c = c.clone();
            async move { c.load(&video()).await }
        });
        let m = peer.expect("LOAD").await?;
        peer.reply(&m, json!({"type": kind})).await?;
        let err = load.await?.err();
        assert!(err.as_ref().is_some_and(check), "{kind}: {err:?}");
    }
    Ok(())
}

/// REQ-CST-004
#[tokio::test]
async fn launch_error_is_mapped() -> R {
    let fake = FakeCast::start().await?;
    let addr = fake.addr()?;
    let client = tokio::spawn(async move {
        let (c, _ev) = castv2::connect(addr, fast()).await?;
        c.launch().await
    });
    let mut peer = fake.accept().await?;
    peer.expect("CONNECT").await?;
    let m = peer.expect("LAUNCH").await?;
    peer.reply(&m, json!({"type": "LAUNCH_ERROR", "reason": "NOT_ALLOWED"}))
        .await?;
    let err = client.await?.err();
    assert!(
        matches!(&err, Some(CastError::LaunchError(Some(r))) if r == "NOT_ALLOWED"),
        "{err:?}"
    );
    Ok(())
}

/// REQ-CST-002: another app runs. The client launches the media receiver with no question.
#[tokio::test]
async fn busy_device_is_taken_over() -> R {
    let fake = FakeCast::start().await?;
    let addr = fake.addr()?;
    let client = tokio::spawn(async move {
        let (c, _ev) = castv2::connect(addr, fast()).await?;
        let before = c.receiver_status().await?;
        c.launch().await?;
        Ok::<_, CastError>(before)
    });
    let mut peer = fake.accept().await?;
    peer.expect("CONNECT").await?;
    let m = peer.expect("GET_STATUS").await?;
    peer.reply(&m, receiver_status(&[("233637DE", "yt", "yt-t")]))
        .await?;
    let m = peer.expect("LAUNCH").await?;
    assert_eq!(m.payload["appId"], "CC1AD845");
    peer.reply(
        &m,
        receiver_status(&[("CC1AD845", SESSION_ID, TRANSPORT_ID)]),
    )
    .await?;
    assert_eq!(peer.expect("CONNECT").await?.destination, TRANSPORT_ID);
    let before = client.await??;
    assert_eq!(before.apps[0].app_id, "233637DE");
    assert_eq!(before.volume_level, Some(0.3));
    Ok(())
}

/// REQ-CST-003: a new session ID ends the session, and the client does not launch again.
#[tokio::test]
async fn new_session_id_ends_the_session() -> R {
    let (_f, mut peer, c, mut ev) = session(fast()).await?;
    peer.push_receiver_status(&[("CC1AD845", "session-2", "transport-2")])
        .await?;
    assert!(matches!(next(&mut ev).await, Some(Event::SessionEnded)));
    assert!(matches!(c.load(&video()).await, Err(CastError::NoSession)));
    // Only heartbeats follow: no LAUNCH.
    let err = timeout(Duration::from_millis(600), peer.recv()).await;
    assert!(err.is_err(), "unexpected message: {err:?}");
    Ok(())
}

/// REQ-CST-003: the app stopped (for example with the TV remote).
#[tokio::test]
async fn stopped_app_ends_the_session() -> R {
    let (_f, mut peer, _c, mut ev) = session(fast()).await?;
    peer.push_receiver_status(&[]).await?;
    assert!(matches!(next(&mut ev).await, Some(Event::SessionEnded)));
    Ok(())
}

/// REQ-CST-005: the client sends PING and answers the device's PING.
#[tokio::test]
async fn heartbeat_both_ways() -> R {
    let (_f, mut peer, _c, _ev) = session(fast()).await?;
    peer.send(
        NS_HEARTBEAT,
        "receiver-0",
        "sender-0",
        json!({"type": "PING"}),
    )
    .await?;
    // `recv` skips heartbeats, so read every frame here. The client pings every 100 ms.
    let mut pong = false;
    for _ in 0..20 {
        let m = peer.recv_any().await?;
        pong |= m.namespace == NS_HEARTBEAT && m.kind() == "PONG";
        if pong && peer.pings > 0 {
            break;
        }
    }
    assert!(pong, "no PONG to the device's PING");
    assert!(peer.pings > 0, "the client sent no PING");
    Ok(())
}

/// REQ-CST-005: no PONG and no other frame means "lost".
#[tokio::test]
async fn no_pong_is_lost() -> R {
    let cfg = Config {
        lost_after: Duration::from_millis(400),
        ..fast()
    };
    let (_f, mut peer, _c, mut ev) = session(cfg).await?;
    peer.auto_pong = false;
    let _ = timeout(Duration::from_millis(800), peer.recv()).await;
    assert!(peer.pings >= 2, "pings: {}", peer.pings);
    assert!(matches!(next(&mut ev).await, Some(Event::Lost)));
    Ok(())
}

/// A frame in pieces is read as one frame.
#[tokio::test]
async fn short_read_waits_for_the_rest() -> R {
    let (_f, mut peer, c, _ev) = session(fast()).await?;
    let load = tokio::spawn(async move { c.load(&video()).await });
    let m = peer.expect("LOAD").await?;
    let mut p = media_status(3, "PLAYING", None);
    p["requestId"] = m.request_id().unwrap_or(0).into();
    let bytes = frame::encode(&frame::text(
        TRANSPORT_ID,
        "sender-0",
        NS_MEDIA,
        p.to_string(),
    ));
    let (a, b) = bytes.split_at(2);
    let (b, d) = b.split_at(b.len() / 2);
    for part in [a, b, d] {
        peer.write_raw(part).await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    load.await??;
    Ok(())
}

/// A malformed frame and an unknown message are skipped. The connection stays open.
#[tokio::test]
async fn malformed_and_unknown_are_skipped() -> R {
    let (_f, mut peer, c, mut ev) = session(fast()).await?;
    peer.write_raw(&[0, 0, 0, 3, 0xff, 0xff, 0xff]).await?;
    peer.send(NS_MEDIA, TRANSPORT_ID, "*", json!("not an object"))
        .await?;
    peer.send(
        "urn:x-cast:com.example",
        TRANSPORT_ID,
        "*",
        json!({"type": "HELLO"}),
    )
    .await?;
    peer.send(
        NS_MEDIA,
        TRANSPORT_ID,
        "*",
        json!({"type": "MEDIA_STATUS", "status": [{"playerState": "??"}]}),
    )
    .await?;
    let load = tokio::spawn(async move { c.load(&video()).await });
    let m = peer.expect("LOAD").await?;
    peer.reply(&m, media_status(4, "BUFFERING", None)).await?;
    load.await??;
    match next(&mut ev).await {
        Some(Event::Status(s)) => assert_eq!(s.state, PlayerState::Buffering),
        e => panic!("expected a status, got {e:?}"),
    }
    Ok(())
}

/// A frame over 64 KiB closes the connection.
#[tokio::test]
async fn oversized_frame_closes() -> R {
    let (_f, mut peer, c, mut ev) = session(fast()).await?;
    let len = (frame::MAX_FRAME as u32 + 1).to_be_bytes();
    peer.write_raw(&len).await?;
    assert!(matches!(next(&mut ev).await, Some(Event::Lost)));
    assert!(matches!(c.play().await, Err(CastError::Closed)));
    Ok(())
}

/// REQ-CST-007 and REQ-MED-021 on the wire: LOAD has no volume and carries the WebVTT track.
#[tokio::test]
async fn load_on_the_wire() -> R {
    let (_f, mut peer, c, _ev) = session(fast()).await?;
    let media = Media {
        text_tracks: vec![TextTrack {
            id: 2,
            url: "http://127.0.0.1:1/s.vtt".into(),
            language: Some("zh-TW".into()),
            name: Some("中文".into()),
        }],
        active_track: Some(2),
        ..video()
    };
    let load = tokio::spawn(async move { c.load(&media).await });
    let m = peer.expect("LOAD").await?;
    assert!(!m.payload.to_string().contains("volume"), "{}", m.payload);
    let t = &m.payload["media"]["tracks"][0];
    assert_eq!(
        (t["trackId"].clone(), t["trackContentType"].clone()),
        (json!(2), json!("text/vtt"))
    );
    assert_eq!(t["trackContentId"], "http://127.0.0.1:1/s.vtt");
    assert_eq!(m.payload["activeTrackIds"], json!([2]));
    peer.reply(&m, media_status(1, "PLAYING", None)).await?;
    load.await??;
    Ok(())
}

/// REQ-DSC-002: a Cast group listens on a port other than 8009. The client uses the port it is given.
#[tokio::test]
async fn cast_group_port() -> R {
    let mut fake = None;
    for port in 32100..32200 {
        if let Ok(f) = FakeCast::start_on(&format!("127.0.0.1:{port}")).await {
            fake = Some(f);
            break;
        }
    }
    let fake = fake.ok_or("no free port in 32100..32200")?;
    let addr = fake.addr()?;
    let client = tokio::spawn(async move { castv2::connect(addr, fast()).await.map(drop) });
    let mut peer = fake.accept().await?;
    peer.expect("CONNECT").await?;
    client.await??;
    Ok(())
}

/// REQ-CST-005: a device that stops reading. The client's writes time out and the client sends `Lost`.
/// The time to fill the send buffer depends on the load of the computer. Thus the test has no limit for it:
/// `lost_after` is longer than the wait, so that only the write timeout can give `Lost`.
#[tokio::test]
async fn device_that_does_not_read_is_lost() -> R {
    let wait = Duration::from_secs(60);
    let cfg = Config {
        request_timeout: Duration::from_millis(500),
        lost_after: 2 * wait,
        ..fast()
    };
    let (_f, mut peer, _c, mut ev) = session(cfg).await?;
    // The fake never reads again. Each PING makes the client write a PONG, so its send buffer fills.
    let flood = tokio::spawn(async move {
        loop {
            let ping = json!({"type": "PING"});
            if peer
                .send(NS_HEARTBEAT, "receiver-0", "sender-0", ping)
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let got = timeout(wait, ev.recv()).await;
    flood.abort();
    assert!(matches!(got, Ok(Some(Event::Lost))), "{got:?}");
    Ok(())
}

/// One MEDIA_STATUS with 200 entries, and nobody reads the events. The client still answers requests.
#[tokio::test]
async fn many_status_entries_do_not_block() -> R {
    let (_f, mut peer, c, _ev) = session(fast()).await?;
    let entry = media_status(1, "PLAYING", None)["status"][0].clone();
    let many = json!({"type": "MEDIA_STATUS", "status": vec![entry; 200]});
    peer.send(NS_MEDIA, TRANSPORT_ID, "*", many).await?;
    let status = tokio::spawn(async move { c.receiver_status().await });
    let m = peer.expect("GET_STATUS").await?;
    peer.reply(
        &m,
        receiver_status(&[("CC1AD845", SESSION_ID, TRANSPORT_ID)]),
    )
    .await?;
    status.await??;
    Ok(())
}

/// REQ-CST-004: a LOAD_FAILED that comes after the request timed out still reaches the session.
#[tokio::test]
async fn late_device_error_is_an_event() -> R {
    // A slow PING, so that the PING tick does not clean the timed-out request first.
    let cfg = Config {
        ping_interval: Duration::from_secs(30),
        request_timeout: Duration::from_millis(300),
        ..fast()
    };
    let wait = cfg.request_timeout + Duration::from_millis(100);
    let (_f, mut peer, c, mut ev) = session(cfg).await?;
    // Keep `c`: the task closes the connection when the last handle drops.
    let load = tokio::spawn({
        let c = c.clone();
        async move { c.load(&video()).await }
    });
    let m = peer.expect("LOAD").await?;
    tokio::time::sleep(wait).await;
    assert!(matches!(load.await?, Err(CastError::Timeout)));
    peer.reply(&m, json!({"type": "LOAD_FAILED", "reason": "LATE"}))
        .await?;
    let got = next(&mut ev).await;
    assert!(
        matches!(&got, Some(Event::Error(CastError::LoadFailed(Some(r)))) if r == "LATE"),
        "{got:?}"
    );
    Ok(())
}

/// Trust boundary B4: device text loses control and format characters and is cut to 256 characters.
#[tokio::test]
async fn device_text_is_cleaned() -> R {
    let (_f, mut peer, c, _ev) = session(fast()).await?;
    let long = format!("A\u{202e}B\n\u{200b}C{}", "x".repeat(1000));
    let replies = [
        json!({"type": "LOAD_FAILED", "reason": long}),
        json!({"type": "LOAD_FAILED", "detailedErrorCode": "\u{1b}[31m"}),
        json!({"type": "LOAD_FAILED", "detailedErrorCode": 104}),
    ];
    let mut reasons = Vec::new();
    for reply in replies {
        let load = tokio::spawn({
            let c = c.clone();
            async move { c.load(&video()).await }
        });
        let m = peer.expect("LOAD").await?;
        peer.reply(&m, reply).await?;
        match load.await? {
            Err(CastError::LoadFailed(r)) => reasons.push(r),
            r => panic!("expected LoadFailed, got {r:?}"),
        }
    }
    let first = reasons[0].clone().unwrap_or_default();
    assert_eq!(first.chars().count(), 256);
    assert!(first.starts_with("ABCxxx"), "{first:?}");
    assert_eq!(reasons[1], None);
    assert_eq!(reasons[2].as_deref(), Some("detailed error code 104"));

    let status = tokio::spawn(async move { c.receiver_status().await });
    let m = peer.expect("GET_STATUS").await?;
    let app = json!({"appId": "CC1AD845", "sessionId": SESSION_ID, "transportId": TRANSPORT_ID,
        "displayName": "Default\u{1b}[2J Media\u{202e} Receiver"});
    peer.reply(
        &m,
        json!({"type": "RECEIVER_STATUS", "status": {"applications": [app]}}),
    )
    .await?;
    assert_eq!(
        status.await??.apps[0].display_name,
        "Default[2J Media Receiver"
    );
    Ok(())
}

/// A LAUNCH answer with an empty sessionId or transportId is a launch error.
#[tokio::test]
async fn launch_with_empty_ids_fails() -> R {
    for (sid, tid) in [("", TRANSPORT_ID), (SESSION_ID, "")] {
        let fake = FakeCast::start().await?;
        let addr = fake.addr()?;
        let client = tokio::spawn(async move {
            let (c, _ev) = castv2::connect(addr, fast()).await?;
            c.launch().await
        });
        let mut peer = fake.accept().await?;
        peer.expect("CONNECT").await?;
        let m = peer.expect("LAUNCH").await?;
        peer.reply(&m, receiver_status(&[("CC1AD845", sid, tid)]))
            .await?;
        let r = client.await?;
        assert!(
            matches!(r, Err(CastError::LaunchError(_))),
            "{sid:?} {tid:?}: {r:?}"
        );
    }
    Ok(())
}

/// `Ended` comes only for IDLE from the joined transport, and names the media session.
#[tokio::test]
async fn ended_only_for_idle_on_our_transport() -> R {
    let (_f, mut peer, _c, mut ev) = session(fast()).await?;
    let odd = media_status(9, "PLAYING", Some("FINISHED"));
    peer.send(NS_MEDIA, TRANSPORT_ID, "*", odd).await?;
    let other = media_status(9, "IDLE", Some("FINISHED"));
    peer.send(NS_MEDIA, "transport-other", "*", other).await?;
    let ours = media_status(9, "IDLE", Some("FINISHED"));
    peer.send(NS_MEDIA, TRANSPORT_ID, "*", ours).await?;
    let mut got = Vec::new();
    while let Ok(Some(e)) = timeout(Duration::from_millis(500), ev.recv()).await {
        got.push(e);
    }
    let kinds: Vec<String> = got.iter().map(|e| format!("{e:?}")).collect();
    assert_eq!(got.len(), 3, "{kinds:?}");
    assert!(matches!(&got[0], Event::Status(s) if s.state == PlayerState::Playing));
    assert!(matches!(&got[1], Event::Status(s) if s.state == PlayerState::Idle));
    assert!(
        matches!(
            got[2],
            Event::Ended {
                media_session_id: 9,
                reason: IdleReason::Finished
            }
        ),
        "{kinds:?}"
    );
    Ok(())
}

/// After a new launch, the device can use a media session ID again. An IDLE without a reason with that ID, before the
/// new media started, does not end the new media.
#[tokio::test]
async fn a_new_launch_forgets_the_started_media() -> R {
    let (_f, mut peer, c, mut ev) = session(fast()).await?;
    peer.send(
        NS_MEDIA,
        TRANSPORT_ID,
        "*",
        media_status(7, "PLAYING", None),
    )
    .await?;
    assert!(matches!(next(&mut ev).await, Some(Event::Status(_))));
    let launch = tokio::spawn(async move { c.launch().await.map(|()| c) });
    peer.expect("CLOSE").await?;
    let m = peer.expect("LAUNCH").await?;
    let app = receiver_status(&[("CC1AD845", SESSION_ID, TRANSPORT_ID)]);
    peer.reply(&m, app).await?;
    let _c = launch.await??;
    peer.expect("CONNECT").await?;
    for state in ["IDLE", "PLAYING"] {
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", media_status(7, state, None))
            .await?;
        let e = next(&mut ev).await;
        assert!(matches!(e, Some(Event::Status(_))), "{state}: {e:?}");
    }
    Ok(())
}

/// A media STOP needs a `mediaSessionId`. While a LOAD waits for its answer, STOP goes to the receiver with the
/// app's `sessionId` (`google-cast-protocol` 0.1.0, `namespaces::Receiver::StopSession`), also when the caller
/// stopped waiting for the LOAD (as the session does at Stop).
#[tokio::test]
async fn stop_while_loading_stops_the_app() -> R {
    let (_f, mut peer, c, mut ev) = session(fast()).await?;
    let load = tokio::spawn({
        let c = c.clone();
        async move { c.load(&video()).await }
    });
    peer.expect("LOAD").await?;
    load.abort();
    let stop = tokio::spawn({
        let c = c.clone();
        async move { c.stop().await }
    });
    let m = timeout(Duration::from_secs(3), peer.expect("STOP")).await??;
    assert_eq!(
        (m.namespace.as_str(), m.destination.as_str()),
        (castv2::NS_RECEIVER, "receiver-0")
    );
    assert_eq!(m.payload["sessionId"], SESSION_ID);
    assert!(m.payload.get("mediaSessionId").is_none(), "{m:?}");
    peer.reply(&m, receiver_status(&[])).await?;
    stop.await??;
    assert!(matches!(next(&mut ev).await, Some(Event::SessionEnded)));
    Ok(())
}

/// The next item loads while the item before still has a media session: STOP goes to the receiver too. After the
/// LOAD answer, STOP is a media STOP again.
#[tokio::test]
async fn stop_while_the_next_item_loads_stops_the_app() -> R {
    let (_f, mut peer, c, _ev) = session(fast()).await?;
    let send_load = |c: &Client| {
        let c = c.clone();
        tokio::spawn(async move { c.load(&video()).await })
    };
    let send_stop = |c: &Client| {
        let c = c.clone();
        tokio::spawn(async move { c.stop().await })
    };
    let load = send_load(&c);
    let m = peer.expect("LOAD").await?;
    peer.reply(&m, media_status(7, "PLAYING", None)).await?;
    load.await??;

    let load = send_load(&c);
    let m = peer.expect("LOAD").await?;
    let stop = send_stop(&c);
    let s = timeout(Duration::from_secs(3), peer.expect("STOP")).await??;
    assert_eq!(s.namespace, castv2::NS_RECEIVER);
    // The device answers the LOAD late. The next STOP is a media STOP.
    peer.reply(&m, media_status(8, "PLAYING", None)).await?;
    load.await??;
    peer.reply(
        &s,
        receiver_status(&[("CC1AD845", SESSION_ID, TRANSPORT_ID)]),
    )
    .await?;
    stop.await??;
    let stop = send_stop(&c);
    let s = timeout(Duration::from_secs(3), peer.expect("STOP")).await??;
    assert_eq!(
        (s.namespace.as_str(), s.payload["mediaSessionId"].as_i64()),
        (NS_MEDIA, Some(8))
    );
    peer.reply(&s, media_status(8, "IDLE", Some("CANCELLED")))
        .await?;
    // Then the app closes: a receiver STOP after the media STOP.
    timeout(Duration::from_secs(3), peer.expect_app_stop()).await??;
    stop.await??;
    Ok(())
}

/// A LOAD over 64 KiB is never sent, so it does not wait for an answer: the next STOP is a media STOP. A
/// LOAD_FAILED answer ends the wait too.
#[tokio::test]
async fn unsent_or_failed_load_does_not_wait() -> R {
    let (_f, mut peer, c, _ev) = session(fast()).await?;
    let send_load = |c: &Client, url: String| {
        let c = c.clone();
        tokio::spawn(async move { c.load(&Media { url, ..video() }).await })
    };
    let load = send_load(&c, "http://127.0.0.1:1/v".into());
    let m = peer.expect("LOAD").await?;
    peer.reply(&m, media_status(7, "PLAYING", None)).await?;
    load.await??;

    let big = send_load(&c, format!("http://127.0.0.1:1/{}", "x".repeat(70_000)));
    assert!(matches!(big.await?, Err(CastError::Protocol(_))));
    let stop = tokio::spawn({
        let c = c.clone();
        async move { c.stop().await }
    });
    let s = timeout(Duration::from_secs(3), peer.expect("STOP")).await??;
    assert_eq!(
        (s.namespace.as_str(), s.payload["mediaSessionId"].as_i64()),
        (NS_MEDIA, Some(7)),
        "after an unsent LOAD"
    );
    peer.reply(&s, media_status(7, "PAUSED", None)).await?;
    // The receiver STOP follows. This fake keeps the app, so the test can load again.
    let a = timeout(Duration::from_secs(3), peer.expect("STOP")).await??;
    assert_eq!(a.namespace, castv2::NS_RECEIVER);
    peer.reply(
        &a,
        receiver_status(&[("CC1AD845", SESSION_ID, TRANSPORT_ID)]),
    )
    .await?;
    stop.await??;

    let load = send_load(&c, "http://127.0.0.1:1/w".into());
    let m = peer.expect("LOAD").await?;
    peer.reply(&m, json!({"type": "LOAD_FAILED"})).await?;
    assert!(matches!(load.await?, Err(CastError::LoadFailed(_))));
    let stop = tokio::spawn({
        let c = c.clone();
        async move { c.stop().await }
    });
    let s = timeout(Duration::from_secs(3), peer.expect("STOP")).await??;
    assert_eq!(
        (s.namespace.as_str(), s.payload["mediaSessionId"].as_i64()),
        (NS_MEDIA, Some(7)),
        "after LOAD_FAILED"
    );
    peer.reply(&s, media_status(7, "IDLE", Some("CANCELLED")))
        .await?;
    timeout(Duration::from_secs(3), peer.expect_app_stop()).await??;
    stop.await??;
    Ok(())
}

/// A Stop from sjurygg closes the app: a media STOP, then a receiver STOP with the app's `sessionId`. When the
/// device answers the media STOP with an error, the receiver STOP is still sent. An app that the device closed
/// after the media STOP is a success.
#[tokio::test]
async fn stop_closes_the_app_after_the_media() -> R {
    let (_f, mut peer, c, mut ev) = session(fast()).await?;
    let load = tokio::spawn({
        let c = c.clone();
        async move { c.load(&video()).await }
    });
    let m = peer.expect("LOAD").await?;
    peer.reply(&m, media_status(7, "PLAYING", None)).await?;
    load.await??;
    let stop = tokio::spawn({
        let c = c.clone();
        async move { c.stop().await }
    });
    let s = timeout(Duration::from_secs(3), peer.expect("STOP")).await??;
    assert_eq!(
        (s.namespace.as_str(), s.payload["mediaSessionId"].as_i64()),
        (NS_MEDIA, Some(7))
    );
    peer.reply(
        &s,
        json!({"type": "INVALID_REQUEST", "reason": "INVALID_MEDIA_SESSION_ID"}),
    )
    .await?;
    timeout(Duration::from_secs(3), peer.expect_app_stop()).await??;
    assert!(matches!(stop.await?, Err(CastError::InvalidRequest(_))));
    loop {
        match next(&mut ev).await {
            Some(Event::SessionEnded) => break,
            Some(_) => {}
            None => return Err("no SessionEnded".into()),
        }
    }
    Ok(())
}

/// STOP before LAUNCH gives NoSession and sends nothing.
#[tokio::test]
async fn stop_with_no_app_sends_nothing() -> R {
    let fake = FakeCast::start().await?;
    let addr = fake.addr()?;
    let client = tokio::spawn(async move {
        let (c, _ev) = castv2::connect(addr, fast()).await?;
        let stop = c.stop().await;
        // A request that the fake answers: STOP, had it been sent, would come before it.
        c.receiver_status().await?;
        Ok::<_, CastError>(stop)
    });
    let mut peer = fake.accept().await?;
    peer.expect("CONNECT").await?;
    let m = peer.expect("GET_STATUS").await?;
    peer.reply(&m, receiver_status(&[])).await?;
    assert!(matches!(client.await??, Err(CastError::NoSession)));
    Ok(())
}
