/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/.
 *
 *  Copyright (C) 2026  Mles developers
 */

//! Encrypted files for owners of a zkLicensing license, see docs/mles-v3.md.
//!
//! The server knows the size of a part and the license that uploaded it, but
//! not what it is. Its name is random and only given to those who may read it.

use crate::ownership::PublicKey;
use aws_lc_rs::{digest, hmac, rand};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use warp::Filter;
use warp::filters::BoxedFilter;
use warp::http::{HeaderMap, Method, Response, StatusCode, Uri};
use warp::path::Tail;

/// Largest part of a file.
pub(crate) const MAX_PART: u64 = 4 << 20;
const MAX_LOGIN: u64 = 4096;
const SESSION: Duration = Duration::from_secs(60 * 60);
const CHALLENGE: Duration = Duration::from_secs(5 * 60);
const CLEANUP: Duration = Duration::from_secs(60 * 60);
const LICENSE_TIMEOUT: Duration = Duration::from_secs(20);
/// License checks reach out to another service, so only a few at a time.
const LICENSE_CHECKS: usize = 4;
const MAX_ANSWER: usize = 64 * 1024;
/// Even an empty part takes some room, so that nobody can store endless names.
const MIN_SIZE: u64 = 16 * 1024;

const VERSION: u8 = 1;
/// Version, license and the hash of the claim key, before the data.
const HEAD: usize = 1 + 32 + 32;
const CLAIM_HASH: &str = "mles-claim-hash";
const CLAIM_KEY: &str = "mles-claim-key";
const CLAIMANT: &str = "mles-claimant";

type Id = [u8; 32];
type HttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// Configuration of the file storage
#[derive(Debug, Clone)]
pub struct FilesConfig {
    /// Where the files are kept
    pub dir: PathBuf,
    /// zkApp addresses of the zkLicensing apps whose licenses are accepted,
    /// the current one first
    pub license_apps: Vec<String>,
    /// `GET /verify` of zkLicensing, or of a verify service of your own. The
    /// devices of a license are at `/license/<app>/<hash>` below it.
    pub license_verify: String,
    /// `mainnet` or `devnet`
    pub license_network: String,
    /// Bytes that one license can keep here
    pub quota: u64,
    /// Bytes of all files together
    pub total: u64,
    /// Files are deleted when this old
    pub days: u64,
}

struct Entry {
    license: Id,
    size: u64,
    created: SystemTime,
    /// Set if the part can be claimed
    claim_hash: Option<Id>,
    /// Who claimed it. The data is gone, but this is remembered.
    claimed: Option<Id>,
}

pub(crate) struct Files {
    config: FilesConfig,
    /// Without ports
    domains: Vec<String>,
    apps: Vec<PublicKey>,
    /// Makes challenges and session tokens
    secret: hmac::Key,
    index: Mutex<HashMap<Id, Entry>>,
    client: HttpClient,
    checks: Semaphore,
}

