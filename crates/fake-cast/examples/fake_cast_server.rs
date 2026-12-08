//! A fake Cast receiver as a program, for a manual run (for example the Windows sandbox tests):
//! `fake_cast_server [address [seconds]]`, default `127.0.0.1:18009` and 3 s. It answers one client: the
//! handshake, `PLAYING` for each `LOAD`, and `IDLE FINISHED` `seconds` later. After each `LOAD` it fetches the URL
//! once and prints the HTTP status and the size. It ends at `STOP`, at a closed connection, or after `seconds`
//! plus 2 minutes.

use std::io;
use std::time::Duration;

use castv2::{NS_HEARTBEAT, NS_MEDIA};
use fake_cast::{FakeCast, TRANSPORT_ID, media_status};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// `GET` of an `http://host:port/path` URL: the status line and the number of body bytes.
/// Only a URL on this computer: the fake never fetches from another host.
async fn fetch(url: &str) -> io::Result<(String, usize)> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| io::Error::other("not http"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let name = host.rsplit_once(':').map_or(host, |(n, _)| n);
    if name != "127.0.0.1" && name != "localhost" {
        return Err(io::Error::other(format!("not a local URL: {host}")));
    }
    let mut s = tokio::net::TcpStream::connect(host).await?;
    s.write_all(format!("GET /{path} HTTP/1.0\r\nHost: {host}\r\n\r\n").as_bytes())
        .await?;
    let mut all = Vec::new();
    s.read_to_end(&mut all).await?;
    let text = String::from_utf8_lossy(&all);
    let status = text.lines().next().unwrap_or_default().to_owned();
    let body = text.find("\r\n\r\n").map_or(0, |i| all.len() - i - 4);
    Ok((status, body))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:18009".into());
    let seconds: u64 = match std::env::args().nth(2) {
        Some(s) => s
            .parse()
            .map_err(|_| io::Error::other("seconds: not a number"))?,
        None => 3,
    };
    let fake = FakeCast::start_on(&addr).await?;
    println!("listening on {}", fake.addr()?);
    let run = async {
        let mut peer = fake.accept().await?;
        peer.handshake().await?;
        println!("handshake ok");
        let mut session = 0;
        // The time of IDLE FINISHED for the item that plays. Until then the server reads on: `recv_any` answers
        // each PING, or a long item loses the device after 15 s. While an item plays, 5 s without a message is
        // no error.
        // ponytail: the time limit can cut a frame in the middle; the sender sends whole frames, so a cut is rare.
        let mut end: Option<tokio::time::Instant> = None;
        loop {
            let next = match end {
                Some(t) => tokio::time::timeout_at(t, peer.recv_any()).await,
                None => Ok(peer.recv().await),
            };
            let m = match next {
                Ok(Ok(m)) if m.namespace == NS_HEARTBEAT => continue,
                Ok(Ok(m)) => m,
                Ok(Err(e)) if end.is_some() && e.kind() == io::ErrorKind::TimedOut => continue,
                Ok(Err(e)) => {
                    println!("connection closed: {e}");
                    return Ok(());
                }
                Err(_) => {
                    end = None;
                    let done = media_status(session, "IDLE", Some("FINISHED"));
                    peer.send(NS_MEDIA, TRANSPORT_ID, "*", done).await?;
                    println!("  sent IDLE FINISHED");
                    continue;
                }
            };
            println!("got {}", m.kind());
            match m.kind() {
                "LOAD" => {
                    session += 1;
                    let url = m.payload["media"]["contentId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    println!("  contentType {}", m.payload["media"]["contentType"]);
                    match fetch(&url).await {
                        Ok((status, n)) => println!("  fetch: {status}, {n} bytes"),
                        Err(e) => println!("  fetch failed: {e}"),
                    }
                    peer.reply(&m, media_status(session, "PLAYING", None))
                        .await?;
                    end = Some(tokio::time::Instant::now() + Duration::from_secs(seconds));
                }
                "GET_STATUS" => {
                    peer.reply(&m, media_status(session, "PLAYING", None))
                        .await?;
                }
                "STOP" => return Ok::<_, io::Error>(()),
                _ => {}
            }
        }
    };
    match tokio::time::timeout(Duration::from_secs(120 + seconds), run).await {
        Ok(r) => r,
        Err(_) => {
            println!("time limit");
            Ok(())
        }
    }
}
