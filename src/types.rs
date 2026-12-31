/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/.
 *
 *  Copyright (C) 2023-2025  Mles developers
 */
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::SystemTime;
use tokio::sync::mpsc::Sender;
use tokio::sync::oneshot;
use warp::ws::Message;

#[derive(Serialize, Deserialize, Hash)]
pub(crate) struct MlesHeader {
    pub(crate) uid: String,
    pub(crate) channel: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) auth: Option<String>,
}

pub(crate) struct ChannelInfo {
    pub(crate) messages: VecDeque<Message>,
    pub(crate) last_activity: SystemTime,
}

/// Whether the server keeps a frame in the channel history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// Relayed and kept in history.
    Stored,
    /// Relayed only. Never kept, and dropped for receivers that lag behind.
    Ephemeral,
}

/// Events carry the user, the channel and, where a user may have several
/// connections, the number of the connection.
#[derive(Debug)]
pub(crate) enum WsEvent {
    Init(
        u64,
        u64,
        Sender<Option<Result<Message, warp::Error>>>,
        oneshot::Sender<()>,
        u64,
    ),
    Msg(u64, u64, Message, Delivery),
    Logoff(u64, u64, u64),
}

