/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/.
 *
 *  Copyright (C) 2023-2025  Mles developers
 */
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::Notify;
use tokio::sync::mpsc::Sender;
use tokio::sync::oneshot;
use warp::ws::Message;

#[derive(Serialize, Deserialize)]
pub(crate) struct MlesHeader {
    pub(crate) uid: String,
    pub(crate) channel: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) auth: Option<String>,
    /// Asks for a numbered connection, see [`Position`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) after: Option<String>,
}

/// Up to where a client has the history of a channel. Written as
/// `<history id>:<number>`, or empty if it has nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Position {
    pub(crate) history: u64,
    pub(crate) number: u64,
}

impl Position {
    /// `None` for anything else, which only means that all is sent again.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        let (history, number) = s.split_once(':')?;
        Some(Position {
            history: u64::from_str_radix(history, 16).ok()?,
            number: number.parse().ok()?,
        })
    }
}

/// A stored frame as numbered connections get it: type, number, content.
pub(crate) type Stored = Bytes;

pub(crate) struct ChannelInfo {
    /// Changes when the history is lost, so that old positions do not fit.
    pub(crate) id: u64,
    /// The newest number. The first frame gets 1.
    pub(crate) newest: u64,
    pub(crate) messages: VecDeque<Stored>,
    pub(crate) last_activity: SystemTime,
}

/// What a client gets when it joins.
#[derive(Debug)]
pub(crate) struct Replay {
    pub(crate) id: u64,
    /// Of what the server keeps, also if that is not sent
    pub(crate) oldest: u64,
    pub(crate) newest: u64,
    pub(crate) messages: Vec<Stored>,
}

/// What a connection writes. The queue holds no history, as that can be large.
#[derive(Debug)]
pub(crate) enum Out {
    Replay(Replay),
    Stored(Stored),
    /// An ephemeral frame or one of the WebSocket protocol
    Plain(Message),
    /// The server has stored a frame of this client under this number
    Receipt(u64),
    /// Nothing follows
    End,
}

/// One connection of a user.
#[derive(Debug, Clone)]
pub(crate) struct Client {
    /// The number of the connection
    pub(crate) session: u64,
    pub(crate) queue: Sender<Out>,
    /// Ends the connection even if its queue is full
    pub(crate) kick: Arc<Notify>,
}

/// Whether the server keeps a frame in the channel history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// Relayed and kept in history.
    Stored,
    /// Relayed only. Never kept, and dropped for receivers that lag behind.
    Ephemeral,
}

/// Events carry the user, the channel and the connection.
#[derive(Debug)]
pub(crate) enum WsEvent {
    Init(u64, u64, Client, Option<Position>, oneshot::Sender<()>),
    Msg(u64, u64, u64, Message, Delivery),
    Logoff(u64, u64, u64),
}
