/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/.
 *
 *  Copyright (C) 2023-2025  Mles developers
 */
use crate::auth::verify_auth;
use crate::types::{
    ChannelInfo, Client, Delivery, MlesHeader, Out, Position, Replay, Stored, WsEvent,
};
use futures_util::{SinkExt, StreamExt};
use siphasher::sip::SipHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::SystemTime;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Sender;
use tokio::sync::oneshot;
use tokio::time;
use tokio::time::Duration;
use tokio_stream::wrappers::ReceiverStream;
use warp::Filter;
use warp::ws::Message;

pub(crate) const ACCEPTED_PROTOCOL: &str = "mles-websocket-v3";

static NEXT_SESSION: AtomicU64 = AtomicU64::new(0);

/// First byte of every binary frame. Frames are relayed with it intact.
const FRAME_STORED: u8 = 0x00;
const FRAME_EPHEMERAL: u8 = 0x01;

/// Only sent by the server, and only on numbered connections.
const FRAME_HISTORY: u8 = 0x02;
const FRAME_UP_TO_DATE: u8 = 0x03;
const FRAME_RECEIPT: u8 = 0x04;

/// Largest message a client can send. A photo has about a fifth of this.
const MAX_MESSAGE: usize = 1 << 20;

/// A client that is further behind is disconnected, as others would have to
/// wait for it. It can go on from where it was.
const WS_BUF: usize = 256;
const CLOSE_WAIT: Duration = Duration::from_secs(5);
const PING_INTERVAL: u64 = 24000;
const CHANNEL_CLEANUP_DAYS: u64 = 30;
const CLEANUP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60); // Run once per day

/// How to deliver a frame, or `None` if the frame is not allowed.
fn delivery(msg: &Message) -> Option<Delivery> {
    if !msg.is_binary() {
        return None;
    }
    match msg.as_bytes().first() {
        Some(&FRAME_STORED) => Some(Delivery::Stored),
        Some(&FRAME_EPHEMERAL) => Some(Delivery::Ephemeral),
        _ => None,
    }
}

impl ChannelInfo {
    fn new() -> Self {
        let mut id = [0; 8];
        // Continuing without randomness could mix up two histories
        aws_lc_rs::rand::fill(&mut id).expect("system randomness is unavailable");
        ChannelInfo {
            id: u64::from_be_bytes(id),
            newest: 0,
            messages: VecDeque::new(),
            last_activity: SystemTime::now(),
        }
    }

    /// Numbers a frame and keeps it, in place of the oldest if there are
    /// `limit` already.
    fn add(&mut self, frame: &[u8], limit: u32) -> Stored {
        self.newest += 1;
        let number = self.newest.to_be_bytes();
        let stored = Stored::from([&frame[..1], &number, &frame[1..]].concat());
        let (limit, queue) = (limit as usize, &mut self.messages);
        let (len, cap) = (queue.len(), queue.capacity());
        if cap < limit && len == cap && cap * 2 >= limit {
            queue.reserve(limit - cap)
        }
        if len == limit {
            queue.pop_front();
        }
        queue.push_back(stored.clone());
        stored
    }

    /// What a client lacks that has the history up to `after`. That is all
    /// if the position is from another history.
    fn replay(&self, after: Option<Position>) -> Replay {
        let before = self.newest - self.messages.len() as u64;
        let known = after.filter(|p| p.history == self.id && p.number <= self.newest);
        let skip = known.map_or(0, |p| p.number.saturating_sub(before));
        Replay {
            id: self.id,
            oldest: before + 1,
            newest: self.newest,
            messages: self.messages.iter().skip(skip as usize).cloned().collect(),
        }
    }
}

/// The frame as its sender sent it.
fn without_number(stored: &Stored) -> Message {
    Message::binary([&stored[..1], &stored[9..]].concat())
}

fn control(kind: u8, numbers: &[u64]) -> Message {
    let mut frame = vec![kind];
    frame.extend(numbers.iter().flat_map(|n| n.to_be_bytes()));
    Message::binary(frame)
}