/// An error with a code for the client.
struct Fail(StatusCode, &'static str);

type Answer = Result<Response<Bytes>, Fail>;

const BAD: Fail = Fail(StatusCode::BAD_REQUEST, "bad-request");
const GONE: Fail = Fail(StatusCode::NOT_FOUND, "not-found");
const BROKEN: Fail = Fail(StatusCode::INTERNAL_SERVER_ERROR, "server");
const NO_SESSION: Fail = Fail(StatusCode::UNAUTHORIZED, "session");
const NO_LICENSE: Fail = Fail(StatusCode::PAYMENT_REQUIRED, "license");
const NO_CHECK: Fail = Fail(StatusCode::SERVICE_UNAVAILABLE, "license-check");
const FULL: Fail = Fail(StatusCode::INSUFFICIENT_STORAGE, "full");
const QUOTA: Fail = Fail(StatusCode::INSUFFICIENT_STORAGE, "quota");
const EXISTS: Fail = Fail(StatusCode::CONFLICT, "exists");
const CLAIMED: Fail = Fail(StatusCode::CONFLICT, "claimed");

impl From<io::Error> for Fail {
    fn from(err: io::Error) -> Self {
        log::warn!("File storage: {err}");
        BROKEN
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Info<'a> {
    license_apps: &'a [String],
    license_network: &'a str,
    challenge: String,
    max_part: u64,
    quota: u64,
    days: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Login {
    license_app: String,
    public_key: String,
    challenge: String,
    signature: String,
    /// The key of the device, and its signature like the one of the owner
    device_key: Option<String>,
    device_signature: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Session {
    token: String,
    seconds: u64,
    #[serde(flatten)]
    license: License,
}

/// The license is good, but this device is not one of its devices.
#[derive(Serialize)]
struct NoDevice {
    error: &'static str,
    #[serde(flatten)]
    license: License,
}

/// What a client is told about its license.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct License {
    #[serde(skip_serializing_if = "Option::is_none")]
    license_expires: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    devices: Option<Devices>,
}

/// The devices of a license that has a limit for them. A client needs all of
/// this to sign a change.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Devices {
    license_app: String,
    cap: u32,
    expiry_slot: u64,
    current_slot: u64,
    slots: Vec<Slot>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Slot {
    slot_index: u32,
    /// "0" if it is free
    device_commitment: String,
    bound_at_slot: u64,
    freed_at_slot: u64,
    /// For people, such as "Silent Otter"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

/// The license as it is on the chain.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    found: bool,
    #[serde(default)]
    expiry_slot: u64,
    #[serde(default)]
    device_cap: u32,
    #[serde(default)]
    devices: Vec<Option<Slot>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Verified {
    valid: bool,
    /// ISO 8601. Anything else is not worth refusing a valid license for.
    #[serde(default)]
    expires_at: serde_json::Value,
    #[serde(default)]
    current_slot: u64,
}

impl Files {
    pub(crate) fn open(config: FilesConfig, domains: &[String]) -> io::Result<Arc<Self>> {
        let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, what);
        let apps = config
            .license_apps
            .iter()
            .map(|a| PublicKey::from_base58(a));
        let apps: Vec<_> = apps
            .collect::<Option<_>>()
            .ok_or_else(|| invalid("invalid license app address"))?;
        if apps.is_empty() {
            return Err(invalid("file storage needs a license app"));
        }
        if config.license_verify.parse::<Uri>().is_err() {
            return Err(invalid("invalid license verify address"));
        }
        std::fs::create_dir_all(&config.dir)?;
        let index = load(&config.dir)?;
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(rustls_provider())
            .map_err(io::Error::other)?
            .https_or_http()
            .enable_http1()
            .build();
        let files = Arc::new(Files {
            config,
            domains: domains.iter().map(|d| host_name(d)).collect(),
            apps,
            secret: hmac::Key::new(hmac::HMAC_SHA256, &random()),
            index: Mutex::new(index),
            client: Client::builder(TokioExecutor::new()).build(connector),
            checks: Semaphore::new(LICENSE_CHECKS),
        });
        files.clean();
        Ok(files)
    }

    pub(crate) fn spawn_cleanup(self: &Arc<Self>) {
        let files = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(CLEANUP);
            loop {
                interval.tick().await;
                let files = files.clone();
                let _ = tokio::task::spawn_blocking(move || files.clean()).await;
            }
        });
    }

    /// Deletes what is too old. Claims are remembered as long again, so that
    /// asking who claimed a part never depends on when it was uploaded.
    fn clean(&self) {
        let days = Duration::from_secs(self.config.days * 24 * 60 * 60);
        let old: Vec<Id> = {
            let index = self.index();
            let is_old = |e: &Entry| {
                let age = e.created.elapsed().unwrap_or_default();
                age > if e.claimed.is_some() { days * 2 } else { days }
            };
            index
                .iter()
                .filter(|(_, e)| is_old(e))
                .map(|(id, _)| *id)
                .collect()
        };
        for id in old {
            // The file first: if that fails, we try again later
            if let Err(err) = std::fs::remove_file(self.path(&id)) {
                log::warn!("Deleting an old file: {err}");
                continue;
            }
            self.index().remove(&id);
        }
    }

    fn index(&self) -> MutexGuard<'_, HashMap<Id, Entry>> {
        self.index.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn path(&self, id: &Id) -> PathBuf {
        self.config.dir.join(hex(id))
    }

    fn info(&self) -> Answer {
        let info = Info {
            license_apps: &self.config.license_apps,
            license_network: &self.config.license_network,
            challenge: self.token(CHALLENGE, &[0; 32]),
            max_part: MAX_PART,
            quota: self.config.quota,
            days: self.config.days,
        };
        json(StatusCode::OK, &info)
    }

    /// `expiry || content || mac`. Challenges have zeros as their content.
    fn token(&self, life: Duration, content: &Id) -> String {
        let expiry = now() + life.as_secs();
        let body = [&expiry.to_be_bytes()[..], content].concat();
        let mac = hmac::sign(&self.secret, &body);
        hex(&[&body[..], mac.as_ref()].concat())
    }

    fn read_token(&self, token: &str) -> Option<Id> {
        let b: [u8; 72] = unhex(token)?;
        let (body, mac) = b.split_at(40);
        hmac::verify(&self.secret, body, mac).ok()?;
        let expiry = u64::from_be_bytes(body[..8].try_into().ok()?);
        (expiry > now()).then(|| body[8..].try_into().expect("32 bytes"))
    }

    /// The license of a valid session.
    fn session(&self, headers: &HeaderMap) -> Option<Id> {
        let bearer = headers.get("authorization")?.to_str().ok()?;
        let license = self.read_token(bearer.strip_prefix("Bearer ")?)?;
        (license != [0; 32]).then_some(license)
    }

    async fn login(&self, headers: &HeaderMap, body: &[u8]) -> Answer {
        let login: Login = serde_json::from_slice(body).map_err(|_| BAD)?;
        // The signature names the host, so that no other server can use it here
        let host = headers.get("host").and_then(|h| h.to_str().ok());
        let host = host_name(host.ok_or(BAD)?);
        if !self.domains.contains(&host) {
            return Err(BAD);
        }
        if self.read_token(&login.challenge) != Some([0; 32]) {
            return Err(NO_SESSION);
        }
        let position = |a: &String| *a == login.license_app;
        let app = self.config.license_apps.iter().position(position);
        let app = &self.apps[app.ok_or(NO_LICENSE)?];
        let owner = PublicKey::from_base58(&login.public_key).ok_or(BAD)?;
        let nonce = nonce(&host, &login.challenge);
        if !owner.verify(app, &nonce, &login.signature) {
            return Err(NO_LICENSE);
        }
        let license = owner.license_hash();
        let verified = self.check_license(&login.license_app, &license).await?;
        if !verified.valid {
            return Err(NO_LICENSE);
        }
        let expires = verified.expires_at.as_str().filter(|s| s.len() <= 40);
        let current = verified.current_slot;
        let devices = self.devices(&login.license_app, &license, current).await?;
        let told = License {
            license_expires: expires.map(String::from),
            devices,
        };
        if let Some(devices) = &told.devices {
            let device = login.device_key.as_deref();
            let device = device.and_then(PublicKey::from_base58);
            let signature = login.device_signature.as_deref().unwrap_or_default();
            let device = device.filter(|d| d.verify(app, &nonce, signature));
            let device = device.map(|d| d.license_hash());
            let mut slots = devices.slots.iter();
            if !slots.any(|s| Some(&s.device_commitment) == device.as_ref()) {
                let refusal = NoDevice {
                    error: "device",
                    license: told,
                };
                return json(StatusCode::FORBIDDEN, &refusal);
            }
        }
        let session = Session {
            token: self.token(SESSION, &sha256(&[license.as_bytes()])),
            seconds: SESSION.as_secs(),
            license: told,
        };
        json(StatusCode::OK, &session)
    }

    /// The devices of a valid license, or `None` if it has no limit for them.
    async fn devices(&self, app: &str, hash: &str, current: u64) -> Result<Option<Devices>, Fail> {
        // When the vendor's app moves to a new address, its licenses move along
        // and only change there
        let live = &*self.config.license_apps[0];
        let mut found = None;
        for app in [live, app] {
            let base = self.config.license_verify.trim_end_matches('/');
            let network = &self.config.license_network;
            let uri = format!("{base}/license/{app}/{hash}?network={network}");
            let record: Record = self.ask(&uri).await?;
            if record.found {
                found = Some((app, record));
                break;
            }
        }
        // It was valid a moment ago
        let (app, record) = found.ok_or(NO_CHECK)?;
        Ok((record.device_cap > 0).then(|| Devices {
            license_app: app.into(),
            cap: record.device_cap,
            expiry_slot: record.expiry_slot,
            current_slot: current,
            slots: record.devices.into_iter().flatten().collect(),
        }))
    }

    async fn check_license(&self, app: &str, license: &str) -> Result<Verified, Fail> {
        // Both are checked base58 and decimal, so nothing needs escaping
        let uri = format!(
            "{}?licenseHash={license}&zkAppAddress={app}&network={}",
            self.config.license_verify, self.config.license_network
        );
        self.ask(&uri).await
    }

    async fn ask<T: DeserializeOwned>(&self, uri: &str) -> Result<T, Fail> {
        let ask = async {
            let _permit = self.checks.acquire().await.ok()?;
            let answer = self.client.get(uri.parse().ok()?).await;
            let answer = answer
                .inspect_err(|e| log::warn!("License check: {e}"))
                .ok()?;
            let status = answer.status();
            let body = Limited::new(answer.into_body(), MAX_ANSWER);
            let body = body.collect().await.ok()?.to_bytes();
            if !status.is_success() {
                log::warn!("License check: {status}");
                return None;
            }
            serde_json::from_slice(&body).ok()
        };
        match tokio::time::timeout(LICENSE_TIMEOUT, ask).await {
            Ok(Some(v)) => Ok(v),
            _ => Err(NO_CHECK),
        }
    }

    async fn put(&self, id: Id, headers: &HeaderMap, body: Bytes) -> Answer {
        let license = self.session(headers).ok_or(NO_SESSION)?;
        let claim_hash = match headers.get(CLAIM_HASH) {
            Some(h) => Some(h.to_str().ok().and_then(unhex).ok_or(BAD)?),
            None => None,
        };
        if body.is_empty() {
            return Err(BAD);
        }
        let size = (body.len() as u64).max(MIN_SIZE);
        {
            // Reserves the name and the space while the file is written
            let mut index = self.index();
            if index.contains_key(&id) {
                return Err(EXISTS);
            }
            let sum = |of: Option<Id>| -> u64 {
                let counts = |e: &&Entry| of.is_none_or(|l| e.license == l);
                index.values().filter(counts).map(|e| e.size).sum()
            };
            if sum(None) + size > self.config.total {
                return Err(FULL);
            }
            if sum(Some(license)) + size > self.config.quota {
                return Err(QUOTA);
            }
            index.insert(
                id,
                Entry {
                    license,
                    size,
                    created: SystemTime::now(),
                    claim_hash,
                    claimed: None,
                },
            );
        }
        // An abandoned request drops this, and with it the reservation
        let mut reserved = Reserved {
            files: self,
            id: Some(id),
        };
        let head = head(VERSION, &license, &claim_hash.unwrap_or_default());
        write(self.path(&id), [&head[..], &body].concat()).await?;
        reserved.id = None;
        reply(StatusCode::CREATED, Bytes::new())
    }

    async fn get(&self, id: Id) -> Answer {
        match self.index().get(&id) {
            None => return Err(GONE),
            Some(e) if e.claimed.is_some() => return Err(CLAIMED),
            Some(_) => {}
        }
        let data = tokio::fs::read(self.path(&id)).await.map_err(|_| GONE)?;
        if data.len() < HEAD {
            return Err(GONE);
        }
        reply(StatusCode::OK, Bytes::from(data).slice(HEAD..))
    }

    /// Deletes a part for one claimant only. Asking again gives the same
    /// answer, so that a lost reply does no harm.
    async fn claim(&self, id: Id, headers: &HeaderMap) -> Answer {
        let value = |name| headers.get(name)?.to_str().ok().and_then(unhex);
        let key: Id = value(CLAIM_KEY).ok_or(BAD)?;
        let claimant: Id = value(CLAIMANT).ok_or(BAD)?;
        let license = {
            let mut index = self.index();
            let entry = index.get_mut(&id).ok_or(GONE)?;
            if entry.claim_hash != Some(sha256(&[&key])) {
                return Err(Fail(StatusCode::FORBIDDEN, "claim-key"));
            }
            match entry.claimed {
                Some(c) if c != claimant => return Err(CLAIMED),
                // Also when repeated, as writing it may have failed
                _ => entry.claimed = Some(claimant),
            }
            entry.size = MIN_SIZE;
            entry.license
        };
        // Must be on the disk before anyone acts on it
        let head = head(VERSION | CLAIMED_FLAG, &license, &sha256(&[&key]));
        write(self.path(&id), [&head[..], &claimant].concat()).await?;
        reply(StatusCode::NO_CONTENT, Bytes::new())
    }

    async fn handle(&self, method: Method, path: &str, headers: HeaderMap, body: Bytes) -> Answer {
        match (method, path) {
            (Method::GET, "") => self.info(),
            (Method::POST, "session") => self.login(&headers, &body).await,
            (method, id) => {
                let id = unhex(id).ok_or(GONE)?;
                match method {
                    Method::PUT => self.put(id, &headers, body).await,
                    Method::GET => self.get(id).await,
                    Method::DELETE => self.claim(id, &headers).await,
                    _ => Err(Fail(StatusCode::METHOD_NOT_ALLOWED, "method")),
                }
            }
        }
    }
}

struct Reserved<'a> {
    files: &'a Files,
    id: Option<Id>,
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.files.index().remove(&id);
        }
    }
}

