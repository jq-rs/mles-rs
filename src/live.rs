/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/.
 *
 *  Copyright (C) 2026  Mles developers
 */

//! A server for the tests of clients, such as MlesTalk. It has the WebSocket and file routes of
//! the real one, but no TLS, and stands in for zkLicensing itself. Runs until it is stopped:
//!
//! ```sh
//! cargo test --lib live::serve -- --ignored
//! ```
//!
//! It listens at 127.0.0.1:18080, or at the port in `MLES_LIVE_PORT`.

use crate::{FilesConfig, files, websocket};
use serde_json::json;
use std::collections::HashMap;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use warp::Filter;

/// The hash of the only valid license, whose passphrase is "correct horse battery staple".
const LICENSE_HASH: &str =
    "18257197689532247747502859100373245076347553440472967340348192181050754658709";
/// Any valid address does.
const LICENSE_APP: &str = "B62qr9CnY6jz2Zu9fXF347yvArXHyDrEY3v6WLWMeNaPpKx95GaL24U";

#[tokio::test]
#[ignore = "runs until it is stopped"]
async fn serve() {
    let port = std::env::var("MLES_LIVE_PORT").map_or(18080, |p| p.parse().unwrap());
    let dir = tempfile::tempdir().unwrap();

    let (tx, rx) = mpsc::channel(16);
    websocket::spawn_event_loop(ReceiverStream::new(rx), 200);
    let config = FilesConfig {
        dir: dir.path().into(),
        license_apps: vec![LICENSE_APP.into()],
        license_verify: format!("http://127.0.0.1:{port}/verify"),
        license_network: "devnet".into(),
        quota: 1 << 30,
        total: 1 << 32,
        days: 30,
    };
    let files = files::Files::open(config, &["127.0.0.1".into()]).unwrap();
    let verify = warp::path!("verify")
        .and(warp::query::<HashMap<String, String>>())
        .map(|query: HashMap<String, String>| {
            warp::reply::json(&json!({
                "valid": query.get("licenseHash").is_some_and(|h| h == LICENSE_HASH),
                "expiresAt": "2030-01-02T03:04:05.000Z",
            }))
        });
    let routes = websocket::create_ws_handler(tx)
        .or(verify)
        .or(files::create_file_routes(files))
        .or(warp::path::end().map(|| "Mles for tests"));
    warp::serve(routes).run(([127, 0, 0, 1], port)).await;
}