/// Forgets the history of channels without a frame or a new connection for
/// 30 days. Clients that are still connected go on with a new history.
fn remove_silent(channels: &mut HashMap<u64, ChannelInfo>, now: SystemTime) {
    let threshold = Duration::from_secs(CHANNEL_CLEANUP_DAYS * 24 * 60 * 60);
    channels.retain(|&ch, info| {
        let silent = now
            .duration_since(info.last_activity)
            .is_ok_and(|elapsed| elapsed > threshold);
        if silent {
            log::info!("Cleaning up inactive channel {ch:x}");
        }
        !silent
    });
}

pub(crate) fn spawn_event_loop(mut rx: ReceiverStream<WsEvent>, limit: u32) {
    tokio::spawn(async move {
        type ChannelClients = HashMap<u64, Client>;

        let mut msg_db: HashMap<u64, ChannelInfo> = HashMap::new();
        let mut ch_db: HashMap<u64, ChannelClients> = HashMap::new();

        // Create cleanup interval
        let mut cleanup_interval = time::interval(CLEANUP_INTERVAL);

        loop {
            tokio::select! {
                // Handle cleanup
                _ = cleanup_interval.tick() => {
                    remove_silent(&mut msg_db, SystemTime::now());
                }

                // Handle websocket events
                Some(event) = rx.next() => {
                    match event {
                        WsEvent::Init(h, ch, client, after, ok_tx) => {
                            let channel_info =
                                msg_db.entry(ch).or_insert_with(ChannelInfo::new);
                            channel_info.last_activity = SystemTime::now();
                            // The queue is new, so there is room
                            let _ = client.queue.try_send(Out::Replay(channel_info.replay(after)));
                            // A phone that changed networks must not wait for its
                            // dead connection to time out, so the newest one wins.
                            let old = ch_db.entry(ch).or_default().insert(h, client);
                            if let Some(old) = old {
                                log::info!("Replacing {h:x} in {ch:x}");
                                if old.queue.try_send(Out::Plain(Message::close())).is_err() {
                                    old.kick.notify_one();
                                }
                            }
                            log::info!("Added {h:x} into {ch:x}");

                            if ok_tx.send(()).is_err() {
                                log::debug!("Failed to send init confirmation");
                            }
                        }
                        WsEvent::Msg(h, ch, session, msg, delivery) => {
                            // A replaced connection may still have frames in flight.
                            // They were sent before the new one, so they count.
                            let Some(uid_db) = ch_db.get_mut(&ch) else { continue };
                            // It is gone if the channel was silent for long
                            let channel_info =
                                msg_db.entry(ch).or_insert_with(ChannelInfo::new);
                            channel_info.last_activity = SystemTime::now();
                            if delivery == Delivery::Ephemeral {
                                for (_, client) in uid_db.iter().filter(|(xh, _)| **xh != h) {
                                    // A newer one follows soon, so it may be dropped
                                    if let Err(err) = client.queue.try_send(Out::Plain(msg.clone())) {
                                        log::debug!("Dropped ephemeral message: {}", err);
                                    }
                                }
                                continue;
                            }
                            let stored = channel_info.add(msg.as_bytes(), limit);
                            let number = channel_info.newest;
                            uid_db.retain(|xh, client| {
                                // The new connection of a user must hear what its old
                                // one sent last, or it would miss a number
                                let out = if *xh == h && client.session == session {
                                    Out::Receipt(number)
                                } else {
                                    Out::Stored(stored.clone())
                                };
                                let kept = client.queue.try_send(out).is_ok();
                                if !kept {
                                    log::info!("Disconnecting {xh:x}, which is too slow");
                                    client.kick.notify_one();
                                }
                                kept
                            });
                        }
                        WsEvent::Logoff(h, ch, session) => {
                            if let Some(uid_db) = ch_db.get_mut(&ch)
                                && uid_db.get(&h).is_some_and(|c| c.session == session)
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

/// Sends what a client lacks. Only this connection waits for it.
async fn send_replay<S>(ws: &mut S, replay: Replay, numbered: bool) -> Result<(), S::Error>
where
    S: futures_util::Sink<Message> + Unpin,
{
    if numbered {
        let start = control(FRAME_HISTORY, &[replay.id, replay.oldest]);
        ws.send(start).await?;
    }
    for stored in replay.messages {
        let msg = if numbered {
            Message::binary(stored)
        } else {
            without_number(&stored)
        };
        ws.send(msg).await?;
    }
    if numbered {
        let end = control(FRAME_UP_TO_DATE, &[replay.newest]);
        ws.send(end).await?;
    }
    Ok(())
}

pub(crate) fn create_ws_handler(
    tx_clone: Sender<WsEvent>,
) -> impl warp::Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
    // The header comes first: warp::ws() takes the connection out of the
    // request, so nothing tried after it could upgrade it any more.
    warp::header::exact("Sec-WebSocket-Protocol", ACCEPTED_PROTOCOL)
        .and(warp::ws())
        .map(move |ws: warp::ws::Ws| {
            let tx_inner = tx_clone.clone();
            let ws = ws.max_message_size(MAX_MESSAGE).max_frame_size(MAX_MESSAGE);
            ws.on_upgrade(move |websocket| {
                let session = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
                let (tx2, rx2) = mpsc::channel::<Out>(WS_BUF);
                let (ok_tx, ok_rx) = oneshot::channel();
                let mut rx2 = ReceiverStream::new(rx2);
                let (mut ws_tx, mut ws_rx) = websocket.split();
                let h = Arc::new(AtomicU64::new(0));
                let ch = Arc::new(AtomicU64::new(0));
                let ping_cntr = Arc::new(AtomicU64::new(0));
                let is_closed = Arc::new(AtomicBool::new(false));
                let kick = Arc::new(Notify::new());
                let numbered = Arc::new(AtomicBool::new(false));

                // Message receiver task
                let tx = tx_inner.clone();
                let tx2_inner = tx2.clone();
                let h_clone = h.clone();
                let ch_clone = ch.clone();
                let ping_cntr_clone = ping_cntr.clone();
                let is_closed_rx = is_closed.clone();
                let kick_rx = kick.clone();
                let numbered_rx = numbered.clone();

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
                                (&msghdr.uid, &msghdr.channel, &msghdr.auth).hash(&mut hasher);
                                h.store(hasher.finish(), Ordering::SeqCst);
                                ch.store(
                                    SipHasher::new().hash(msghdr.channel.as_bytes()),
                                    Ordering::SeqCst,
                                );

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

                                numbered_rx.store(msghdr.after.is_some(), Ordering::SeqCst);
                                let client = Client {
                                    session,
                                    queue: tx2_spawn.clone(),
                                    kick: kick_rx,
                                };
                                if let Err(err) = tx
                                    .send(WsEvent::Init(
                                        h.load(Ordering::SeqCst),
                                        ch.load(Ordering::SeqCst),
                                        client,
                                        msghdr.after.as_deref().and_then(Position::parse),
                                        ok_tx,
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
                    match ok_rx.await {
                        Ok(_) => {}
                        Err(_) => {
                            log::debug!("Init error, closing");
                            is_closed_rx.store(true, Ordering::SeqCst);
                            h.store(0, Ordering::SeqCst);
                            ch.store(0, Ordering::SeqCst);
                            let _ = tx2_spawn.send(Out::Plain(Message::close())).await;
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

                        let Some(delivery) = delivery(&msg) else {
                            log::debug!("Invalid frame, closing");
                            let _ = tx2_spawn.send(Out::Plain(Message::close())).await;
                            break;
                        };

                        if let Err(err) = tx
                            .send(WsEvent::Msg(
                                h.load(Ordering::SeqCst),
                                ch.load(Ordering::SeqCst),
                                session,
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
                    let _ = tx2_spawn.send(Out::End).await;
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
                            .send(Out::Plain(Message::ping(Vec::new())))
                            .await
                            .is_err()
                        {
                            break;
                        }

                        let ping_cnt = ping_cntr_inner.fetch_add(1, Ordering::Relaxed);
                        if ping_cnt > 2 {
                            log::debug!("No pongs received, closing connection");
                            is_closed_ping.store(true, Ordering::SeqCst);
                            let _ = tx2_inner.send(Out::End).await;
                            break;
                        }
                    }
                });

                // Message sender task
                let is_closed_tx = is_closed.clone();
                async move {
                    let write = async {
                        while let Some(out) = rx2.next().await {
                            if is_closed_tx.load(Ordering::SeqCst) {
                                break;
                            }
                            let numbered = numbered.load(Ordering::SeqCst);
                            let done = match out {
                                Out::End => break,
                                Out::Replay(replay) => {
                                    send_replay(&mut ws_tx, replay, numbered).await
                                }
                                Out::Stored(s) if numbered => ws_tx.send(Message::binary(s)).await,
                                Out::Stored(s) => ws_tx.send(without_number(&s)).await,
                                Out::Receipt(n) if numbered => {
                                    ws_tx.send(control(FRAME_RECEIPT, &[n])).await
                                }
                                Out::Receipt(_) => Ok(()),
                                Out::Plain(msg) => ws_tx.send(msg).await,
                            };
                            if let Err(err) = done {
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
                    };
                    let kicked = tokio::select! {
                        _ = write => false,
                        _ = kick.notified() => true,
                    };
                    if kicked {
                        is_closed_tx.store(true, Ordering::SeqCst);
                    }

                    // Final cleanup
                    let _ = time::timeout(CLOSE_WAIT, ws_tx.send(Message::close())).await;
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
            ACCEPTED_PROTOCOL,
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

    async fn join(tx: &Sender<WsEvent>, uid: &str, channel: &str) -> WsClient {
        join_with(tx, uid, channel, "").await
    }

    /// With a numbered connection.
    async fn join_after(tx: &Sender<WsEvent>, uid: &str, after: &str) -> WsClient {
        join_with(tx, uid, "ch", &format!(r#","after":"{after}""#)).await
    }

    async fn join_with(tx: &Sender<WsEvent>, uid: &str, channel: &str, more: &str) -> WsClient {
        let mut client = warp::test::ws()
            .header("Sec-WebSocket-Protocol", ACCEPTED_PROTOCOL)
            .handshake(create_ws_handler(tx.clone()))
            .await
            .expect("handshake");
        client
            .send_text(format!(r#"{{"uid":"{uid}","channel":"{channel}"{more}}}"#))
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
    async fn ephemeral_is_relayed_but_not_stored() {
        let tx = server(200);
        let mut alice = join(&tx, "alice", "ch").await;
        let mut bob = join(&tx, "bob", "ch").await;
        alice.send(Message::binary(b"\x01typing".to_vec())).await;
        alice.send(Message::binary(b"\x00hello".to_vec())).await;
        assert_eq!(
            bytes(&drain(&mut bob).await),
            [&b"\x01typing"[..], b"\x00hello"]
        );

        let mut carol = join(&tx, "carol", "ch").await;
        assert_eq!(bytes(&drain(&mut carol).await), [&b"\x00hello"[..]]);
    }

    #[tokio::test]
    async fn typing_does_not_evict_stored_messages() {
        let tx = server(3);
        let mut alice = join(&tx, "alice", "ch").await;
        alice.send(Message::binary(b"\x00keep".to_vec())).await;
        for _ in 0..50 {
            alice.send(Message::binary(b"\x01x".to_vec())).await;
        }
        let mut bob = join(&tx, "bob", "ch").await;
        assert_eq!(bytes(&drain(&mut bob).await), [&b"\x00keep"[..]]);
    }

    #[tokio::test]
    async fn rejects_unknown_frames() {
        for bad in [
            Message::binary(b"\x02x".to_vec()),
            Message::binary(Vec::new()),
            Message::text("x"),
        ] {
            let tx = server(200);
            let mut alice = join(&tx, "alice", "ch").await;
            let mut bob = join(&tx, "bob", "ch").await;
            alice.send(bad).await;
            assert!(drain(&mut bob).await.is_empty());
            alice.recv_closed().await.expect("sender is disconnected");
        }
    }

    #[tokio::test]
    async fn older_protocols_are_refused() {
        let res = warp::test::ws()
            .header("Sec-WebSocket-Protocol", "mles-websocket")
            .handshake(create_ws_handler(server(200)))
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn newest_connection_wins() {
        let tx = server(200);
        let mut bob = join(&tx, "bob", "ch").await;
        let mut old = join(&tx, "alice", "ch").await;
        let mut new = join(&tx, "alice", "ch").await;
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
        let (old_tx, _old_rx) = mpsc::channel(8);
        let (new_tx, mut new_rx) = mpsc::channel(8);
        for (session, queue) in [(1, old_tx), (2, new_tx)] {
            let kick = Arc::default();
            let client = Client {
                session,
                queue,
                kick,
            };
            let (ok_tx, ok_rx) = oneshot::channel();
            let init = WsEvent::Init(7, 1, client, None, ok_tx);
            tx.send(init).await.unwrap();
            ok_rx.await.unwrap();
        }
        assert!(matches!(new_rx.recv().await, Some(Out::Replay(_))));
        tx.send(WsEvent::Logoff(7, 1, 1)).await.unwrap();
        let msg = Message::binary(b"\0x".to_vec());
        tx.send(WsEvent::Msg(8, 1, 3, msg, Delivery::Stored))
            .await
            .unwrap();
        let got = time::timeout(Duration::from_secs(1), new_rx.recv()).await;
        let Some(Out::Stored(got)) = got.unwrap() else {
            panic!("not the frame")
        };
        assert_eq!(without_number(&got).as_bytes(), b"\0x");
    }

    /// History id, oldest number, stored frames, newest number.
    fn replayed(msgs: &[Message]) -> (String, u64, Vec<(u64, &[u8])>, u64) {
        let number = |b: &[u8]| u64::from_be_bytes(b.try_into().unwrap());
        let b = bytes(msgs);
        let (first, last) = (b[0], b[b.len() - 1]);
        assert_eq!((first[0], first.len()), (FRAME_HISTORY, 17));
        assert_eq!((last[0], last.len()), (FRAME_UP_TO_DATE, 9));
        let stored = b[1..b.len() - 1].iter().map(|f| {
            assert_eq!(f[0], FRAME_STORED);
            (number(&f[1..9]), &f[9..])
        });
        let id = format!("{:016x}", number(&first[1..9]));
        (
            id,
            number(&first[9..]),
            stored.collect(),
            number(&last[1..]),
        )
    }

    #[tokio::test]
    async fn only_what_was_missed_is_sent_again() {
        let tx = server(3);
        let mut alice = join_after(&tx, "alice", "").await;
        let empty = drain(&mut alice).await;
        let (id, oldest, stored, newest) = replayed(&empty);
        assert_eq!((oldest, stored.len(), newest), (1, 0, 0));
        for text in [&b"\x00a"[..], b"\x01typing", b"\x00b"] {
            alice.send(Message::binary(text.to_vec())).await;
        }
        let receipts = [control(FRAME_RECEIPT, &[1]), control(FRAME_RECEIPT, &[2])];
        assert_eq!(bytes(&drain(&mut alice).await), bytes(&receipts));

        let have = |n: u64| format!("{id}:{n}");
        for (after, expect) in [
            (have(1), vec![(2, &b"b"[..])]),
            (have(2), vec![]),
            (String::new(), vec![(1, b"a"), (2, b"b")]),
            // Not from this history
            (have(3), vec![(1, b"a"), (2, b"b")]),
            ("0:1".into(), vec![(1, b"a"), (2, b"b")]),
            ("nonsense".into(), vec![(1, b"a"), (2, b"b")]),
        ] {
            let mut bob = join_after(&tx, "bob", &after).await;
            let got = drain(&mut bob).await;
            assert_eq!(replayed(&got), (id.clone(), 1, expect, 2), "{after}");
        }

        // Some of what bob lacks is gone
        let mut bob = join_after(&tx, "bob", &have(1)).await;
        drain(&mut bob).await;
        for text in [b"\0c", b"\0d", b"\0e"] {
            alice.send(Message::binary(text.to_vec())).await;
        }
        let live = drain(&mut bob).await;
        assert_eq!(live[0].as_bytes(), b"\0\0\0\0\0\0\0\0\x03c");
        let mut bob = join_after(&tx, "bob", &have(1)).await;
        let got = drain(&mut bob).await;
        let expect = vec![(3, &b"c"[..]), (4, b"d"), (5, b"e")];
        assert_eq!(replayed(&got), (id, 3, expect, 5));

        // Without a position all is as before
        let mut carol = join(&tx, "carol", "ch").await;
        assert_eq!(
            bytes(&drain(&mut carol).await),
            [&b"\0c"[..], b"\0d", b"\0e"]
        );
    }

    #[tokio::test]
    async fn a_new_connection_hears_what_the_old_one_sent_last() {
        let tx = server(200);
        let (queue, mut new) = mpsc::channel(8);
        let client = Client {
            session: 2,
            queue,
            kick: Arc::default(),
        };
        let (ok_tx, ok_rx) = oneshot::channel();
        tx.send(WsEvent::Init(7, 1, client, None, ok_tx))
            .await
            .unwrap();
        ok_rx.await.unwrap();
        for session in [1, 2] {
            let msg = Message::binary(b"\0x".to_vec());
            tx.send(WsEvent::Msg(7, 1, session, msg, Delivery::Stored))
                .await
                .unwrap();
        }
        assert!(matches!(new.recv().await, Some(Out::Replay(_))));
        assert!(matches!(new.recv().await, Some(Out::Stored(_))));
        assert!(matches!(new.recv().await, Some(Out::Receipt(2))));
    }

    #[tokio::test]
    async fn a_slow_client_does_not_hold_up_others() {
        let tx = server(2000);
        let (queue, _never_read) = mpsc::channel(4);
        let kick = Arc::new(Notify::new());
        let client = Client {
            session: 0,
            queue,
            kick: kick.clone(),
        };
        let (ok_tx, _ok_rx) = oneshot::channel();
        tx.send(WsEvent::Init(
            7,
            SipHasher::new().hash(b"ch"),
            client,
            None,
            ok_tx,
        ))
        .await
        .unwrap();
        let mut alice = join(&tx, "alice", "ch").await;
        let mut bob = join(&tx, "bob", "ch").await;
        for _ in 0..50 {
            alice.send(Message::binary(vec![0; 1000])).await;
        }
        assert_eq!(drain(&mut bob).await.len(), 50);
        time::timeout(Duration::from_secs(1), kick.notified())
            .await
            .expect("the slow one is disconnected");
    }

    #[tokio::test]
    async fn too_large_messages_are_refused() {
        let tx = server(200);
        let mut alice = join(&tx, "alice", "ch").await;
        let mut bob = join(&tx, "bob", "ch").await;
        alice.send(Message::binary(vec![0; MAX_MESSAGE])).await;
        let got = drain(&mut bob).await;
        assert_eq!((got.len(), got[0].as_bytes().len()), (1, MAX_MESSAGE));
        alice.send(Message::binary(vec![0; MAX_MESSAGE + 1])).await;
        assert!(drain(&mut bob).await.is_empty());
        alice.recv_closed().await.expect("sender is disconnected");
    }

    #[test]
    fn history_is_deleted_after_30_silent_days() {
        let now = SystemTime::now();
        let mut channels = HashMap::new();
        for days in [0, 29, 31] {
            let mut info = ChannelInfo::new();
            info.add(b"\0x", 200);
            info.last_activity = now - Duration::from_secs(days * 24 * 60 * 60);
            channels.insert(days, info);
        }
        remove_silent(&mut channels, now);
        let mut left: Vec<_> = channels.keys().copied().collect();
        left.sort();
        assert_eq!(left, [0, 29]);
        assert_eq!(channels[&29].messages.len(), 1);
    }

    #[tokio::test]
    async fn pings_are_not_relayed_or_stored() {
        let tx = server(200);
        let mut alice = join(&tx, "alice", "ch").await;
        let mut bob = join(&tx, "bob", "ch").await;
        alice.send(Message::ping(b"p".to_vec())).await;
        alice.send(Message::binary(b"\x00after".to_vec())).await;
        assert_eq!(bytes(&drain(&mut bob).await), [&b"\x00after"[..]]);
    }
}