const CLAIMED_FLAG: u8 = 0x80;

fn head(version: u8, license: &Id, claim_hash: &Id) -> [u8; HEAD] {
    let mut head = [version; HEAD];
    head[1..33].copy_from_slice(license);
    head[33..].copy_from_slice(claim_hash);
    head
}

/// Writes the whole file or nothing, also if the machine loses power.
async fn write(path: PathBuf, data: Vec<u8>) -> io::Result<()> {
    // Not cancelled with the request, so that it never stops half way
    let task = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let part = path.with_extension("part");
        let mut file = std::fs::File::create(&part)?;
        file.write_all(&data)?;
        file.sync_all()?;
        std::fs::rename(&part, &path)?;
        std::fs::File::open(path.parent().expect("it is in a directory"))?.sync_all()
    });
    task.await.map_err(io::Error::other)?
}

/// Reads which files there are.
fn load(dir: &PathBuf) -> io::Result<HashMap<Id, Entry>> {
    use std::io::Read;
    let mut index = HashMap::new();
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name();
        let Some(name) = name.to_str() else { continue };
        if name
            .strip_suffix(".part")
            .is_some_and(|n| unhex::<32>(n).is_some())
        {
            // Left from a crash
            std::fs::remove_file(item.path())?;
            continue;
        }
        let Some(id) = unhex(name) else { continue };
        let meta = item.metadata()?;
        let mut head = [0; HEAD];
        let mut file = std::fs::File::open(item.path())?;
        if file.read_exact(&mut head).is_err() || head[0] & !CLAIMED_FLAG != VERSION {
            log::warn!("Skipping a damaged file: {name}");
            continue;
        }
        let mut claimed = None;
        if head[0] & CLAIMED_FLAG != 0 {
            let mut claimant = [0; 32];
            file.read_exact(&mut claimant)?;
            claimed = Some(claimant);
        }
        let claim_hash: Id = head[33..].try_into().expect("32 bytes");
        index.insert(
            id,
            Entry {
                license: head[1..33].try_into().expect("32 bytes"),
                size: (meta.len() - HEAD as u64).max(MIN_SIZE),
                created: meta.modified()?,
                claim_hash: (claim_hash != [0; 32]).then_some(claim_hash),
                claimed,
            },
        );
    }
    Ok(index)
}

