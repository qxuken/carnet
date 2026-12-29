//! Drive a real sync socket until the reply the test needs. A session can
//! be idle while a file request, a pairing code or a remote edit is in flight.

use std::time::Duration;

use carnet_sync::crypto::OsRandom;
use carnet_sync::session::{Docs, Event, Session, Transfer};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

pub async fn until<S, D>(
    ws: &mut WebSocketStream<S>,
    session: &mut Session,
    docs: &mut D,
    mut done: impl FnMut(&mut Session, &D, &[Event]) -> bool,
) -> Vec<Event>
where
    S: AsyncRead + AsyncWrite + Unpin,
    D: Docs,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut events = Vec::new();
        loop {
            for out in session.take_out() {
                ws.send(Message::Binary(out.into())).await.unwrap();
            }
            events.extend(session.take_events());
            if done(session, docs, &events) {
                return events;
            }
            match ws.next().await {
                Some(Ok(Message::Binary(b))) => session.receive(&b, docs, &mut OsRandom),
                Some(Ok(Message::Close(_))) | None => panic!("sync socket closed before the expected reply"),
                Some(Err(e)) => panic!("sync socket failed: {e}"),
                Some(Ok(_)) => {}
            }
        }
    })
    .await
    .expect("timed out waiting for the sync reply")
}

/// A download link queues a transfer without emitting a session event.
pub async fn transfers<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    session: &mut Session,
    docs: &mut impl Docs,
) -> Vec<Transfer> {
    let mut transfers = Vec::new();
    until(ws, session, docs, |s, _, _| {
        transfers = s.take_transfers();
        !transfers.is_empty()
    }).await;
    transfers
}
