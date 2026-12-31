/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/.
 *
 *  Copyright (C) 2023-2025  Mles developers
 */
use crate::auth::verify_auth;
use crate::types::{ChannelInfo, Delivery, MlesHeader, Session, WsEvent};
use futures_util::{SinkExt, StreamExt};
use siphasher::sip::SipHasher;
use std::collections::HashMap;
use std::collections::{VecDeque, hash_map::Entry};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::SystemTime;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Sender;
use tokio::sync::oneshot;
use tokio::time;
use tokio::time::Duration;
use tokio_stream::wrappers::ReceiverStream;
use warp::Filter;
use warp::ws::Message;

pub(crate) const ACCEPTED_PROTOCOL: &str = "mles-websocket";
pub(crate) const ACCEPTED_PROTOCOL_V3: &str = "mles-websocket-v3";

static NEXT_SESSION: AtomicU64 = AtomicU64::new(0);

/// First byte of every v3 binary frame. Frames are relayed with it intact.
const V3_FRAME_STORED: u8 = 0x00;
const V3_FRAME_EPHEMERAL: u8 = 0x01;

const WS_BUF: usize = 128;
const PING_INTERVAL: u64 = 24000;
const CHANNEL_CLEANUP_DAYS: u64 = 30;
const CLEANUP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60); // Run once per day

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Version {
    V2,
    V3,
}

impl Version {
    fn subprotocol(self) -> &'static str {
        match self {
            Version::V2 => ACCEPTED_PROTOCOL,
            Version::V3 => ACCEPTED_PROTOCOL_V3,
        }
    }

    /// v2 and v3 frames differ, so a channel name must never resolve to the
    /// same channel in both. Separate hash keys keep the two apart whatever
    /// name a client picks.
    fn channel_hash(self, channel: &str) -> u64 {
        match self {
            Version::V2 => SipHasher::new(),
            Version::V3 => SipHasher::new_with_keys(3, 0),
        }
        .hash(channel.as_bytes())
    }

    /// How to deliver a frame, or `None` if this version does not allow it.
    fn delivery(self, msg: &Message) -> Option<Delivery> {
        match self {
            Version::V2 => Some(Delivery::Stored),
            Version::V3 if !msg.is_binary() => None,
            Version::V3 => match msg.as_bytes().first() {
                Some(&V3_FRAME_STORED) => Some(Delivery::Stored),
                Some(&V3_FRAME_EPHEMERAL) => Some(Delivery::Ephemeral),
                _ => None,
            },
        }
    }

    /// v2 replays join headers from history. v3 history holds stored frames only.
    fn join_delivery(self) -> Delivery {
        match self {
            Version::V2 => Delivery::Stored,
            Version::V3 => Delivery::Ephemeral,
        }
    }
}

pub(crate) fn add_message(msg: Message, limit: u32, queue: &mut VecDeque<Message>) {
    let limit = limit as usize;
    let len = queue.len();
    let cap = queue.capacity();
    if cap < limit && len == cap && cap * 2 >= limit {
        queue.reserve(limit - queue.capacity())
    }
    if len == limit {
        queue.pop_front();
    }
    queue.push_back(msg);
}