fn rustls_provider() -> tokio_rustls::rustls::crypto::CryptoProvider {
    tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn random() -> Id {
    let mut b = [0; 32];
    // Continuing without randomness would be unsafe
    rand::fill(&mut b).expect("system randomness is unavailable");
    b
}

fn sha256(parts: &[&[u8]]) -> Id {
    let mut h = digest::Context::new(&digest::SHA256);
    parts.iter().for_each(|p| h.update(p));
    h.finish().as_ref().try_into().expect("32 bytes")
}

/// What the owner signs. The app computes the same.
fn nonce(host: &str, challenge: &str) -> [u8; 31] {
    let parts = [
        &b"Mles v3 files\0"[..],
        host.as_bytes(),
        &[0],
        challenge.as_bytes(),
    ];
    sha256(&parts)[..31].try_into().expect("31 bytes")
}

/// Lower case and without a port.
fn host_name(host: &str) -> String {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    name.to_ascii_lowercase()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lower case only, so that every file has one name.
fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    let s = s.as_bytes();
    if s.len() != 2 * N {
        return None;
    }
    let mut out = [0; N];
    for (o, d) in out.iter_mut().zip(s.chunks_exact(2)) {
        *o = digit(d[0])? << 4 | digit(d[1])?;
    }
    Some(out)
}

fn reply(status: StatusCode, body: Bytes) -> Answer {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/octet-stream")
        .header("Cache-Control", "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .body(body)
        .map_err(|_| BROKEN)
}

fn json(status: StatusCode, value: &impl Serialize) -> Answer {
    let body = serde_json::to_vec(value).map_err(|_| BROKEN)?;
    let mut reply = reply(status, body.into())?;
    let json = "application/json".parse().map_err(|_| BROKEN)?;
    reply.headers_mut().insert("Content-Type", json);
    Ok(reply)
}

/// Everything under `/mles/v3/files`.
pub(crate) fn create_file_routes(files: Arc<Files>) -> BoxedFilter<(Box<dyn warp::Reply>,)> {
    let refusing = files.clone();
    let base = warp::path("mles")
        .and(warp::path("v3"))
        .and(warp::path("files"))
        .and(warp::path::tail());
    let no_body = warp::any()
        .and(warp::get().or(warp::delete()).unify())
        .map(Bytes::new);
    // Only a session may send much, so check it before reading
    let sessions = files.clone();
    let has_session = warp::header::headers_cloned()
        .and_then(move |headers: HeaderMap| {
            let known = sessions.session(&headers).is_some();
            async move { if known { Ok(()) } else { Err(warp::reject()) } }
        })
        .untuple_one();
    let part = warp::put()
        .and(has_session)
        .and(warp::body::content_length_limit(MAX_PART));
    let login = warp::post().and(warp::body::content_length_limit(MAX_LOGIN));
    let body = part.or(login).unify().and(warp::body::bytes());
    let handled = base
        .and(warp::method())
        .and(warp::header::headers_cloned())
        .and(no_body.or(body).unify())
        .then(
            move |tail: Tail, method: Method, headers: HeaderMap, body: Bytes| {
                let files = files.clone();
                async move {
                    let answer = files.handle(method, tail.as_str(), headers, body).await;
                    answer.unwrap_or_else(error)
                }
            },
        );
    // Without this the web root would answer
    let refused = base
        .and(warp::method())
        .and(warp::header::headers_cloned())
        .map(move |_: Tail, method: Method, headers: HeaderMap| {
            error(match method {
                Method::PUT if refusing.session(&headers).is_none() => NO_SESSION,
                Method::PUT | Method::POST => Fail(StatusCode::PAYLOAD_TOO_LARGE, "size"),
                _ => Fail(StatusCode::METHOD_NOT_ALLOWED, "method"),
            })
        });
    handled
        .or(refused)
        .unify()
        .map(|r| Box::new(r) as Box<dyn warp::Reply>)
        .boxed()
}

fn error(Fail(status, code): Fail) -> Response<Bytes> {
    let mut reply = Response::new(Bytes::from(format!("{{\"error\":\"{code}\"}}")));
    *reply.status_mut() = status;
    let json = "application/json".parse().expect("valid header");
    reply.headers_mut().insert("Content-Type", json);
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ownership::{public_key, sign};
    use pasta_curves::pallas::Scalar;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const APP: &str = "B62qr9CnY6jz2Zu9fXF347yvArXHyDrEY3v6WLWMeNaPpKx95GaL24U";
    /// Where the vendor's app moved to
    const LIVE_APP: &str = "B62qkungXG24iyTgYUy8SyeWNdwQqUNFEBkM77hKFfaXgwKz2unMScj";
    const HOST: &str = "mles.test";
    const EXPIRES: &str = "2027-01-31T12:00:00.000Z";

    /// Accepts one license, as a verify service would. Its devices are limited
    /// if it has `devices`, which are under the first address only.
    async fn verifier(
        good: String,
        asked: Arc<AtomicUsize>,
        devices: Option<serde_json::Value>,
    ) -> String {
        let hash = good.clone();
        let record = warp::path!("verify" / "license" / String / String)
            .and(warp::query::<HashMap<String, String>>())
            .map(move |app, license, q: HashMap<String, String>| {
                assert_eq!((&license, &*q["network"]), (&hash, "devnet"));
                let record = match &devices {
                    None => serde_json::json!({"found": app == APP}),
                    Some(devices) => serde_json::json!({
                        "found": app == LIVE_APP,
                        "expirySlot": 9000,
                        "deviceCap": 3,
                        "devices": devices,
                    }),
                };
                warp::reply::json(&record)
            });
        let verify = warp::path!("verify")
            .and(warp::query::<HashMap<String, String>>())
            .map(move |q: HashMap<String, String>| {
                asked.fetch_add(1, Ordering::SeqCst);
                assert_eq!((&*q["zkAppAddress"], &*q["network"]), (APP, "devnet"));
                let valid = q["licenseHash"] == good;
                warp::reply::json(&serde_json::json!({
                    "valid": valid,
                    "expiresAt": EXPIRES,
                    "currentSlot": 8000,
                }))
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(warp::serve(verify.or(record)).incoming(listener).run());
        format!("http://{addr}/verify")
    }

    struct Test {
        files: Arc<Files>,
        routes: BoxedFilter<(Box<dyn warp::Reply>,)>,
        dir: tempfile::TempDir,
    }

    type Reply = Response<Bytes>;

    impl Test {
        async fn new(quota: u64) -> Self {
            let good = public_key(&Scalar::from(42)).unwrap().license_hash();
            let url = verifier(good, Arc::default(), None).await;
            Self::with(url, quota)
        }

        /// With a license that has a place for three devices.
        async fn with_devices(devices: serde_json::Value) -> Self {
            let good = public_key(&Scalar::from(42)).unwrap().license_hash();
            let url = verifier(good, Arc::default(), Some(devices)).await;
            let dir = tempfile::tempdir().unwrap();
            let mut config = config(dir.path().into(), url, 1 << 30);
            config.license_apps.insert(0, LIVE_APP.into());
            let files = Files::open(config, &[HOST.into()]).unwrap();
            let routes = create_file_routes(files.clone());
            Test { files, routes, dir }
        }

        fn with(license_verify: String, quota: u64) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let files = Files::open(
                config(dir.path().into(), license_verify, quota),
                &[HOST.into()],
            );
            let files = files.unwrap();
            let routes = create_file_routes(files.clone());
            Test { files, routes, dir }
        }

        fn request(&self, method: &str, path: &str) -> warp::test::RequestBuilder {
            warp::test::request()
                .method(method)
                .path(&format!("/mles/v3/files/{path}"))
                .header("host", format!("{HOST}:8443"))
        }

        async fn login(&self, secret: u64, signed_host: &str) -> Reply {
            self.login_from(None, secret, signed_host).await
        }

        /// `device` has the secret of the claimed device and of the signing one.
        async fn login_from(
            &self,
            device: Option<(u64, u64)>,
            secret: u64,
            signed_host: &str,
        ) -> Reply {
            let info = self.request("GET", "").reply(&self.routes).await;
            let info: serde_json::Value = serde_json::from_slice(info.body()).unwrap();
            let challenge = info["challenge"].as_str().unwrap();
            let secret = Scalar::from(secret);
            let app = PublicKey::from_base58(APP).unwrap();
            let nonce = nonce(signed_host, challenge);
            let signature = sign(&secret, &app, &nonce, Scalar::from(77)).unwrap();
            let mut login = serde_json::json!({
                "licenseApp": APP,
                "publicKey": public_key(&secret).unwrap().to_base58(),
                "challenge": challenge,
                "signature": signature,
            });
            if let Some((claimed, signing)) = device {
                let key = public_key(&Scalar::from(claimed)).unwrap().to_base58();
                let signature = sign(&Scalar::from(signing), &app, &nonce, Scalar::from(78));
                login["deviceKey"] = key.into();
                login["deviceSignature"] = signature.into();
            }
            let request = self.request("POST", "session");
            request.body(login.to_string()).reply(&self.routes).await
        }

        async fn token(&self) -> String {
            let session = self.login(42, HOST).await;
            assert_eq!(session.status(), 200);
            let session: serde_json::Value = serde_json::from_slice(session.body()).unwrap();
            assert_eq!(session["licenseExpires"], EXPIRES);
            format!("Bearer {}", session["token"].as_str().unwrap())
        }

        async fn put(&self, token: &str, id: u8, data: &[u8], claim: Option<Id>) -> Reply {
            let mut request = self.request("PUT", &hex(&[id; 32]));
            request = request.header("authorization", token);
            if let Some(key) = claim {
                request = request.header(CLAIM_HASH, hex(&sha256(&[&key])));
            }
            request.body(data).reply(&self.routes).await
        }

        async fn get(&self, id: u8) -> Reply {
            let request = self.request("GET", &hex(&[id; 32]));
            request.reply(&self.routes).await
        }

        async fn claim(&self, id: u8, key: Id, claimant: Id) -> u16 {
            let request = self.request("DELETE", &hex(&[id; 32]));
            let request = request.header(CLAIM_KEY, hex(&key));
            let request = request.header(CLAIMANT, hex(&claimant));
            request.reply(&self.routes).await.status().as_u16()
        }
    }

    fn config(dir: PathBuf, license_verify: String, quota: u64) -> FilesConfig {
        FilesConfig {
            dir,
            license_apps: vec![APP.into()],
            license_verify,
            license_network: "devnet".into(),
            quota,
            total: 1 << 30,
            days: 30,
        }
    }

    fn code(reply: &Reply) -> (u16, String) {
        let v: serde_json::Value = serde_json::from_slice(reply.body()).unwrap();
        (reply.status().as_u16(), v["error"].as_str().unwrap().into())
    }

    /// Vectors made with the zklicensing SDK and o1js.
    #[test]
    fn accepts_signatures_of_zklicensing() {
        let vectors = include_str!("../tests/data/zklicensing-ownership.json");
        let vectors: Vec<HashMap<String, String>> = serde_json::from_str(vectors).unwrap();
        for v in vectors {
            let owner = PublicKey::from_base58(&v["publicKey"]).unwrap();
            let app = PublicKey::from_base58(&v["app"]).unwrap();
            assert_eq!(owner.license_hash(), v["licenseHash"]);
            let mut nonce = [0u8; 31];
            for d in v["nonce"].bytes() {
                let mut carry = u32::from(d - b'0');
                for b in &mut nonce {
                    let n = u32::from(*b) * 10 + carry;
                    *b = n as u8;
                    carry = n >> 8;
                }
            }
            assert!(owner.verify(&app, &nonce, &v["signature"]));
            nonce[0] ^= 1;
            assert!(!owner.verify(&app, &nonce, &v["signature"]));
        }
    }

    #[tokio::test]
    async fn only_license_owners_upload_and_anyone_with_the_name_reads() {
        let t = Test::new(1 << 30).await;
        let token = t.token().await;
        let data = vec![7; MAX_PART as usize];
        assert_eq!(t.put(&token, 1, &data, None).await.status(), 201);
        assert_eq!(t.get(1).await.body()[..], data);
        assert_eq!(code(&t.get(2).await), (404, "not-found".into()));
        let again = t.put(&token, 1, b"other", None).await;
        assert_eq!(code(&again), (409, "exists".into()));
        let large = vec![7; MAX_PART as usize + 1];
        assert_eq!(
            code(&t.put(&token, 2, &large, None).await),
            (413, "size".into())
        );

        // A challenge is signed by the same key, but is no session
        let info = t.request("GET", "").reply(&t.routes).await;
        let info: serde_json::Value = serde_json::from_slice(info.body()).unwrap();
        let challenge = format!("Bearer {}", info["challenge"].as_str().unwrap());
        for bad in [
            "",
            "Bearer 00",
            &token.replace("Bearer", "Basic"),
            &challenge,
        ] {
            // The large one is refused before it is read
            for data in [b"x", &large[..]] {
                let refused = t.put(bad, 3, data, None).await;
                assert_eq!(code(&refused), (401, "session".into()));
            }
        }
    }

    #[test]
    fn a_license_without_a_date_is_fine() {
        for (date, text) in [
            ("", None),
            (r#","expiresAt":null"#, None),
            (r#","expiresAt":5"#, None),
        ] {
            let v: Verified = serde_json::from_str(&format!(r#"{{"valid":true{date}}}"#)).unwrap();
            assert_eq!((v.valid, v.expires_at.as_str()), (true, text));
        }
    }

    #[tokio::test]
    async fn refuses_logins_without_a_license() {
        let t = Test::new(1 << 30).await;
        // A key that owns no license
        assert_eq!(code(&t.login(43, HOST).await), (402, "license".into()));
        // An answer meant for another server
        assert_eq!(
            code(&t.login(42, "evil.test").await),
            (402, "license".into())
        );
        let bad = t
            .request("POST", "session")
            .body("{}")
            .reply(&t.routes)
            .await;
        assert_eq!(code(&bad), (400, "bad-request".into()));
        // Not the owner's fault
        let t = Test::with("http://127.0.0.1:1/verify".into(), 1 << 30);
        assert_eq!(
            code(&t.login(42, HOST).await),
            (503, "license-check".into())
        );
    }

    #[tokio::test]
    async fn only_devices_of_the_license_upload() {
        let device = public_key(&Scalar::from(5)).unwrap().license_hash();
        let slot = |i, commitment: &str, bound, freed| {
            serde_json::json!({
                "slotIndex": i, "deviceCommitment": commitment,
                "boundAtSlot": bound, "freedAtSlot": freed,
            })
        };
        let mut named = slot(2, &device, 30, 0);
        named["name"] = "Silent Otter".into();
        let slots = serde_json::json!([slot(0, "0", 10, 20), null, named]);
        let t = Test::with_devices(slots).await;
        let told = serde_json::json!({
            "licenseApp": LIVE_APP, "cap": 3, "expirySlot": 9000, "currentSlot": 8000,
            "slots": [slot(0, "0", 10, 20), named],
        });

        let good = t.login_from(Some((5, 5)), 42, HOST).await;
        assert_eq!(good.status(), 200);
        let good: serde_json::Value = serde_json::from_slice(good.body()).unwrap();
        assert_eq!(good["devices"], told);
        let token = format!("Bearer {}", good["token"].as_str().unwrap());
        assert_eq!(t.put(&token, 1, b"x", None).await.status(), 201);

        // No device, another one, and one that only knows the public key of ours
        for device in [None, Some((6, 6)), Some((5, 6))] {
            let bad = t.login_from(device, 42, HOST).await;
            assert_eq!(code(&bad), (403, "device".into()));
            let bad: serde_json::Value = serde_json::from_slice(bad.body()).unwrap();
            assert_eq!(bad["devices"], told);
            assert_eq!(bad["licenseExpires"], EXPIRES);
            assert!(bad.get("token").is_none());
        }
        // A device alone is no license
        let bad = t.login_from(Some((5, 5)), 43, HOST).await;
        assert_eq!(code(&bad), (402, "license".into()));
    }

    #[tokio::test]
    async fn quota_counts_what_is_kept() {
        let t = Test::new(3 * MIN_SIZE).await;
        let token = t.token().await;
        let data = vec![1; 2 * MIN_SIZE as usize];
        let key = [9; 32];
        assert_eq!(t.put(&token, 1, &data, Some(key)).await.status(), 201);
        assert_eq!(
            code(&t.put(&token, 2, &data, None).await),
            (507, "quota".into())
        );
        assert_eq!(t.claim(1, key, [1; 32]).await, 204);
        assert_eq!(t.put(&token, 2, &data, None).await.status(), 201);
    }

    #[tokio::test]
    async fn exactly_one_claims_a_part_also_after_a_restart() {
        let t = Test::new(1 << 30).await;
        let token = t.token().await;
        let (key, old, new) = ([9; 32], [1; 32], [2; 32]);
        t.put(&token, 1, b"history", Some(key)).await;
        t.put(&token, 2, b"video", None).await;
        assert_eq!(t.claim(1, [8; 32], new).await, 403);
        assert_eq!(t.claim(2, key, new).await, 403);
        assert_eq!(t.claim(3, key, new).await, 404);
        assert_eq!(t.claim(1, key, new).await, 204);
        assert_eq!(
            t.claim(1, key, new).await,
            204,
            "the reply may have been lost"
        );
        assert_eq!(t.claim(1, key, old).await, 409);
        assert_eq!(code(&t.get(1).await), (409, "claimed".into()));

        std::fs::write(t.dir.path().join(format!("{}.part", hex(&[5; 32]))), "x").unwrap();
        let config = config(t.dir.path().into(), "http://127.0.0.1:1/".into(), 1 << 30);
        let files = Files::open(config, &[HOST.into()]).unwrap();
        let t = Test {
            routes: create_file_routes(files.clone()),
            files,
            dir: t.dir,
        };
        assert_eq!(t.get(2).await.body()[..], b"video"[..]);
        assert_eq!(t.claim(1, key, new).await, 204);
        assert_eq!(t.claim(1, key, old).await, 409);
        assert_eq!(std::fs::read_dir(t.dir.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn old_files_are_deleted_and_claims_kept_longer() {
        let t = Test::new(1 << 30).await;
        let token = t.token().await;
        let key = [9; 32];
        for id in 1..=3 {
            t.put(&token, id, b"x", Some(key)).await;
        }
        t.claim(2, key, [1; 32]).await;
        let days = |d: u64| SystemTime::now() - Duration::from_secs(d * 24 * 60 * 60 + 60);
        t.files.index().get_mut(&[1; 32]).unwrap().created = days(30);
        t.files.index().get_mut(&[2; 32]).unwrap().created = days(30);
        t.files.clean();
        assert_eq!(t.get(1).await.status(), 404);
        assert_eq!(t.get(2).await.status(), 409);
        assert_eq!(t.get(3).await.status(), 200);
        t.files.index().get_mut(&[2; 32]).unwrap().created = days(60);
        t.files.clean();
        assert_eq!(t.get(2).await.status(), 404);
        assert_eq!(std::fs::read_dir(t.dir.path()).unwrap().count(), 1);
    }
}
