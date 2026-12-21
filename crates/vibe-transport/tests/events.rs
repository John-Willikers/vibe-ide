//! `Client` against a scripted fake daemon on an in-memory duplex stream.

use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio_util::codec::Framed;
use vibe_proto::{Envelope, Frame, FrameCodec, GLOBAL_CHANNEL, Message, ServerMsg};
use vibe_transport::{Client, ClientEvent, TransportError};

const T: Duration = Duration::from_secs(5);

fn pty(offset: u64) -> Frame {
    Frame::PtyData {
        channel: 1,
        offset,
        bytes: Bytes::from_static(b"x"),
    }
}

fn unsolicited(msg: ServerMsg) -> Frame {
    Frame::Control(Envelope {
        channel: GLOBAL_CHANNEL,
        req_id: None,
        msg: Message::Server(msg),
    })
}

#[tokio::test]
async fn control_events_overtake_buffered_pty_and_disconnect_comes_last() {
    let (a, b) = tokio::io::duplex(1 << 20);
    let client = Client::new(a);
    let mut events = client.events().unwrap();
    assert!(client.events().is_none(), "taken once");

    let mut server = Framed::new(b, FrameCodec::new());
    for i in 0..10 {
        server.feed(pty(i)).await.unwrap();
    }
    server.feed(unsolicited(ServerMsg::Pong)).await.unwrap();
    server.flush().await.unwrap();
    // Let the reader buffer everything before we look.
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(server);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let first = tokio::time::timeout(T, events.recv()).await.unwrap();
    assert_eq!(first, Some(ClientEvent::Server(ServerMsg::Pong)));
    for i in 0..10 {
        match tokio::time::timeout(T, events.recv()).await.unwrap() {
            Some(ClientEvent::Pty { offset, .. }) => assert_eq!(offset, i),
            other => panic!("expected pty {i}, got {other:?}"),
        }
    }
    assert_eq!(
        tokio::time::timeout(T, events.recv()).await.unwrap(),
        Some(ClientEvent::Disconnected)
    );
    assert_eq!(events.recv().await, None);
    assert!(!client.is_connected());
}

#[tokio::test]
async fn pending_request_fails_on_disconnect_even_if_events_are_never_read() {
    let (a, b) = tokio::io::duplex(1 << 20);
    let client = Client::new(a);
    let mut server = Framed::new(b, FrameCodec::new());
    let req = tokio::spawn({
        let c = client.clone();
        async move { c.request(vibe_proto::ClientMsg::Ping).await }
    });
    // Receive the request, send an unsolicited event, then hang up.
    let got = tokio::time::timeout(T, server.next()).await.unwrap();
    assert!(matches!(got, Some(Ok(Frame::Control(_)))));
    server.send(unsolicited(ServerMsg::Ok)).await.unwrap();
    drop(server);
    let r = tokio::time::timeout(T, req).await.unwrap().unwrap();
    assert!(matches!(r, Err(TransportError::Disconnected)), "{r:?}");
    let mut events = client.events().unwrap();
    assert_eq!(events.try_recv(), Some(ClientEvent::Server(ServerMsg::Ok)));
    assert_eq!(
        tokio::time::timeout(T, events.recv()).await.unwrap(),
        Some(ClientEvent::Disconnected)
    );
    assert_eq!(events.try_recv(), None);
}