pub(crate) fn spawn_event_loop(mut rx: ReceiverStream<WsEvent>, limit: u32) {
    tokio::spawn(async move {
        type WsSender = Sender<Option<Result<Message, warp::Error>>>;
        type ChannelSenders = HashMap<u64, (Session, WsSender)>;

        let mut msg_db: HashMap<u64, ChannelInfo> = HashMap::new();
        let mut ch_db: HashMap<u64, ChannelSenders> = HashMap::new();

        // Create cleanup interval
        let mut cleanup_interval = time::interval(CLEANUP_INTERVAL);

        loop {
            tokio::select! {
                // Handle cleanup
                _ = cleanup_interval.tick() => {
                    let now = SystemTime::now();
                    let threshold = Duration::from_secs(CHANNEL_CLEANUP_DAYS * 24 * 60 * 60);

                    msg_db.retain(|&ch, info| {
                        if let Ok(elapsed) = now.duration_since(info.last_activity)
                            && elapsed > threshold
                        {
                            log::info!("Cleaning up inactive channel {ch:x}");
                            return false; // Remove channel
                        }
                        true // Keep channel
                    });
                }

                // Handle websocket events
                Some(event) = rx.next() => {
                    match event {
                        WsEvent::Init(h, ch, tx2, err_tx, msg, delivery, session) => {
                            if !ch_db.contains_key(&ch) {
                                ch_db.entry(ch).or_default();
                            }
                            if let Some(uid_db) = ch_db.get_mut(&ch) {
                                if session.replaces
                                    && let Some((_, old)) = uid_db.remove(&h)
                                {
                                    log::info!("Replacing {h:x} in {ch:x}");
                                    // It is probably dead, so do not wait for it
                                    let _ = old.try_send(Some(Ok(Message::close())));
                                }
                                if let Entry::Vacant(e) = uid_db.entry(h) {
                                    // Initialize or update channel info
                                    let channel_info = msg_db.entry(ch).or_insert(ChannelInfo {
                                        messages: VecDeque::new(),
                                        last_activity: SystemTime::now(),
                                    });

                                    e.insert((session, tx2.clone()));
                                    log::info!("Added {h:x} into {ch:x}");

                                    // Send confirmation through err_tx
                                    if let Err(err) = err_tx.send(h) {
                                        log::debug!("Failed to send init confirmation: {}", err);
                                    }

                                    // Rest of init handling...
                                    for qmsg in &channel_info.messages {
                                        let res = tx2.send(Some(Ok(qmsg.clone()))).await;
                                        if let Err(err) = res {
                                            log::debug!("Failed to send queue message: {}", err);
                                        }
                                    }
                                    if delivery == Delivery::Stored {
                                        add_message(msg, limit, &mut channel_info.messages);
                                    }
                                    channel_info.last_activity = SystemTime::now();
                                } else {
                                    log::warn!("Init done to {h:x} into {ch:x}, closing!");
                                    // Notify about duplicate connection
                                    drop(err_tx);
                                }
                            }
                        }
                        WsEvent::Msg(h, ch, msg, delivery) => {
                            // A replaced connection may still have frames in flight.
                            // They were sent before the new one, so they count.
                            if let Some(uid_db) = ch_db.get(&ch) {
                                for (_, (_, tx)) in uid_db.iter().filter(|(xh, _)| **xh != h) {
                                    if delivery == Delivery::Ephemeral {
                                        // A newer one follows soon, so never wait for a slow receiver
                                        if let Err(err) = tx.try_send(Some(Ok(msg.clone()))) {
                                            log::debug!("Dropped ephemeral message: {}", err);
                                        }
                                        continue;
                                    }
                                    let res = tx.send(Some(Ok(msg.clone()))).await;
                                    if let Err(err) = res {
                                        log::debug!("Failed to send message: {}", err);
                                    }
                                }
                                if let Some(channel_info) = msg_db.get_mut(&ch) {
                                    if delivery == Delivery::Stored {
                                        add_message(msg, limit, &mut channel_info.messages);
                                    }
                                    channel_info.last_activity = SystemTime::now();
                                }
                            }
                        }
                        WsEvent::Logoff(h, ch, session) => {
                            if let Some(uid_db) = ch_db.get_mut(&ch)
                                && uid_db.get(&h).is_some_and(|(s, _)| *s == session)
                            {
                                uid_db.remove(&h);
                                if uid_db.is_empty() {
                                    ch_db.remove(&ch);
                                }
                                log::info!("Removed {h:x} from {ch:x}");
                            }
                        }
                    }
                }
            }
        }
    });
}

