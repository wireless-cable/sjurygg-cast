//! LAUNCH_STATUS gives no warning. This test has its own binary: the log subscriber of one test sees only some
//! events when other tests run in parallel threads of the same process.

use castv2::{Config, NS_RECEIVER};
use fake_cast::{FakeCast, SESSION_ID, TRANSPORT_ID, receiver_status};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tracing_subscriber::layer::{Context, SubscriberExt};

/// Counts the events at `warn` and `error`.
struct Warns(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warns {
    fn on_event(&self, e: &tracing::Event<'_>, _: Context<'_, S>) {
        if *e.metadata().level() <= tracing::Level::WARN {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// A real receiver sends LAUNCH_STATUS before the RECEIVER_STATUS that answers LAUNCH (the fake's handshake does
/// the same). The client skips it with no warning and does not resolve LAUNCH with it.
#[tokio::test]
async fn launch_status_is_quiet() -> Result<(), Box<dyn std::error::Error>> {
    let warns = Arc::new(AtomicUsize::new(0));
    let count = || warns.load(Ordering::SeqCst);
    // The current-thread runtime runs the connection task on this thread, so the subscriber sees it.
    let _log =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(Warns(warns.clone())));
    let fake = FakeCast::start().await?;
    let addr = fake.addr()?;
    let client = tokio::spawn(async move {
        let (c, _ev) = castv2::connect(addr, Config::default()).await?;
        c.launch().await?;
        Ok::<_, castv2::CastError>(c)
    });
    let mut peer = fake.accept().await?;
    peer.handshake().await?;
    let c = client.await??;
    // Barrier: the client reads frames in order, so the answer to GET_STATUS comes after every frame before it.
    let barrier = |c: &castv2::Client| {
        let c = c.clone();
        tokio::spawn(async move { c.receiver_status().await })
    };
    let b = barrier(&c);
    let m = peer.expect("GET_STATUS").await?;
    peer.reply(
        &m,
        receiver_status(&[("CC1AD845", SESSION_ID, TRANSPORT_ID)]),
    )
    .await?;
    b.await??;
    assert_eq!(count(), 0, "LAUNCH_STATUS gave a warning");
    // Control: an unknown message gives one warning, so the counter works.
    peer.send(NS_RECEIVER, "receiver-0", "*", json!({"type": "HELLO"}))
        .await?;
    let b = barrier(&c);
    let m = peer.expect("GET_STATUS").await?;
    peer.reply(
        &m,
        receiver_status(&[("CC1AD845", SESSION_ID, TRANSPORT_ID)]),
    )
    .await?;
    b.await??;
    assert_eq!(count(), 1);
    Ok(())
}