/// Routes for all supported protocol versions
pub(crate) fn create_ws_routes(
    tx: Sender<WsEvent>,
) -> impl warp::Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
    create_ws_handler(tx.clone(), Version::V2).or(create_ws_handler(tx, Version::V3))
}

fn create_ws_handler(
    tx_clone: Sender<WsEvent>,
    version: Version,
) -> impl warp::Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
    // The version comes first: warp::ws() takes the connection out of the
    // request, so routes tried after it could not upgrade any more.
    warp::header::exact("Sec-WebSocket-Protocol", version.subprotocol())
        .and(warp::ws())
        .map(move |ws: warp::ws::Ws| {
            let tx_inner = tx_clone.clone();
            ws.on_upgrade(move |websocket| {
                let session = Session {
                    id: NEXT_SESSION.fetch_add(1, Ordering::Relaxed),
                    // A phone that changed networks must not wait for its dead
                    // connection to time out. v2 refuses the new one instead.
                    replaces: version == Version::V3,
                };
                let (tx2, rx2) = mpsc::channel::<Option<Result<Message, warp::Error>>>(WS_BUF);
                let (err_tx, err_rx) = oneshot::channel();
                let mut rx2 = ReceiverStream::new(rx2);
                let (mut ws_tx, mut ws_rx) = websocket.split();
                let h = Arc::new(AtomicU64::new(0));
                let ch = Arc::new(AtomicU64::new(0));
                let ping_cntr = Arc::new(AtomicU64::new(0));
                let is_closed = Arc::new(AtomicBool::new(false));

                // Message receiver task
                let tx = tx_inner.clone();
                let tx2_inner = tx2.clone();
                let h_clone = h.clone();
                let ch_clone = ch.clone();
                let ping_cntr_clone = ping_cntr.clone();
                let is_closed_rx = is_closed.clone();

                tokio::spawn(async move {
                    let h = h_clone;
                    let ch = ch_clone;
                    let tx2_spawn = tx2_inner.clone();
                    let ping_cntr_inner = ping_cntr_clone;

                    if let Some(Ok(msg)) = ws_rx.next().await {
                        if !msg.is_text() {
                            is_closed_rx.store(true, Ordering::SeqCst);
                            return;
                        }
                        let msghdr: Result<MlesHeader, serde_json::Error> =
                            serde_json::from_str(msg.to_str().unwrap());
                        match msghdr {
                            Ok(msghdr) => {
                                // Validate UTF-8 and emptiness
                                if !msghdr.uid.is_ascii() || !msghdr.channel.is_ascii() {
                                    log::warn!("Invalid UTF-8 in uid or channel");
                                    is_closed_rx.store(true, Ordering::SeqCst);
                                    return;
                                }
                                if msghdr.uid.is_empty() || msghdr.channel.is_empty() {
                                    log::warn!("Empty uid or channel");
                                    is_closed_rx.store(true, Ordering::SeqCst);
                                    return;
                                }

                                let mut hasher = SipHasher::new();
                                msghdr.hash(&mut hasher);
                                h.store(hasher.finish(), Ordering::SeqCst);
                                ch.store(version.channel_hash(&msghdr.channel), Ordering::SeqCst);

                                if !verify_auth(
                                    &msghdr.uid,
                                    &msghdr.channel,
                                    msghdr.auth.as_deref(),
                                ) {
                                    log::warn!(
                                        "Authentication failed for user {} on channel {}",
                                        h.load(Ordering::SeqCst),
                                        ch.load(Ordering::SeqCst)
                                    );
                                    is_closed_rx.store(true, Ordering::SeqCst);
                                    return;
                                }

                                if let Err(err) = tx
                                    .send(WsEvent::Init(
                                        h.load(Ordering::SeqCst),
                                        ch.load(Ordering::SeqCst),
                                        tx2_spawn.clone(),
                                        err_tx,
                                        msg,
                                        version.join_delivery(),
                                        session,
                                    ))
                                    .await
                                {
                                    log::debug!("Failed to send init event: {}", err);
                                    is_closed_rx.store(true, Ordering::SeqCst);
                                    return;
                                }
                            }
                            Err(err) => {
                                log::debug!("Invalid header format: {}", err);
                                is_closed_rx.store(true, Ordering::SeqCst);
                                return;
                            }
                        }
                    }
                    match err_rx.await {
                        Ok(_) => {}
                        Err(_) => {
                            log::debug!("Duplicate entry or init error, closing");
                            is_closed_rx.store(true, Ordering::SeqCst);
                            h.store(0, Ordering::SeqCst);
                            ch.store(0, Ordering::SeqCst);
                            let _ = tx2_spawn.send(Some(Ok(Message::close()))).await;
                            return;
                        }
                    }

                    while let Some(Ok(msg)) = ws_rx.next().await {
                        if is_closed_rx.load(Ordering::SeqCst) {
                            break;
                        }

                        if 0 == h.load(Ordering::SeqCst) {
                            log::debug!("Invalid connection state, closing");
                            break;
                        }

                        if msg.is_close() {
                            log::debug!("Received close frame");
                            is_closed_rx.store(true, Ordering::SeqCst);
                            break;
                        }

                        ping_cntr_inner.store(0, Ordering::Relaxed);
                        if msg.is_pong() {
                            log::debug!(
                                "Got pong for {:x} of {:x}",
                                h.load(Ordering::SeqCst),
                                ch.load(Ordering::SeqCst)
                            );
                            continue;
                        }

                        // The websocket layer has already answered it
                        if msg.is_ping() {
                            continue;
                        }

                        let Some(delivery) = version.delivery(&msg) else {
                            log::debug!("Invalid v3 frame, closing");
                            let _ = tx2_spawn.send(Some(Ok(Message::close()))).await;
                            break;
                        };

                        if let Err(err) = tx
                            .send(WsEvent::Msg(
                                h.load(Ordering::SeqCst),
                                ch.load(Ordering::SeqCst),
                                msg,
                                delivery,
                            ))
                            .await
                        {
                            log::debug!("Failed to send message: {}", err);
                            break;
                        }
                    }
                    is_closed_rx.store(true, Ordering::SeqCst);
                    let _ = tx2_spawn.send(None).await;
                });

                // Ping handler task
                let tx2_inner = tx2.clone();
                let ping_cntr_inner = ping_cntr.clone();
                let is_closed_ping = is_closed.clone();
                tokio::spawn(async move {
                    let mut interval = time::interval(Duration::from_millis(PING_INTERVAL));
                    interval.tick().await;

                    while !is_closed_ping.load(Ordering::SeqCst) {
                        interval.tick().await;

                        if tx2_inner
                            .send(Some(Ok(Message::ping(Vec::new()))))
                            .await
                            .is_err()
                        {
                            break;
                        }

                        let ping_cnt = ping_cntr_inner.fetch_add(1, Ordering::Relaxed);
                        if ping_cnt > 2 {
                            log::debug!("No pongs received, closing connection");
                            is_closed_ping.store(true, Ordering::SeqCst);
                            let _ = tx2_inner.send(None).await;
                            break;
                        }
                    }
                });

                // Message sender task
                let is_closed_tx = is_closed.clone();
                async move {
                    while let Some(Some(Ok(msg))) = rx2.next().await {
                        if is_closed_tx.load(Ordering::SeqCst) {
                            break;
                        }

                        match ws_tx.send(msg).await {
                            Ok(_) => {}
                            Err(err) => {
                                // Handle specific error cases
                                if err.to_string().contains("broken pipe")
                                    || err.to_string().contains("connection reset")
                                    || err.to_string().contains("protocol error")
                                    || err.to_string().contains("sending after closing")
                                {
                                    log::debug!("Connection closed: {}", err);
                                } else {
                                    log::warn!("Unexpected websocket error: {}", err);
                                }
                                is_closed_tx.store(true, Ordering::SeqCst);
                                break;
                            }
                        }
                    }

                    // Final cleanup
                    let _ = ws_tx.send(Message::close()).await;
                    let hval = h.load(Ordering::SeqCst);
                    let chval = ch.load(Ordering::SeqCst);
                    if hval != 0 && chval != 0 {
                        let _ = tx_inner.send(WsEvent::Logoff(hval, chval, session)).await;
                        h.store(0, Ordering::SeqCst);
                        ch.store(0, Ordering::SeqCst);
                    }
                }
            })
        })
        .with(warp::reply::with::header(
            "Sec-WebSocket-Protocol",
            version.subprotocol(),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use warp::test::WsClient;

    fn server(limit: u32) -> Sender<WsEvent> {
        let (tx, rx) = mpsc::channel(16);
        spawn_event_loop(ReceiverStream::new(rx), limit);
        tx
    }

    async fn join(tx: &Sender<WsEvent>, version: Version, uid: &str, channel: &str) -> WsClient {
        let mut client = warp::test::ws()
            .header("Sec-WebSocket-Protocol", version.subprotocol())
            .handshake(create_ws_routes(tx.clone()))
            .await
            .expect("handshake");
        client
            .send_text(format!(r#"{{"uid":"{uid}","channel":"{channel}"}}"#))
            .await;
        // Let the event loop register the client
        time::sleep(Duration::from_millis(50)).await;
        client
    }

    /// Everything received until the connection goes quiet.
    async fn drain(client: &mut WsClient) -> Vec<Message> {
        let mut msgs = Vec::new();
        while let Ok(Ok(msg)) = time::timeout(Duration::from_millis(200), client.recv()).await {
            msgs.push(msg);
        }
        msgs
    }

    fn bytes(msgs: &[Message]) -> Vec<&[u8]> {
        msgs.iter().map(|m| m.as_bytes()).collect()
    }

    #[tokio::test]
    async fn v3_ephemeral_is_relayed_but_not_stored() {
        let tx = server(200);
        let mut alice = join(&tx, Version::V3, "alice", "ch").await;
        let mut bob = join(&tx, Version::V3, "bob", "ch").await;
        alice.send(Message::binary(b"\x01typing".to_vec())).await;
        alice.send(Message::binary(b"\x00hello".to_vec())).await;
        assert_eq!(
            bytes(&drain(&mut bob).await),
            [&b"\x01typing"[..], b"\x00hello"]
        );

        let mut carol = join(&tx, Version::V3, "carol", "ch").await;
        assert_eq!(bytes(&drain(&mut carol).await), [&b"\x00hello"[..]]);
    }

    #[tokio::test]
    async fn v3_typing_does_not_evict_stored_messages() {
        let tx = server(3);
        let mut alice = join(&tx, Version::V3, "alice", "ch").await;
        alice.send(Message::binary(b"\x00keep".to_vec())).await;
        for _ in 0..50 {
            alice.send(Message::binary(b"\x01x".to_vec())).await;
        }
        let mut bob = join(&tx, Version::V3, "bob", "ch").await;
        assert_eq!(bytes(&drain(&mut bob).await), [&b"\x00keep"[..]]);
    }

    #[tokio::test]
    async fn v3_rejects_unknown_frames() {
        for bad in [
            Message::binary(b"\x02x".to_vec()),
            Message::binary(Vec::new()),
            Message::text("x"),
        ] {
            let tx = server(200);
            let mut alice = join(&tx, Version::V3, "alice", "ch").await;
            let mut bob = join(&tx, Version::V3, "bob", "ch").await;
            alice.send(bad).await;
            assert!(drain(&mut bob).await.is_empty());
            alice.recv_closed().await.expect("sender is disconnected");
        }
    }

    #[tokio::test]
    async fn v2_stores_every_frame_unchanged() {
        let tx = server(200);
        let mut alice = join(&tx, Version::V2, "alice", "ch").await;
        alice.send(Message::binary(b"\x01data".to_vec())).await;
        let mut bob = join(&tx, Version::V2, "bob", "ch").await;
        let msgs = drain(&mut bob).await;
        assert_eq!(msgs.len(), 2);
        assert!(msgs[0].is_text(), "v2 replays the join header");
        assert_eq!(msgs[1].as_bytes(), b"\x01data");
    }

    #[tokio::test]
    async fn v2_and_v3_channels_are_separate() {
        let tx = server(200);
        let mut old = join(&tx, Version::V2, "alice", "ch").await;
        let mut new = join(&tx, Version::V3, "bob", "ch").await;
        new.send(Message::binary(b"\x00new".to_vec())).await;
        old.send(Message::binary(b"old".to_vec())).await;
        assert!(drain(&mut old).await.is_empty());
        assert!(drain(&mut new).await.is_empty());
    }

    #[tokio::test]
    async fn v3_newest_connection_wins() {
        let tx = server(200);
        let mut bob = join(&tx, Version::V3, "bob", "ch").await;
        let mut old = join(&tx, Version::V3, "alice", "ch").await;
        let mut new = join(&tx, Version::V3, "alice", "ch").await;
        old.recv_closed().await.expect("the old one is closed");
        drop(old);
        // The logoff of the old one must not remove the new one
        time::sleep(Duration::from_millis(100)).await;
        bob.send(Message::binary(b"\x00to alice".to_vec())).await;
        assert_eq!(bytes(&drain(&mut new).await), [&b"\x00to alice"[..]]);
        new.send(Message::binary(b"\x00to bob".to_vec())).await;
        assert_eq!(bytes(&drain(&mut bob).await), [&b"\x00to bob"[..]]);
    }

    #[tokio::test]
    async fn late_logoff_does_not_remove_the_new_connection() {
        let tx = server(200);
        let session = |id| Session { id, replaces: true };
        let (old_tx, _old_rx) = mpsc::channel(8);
        let (new_tx, mut new_rx) = mpsc::channel(8);
        for (id, sender) in [(1, old_tx), (2, new_tx)] {
            let (ok_tx, ok_rx) = oneshot::channel();
            let hello = Message::text("");
            let init = WsEvent::Init(7, 1, sender, ok_tx, hello, Delivery::Ephemeral, session(id));
            tx.send(init).await.unwrap();
            ok_rx.await.unwrap();
        }
        tx.send(WsEvent::Logoff(7, 1, session(1))).await.unwrap();
        let msg = WsEvent::Msg(8, 1, Message::binary(b"x".to_vec()), Delivery::Stored);
        tx.send(msg).await.unwrap();
        let got = time::timeout(Duration::from_secs(1), new_rx.recv()).await;
        assert_eq!(got.unwrap().unwrap().unwrap().unwrap().as_bytes(), b"x");
    }

    #[tokio::test]
    async fn v2_still_refuses_a_second_connection() {
        let tx = server(200);
        let mut bob = join(&tx, Version::V2, "bob", "ch").await;
        let mut old = join(&tx, Version::V2, "alice", "ch").await;
        let mut new = join(&tx, Version::V2, "alice", "ch").await;
        new.recv_closed().await.expect("the new one is refused");
        drain(&mut old).await;
        bob.send(Message::binary(b"hi".to_vec())).await;
        assert_eq!(bytes(&drain(&mut old).await), [&b"hi"[..]]);
    }

    #[tokio::test]
    async fn pings_are_not_relayed_or_stored() {
        for version in [Version::V2, Version::V3] {
            let tx = server(200);
            let mut alice = join(&tx, version, "alice", "ch").await;
            let mut bob = join(&tx, version, "bob", "ch").await;
            drain(&mut bob).await;
            alice.send(Message::ping(b"p".to_vec())).await;
            alice.send(Message::binary(b"\x00after".to_vec())).await;
            assert_eq!(
                bytes(&drain(&mut bob).await),
                [&b"\x00after"[..]],
                "{version:?}"
            );
        }
    }
}
