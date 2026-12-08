//! The canister backing: blob bytes and a copy of each holding kept in the blob canister
//! (`canister/blob/blob.did`), reached over the network with the identity the canister permits.
//!
//! [`CanisterClient`] makes the Candid calls, one typed method per canister method, each bounded
//! by a deadline. [`CanisterBacking`] is the [`Backing`] on top of it: it blocks on the client
//! from Keeping's threads (`spawn_blocking`), never from a runtime worker.
//!
//! The holding key is the owner, so one owner has one record per blob, as in the database.

use std::path::Path;
use std::time::{Duration, Instant};

use candid::{CandidType, Deserialize, Nat, Principal, decode_one, encode_args, encode_one};
use ic_agent::identity::{BasicIdentity, Secp256k1Identity};
use ic_agent::{Agent, Identity};
use serde_bytes::{ByteBuf, Bytes};
use tokio::runtime::Handle;

use super::{Backing, BackingError, BackingStatus, HoldingRecord, record};
use crate::config::CanisterSettings;
use crate::hash::BlobHash;

/// How long a blob read waits for the canister's answer. A query is answered by one node without
/// consensus, in well under a second.
const FETCH_DEADLINE: Duration = Duration::from_secs(5);

/// How long a call made off the paid path may take: startup, listing every record, and each
/// write of the copy command. No packet deadline bounds them.
pub const SLOW_DEADLINE: Duration = Duration::from_secs(60);

/// Records asked for per page; the canister may send fewer.
const PAGE_LIMIT: u64 = 1000;

#[derive(CandidType, Deserialize, Debug)]
enum KeepError {
    HashMismatch,
    BadHash,
    TooLarge,
}

#[derive(CandidType, Deserialize, Debug)]
enum SetRecordError {
    BadHash,
    TooLarge,
    NotHeld,
}

#[derive(CandidType, Deserialize)]
struct CanisterRecord {
    hash: ByteBuf,
    holding_key: String,
    record: ByteBuf,
}

#[derive(CandidType, Deserialize)]
struct Page {
    records: Vec<CanisterRecord>,
    next: Option<ByteBuf>,
}

/// What the canister reports about itself.
#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct CanisterStatus {
    pub cycles: Nat,
    pub bytes_held: u64,
    pub blob_count: u64,
}

/// The blob canister's Candid interface, called with the permitted identity.
#[derive(Clone)]
pub struct CanisterClient {
    agent: Agent,
    canister: Principal,
    write_deadline: Duration,
}

impl CanisterClient {
    /// An agent for the canister in `settings`, with the identity read from its key file. A root
    /// key the operator gives is trusted as given. Otherwise a loopback network address is a local
    /// network, whose root key is fetched from it, and any other address is checked against
    /// mainnet's built-in root key.
    ///
    /// # Errors
    /// Names the setting that is wrong, or says the network cannot be reached.
    pub async fn connect(settings: &CanisterSettings) -> Result<Self, String> {
        let canister = Principal::from_text(&settings.canister_id).map_err(|e| {
            format!(
                "TOON_BLOB_CANISTER_ID: {:?} is not a canister id: {e}",
                settings.canister_id
            )
        })?;
        let url = reqwest::Url::parse(&settings.ic_url)
            .map_err(|e| format!("TOON_BLOB_IC_URL: {:?}: {e}", settings.ic_url))?;
        let identity = identity(&settings.identity_file)?;
        let agent = Agent::builder()
            .with_url(url.as_str())
            .with_boxed_identity(identity)
            .with_max_polling_time(SLOW_DEADLINE)
            .build()
            .map_err(|e| format!("TOON_BLOB_IC_URL: {e}"))?;
        if let Some(key) = &settings.root_key {
            agent.set_root_key(key.clone());
        } else if is_loopback(&url) {
            tokio::time::timeout(SLOW_DEADLINE, agent.fetch_root_key())
                .await
                .map_err(|_| format!("the network at {url} did not answer"))?
                .map_err(|e| format!("the network at {url} cannot be reached: {e}"))?;
        }
        Ok(Self {
            agent,
            canister,
            write_deadline: settings.write_deadline,
        })
    }

    /// The principal of the identity this client calls with.
    ///
    /// # Errors
    /// Fails if the identity has no principal.
    pub fn caller(&self) -> Result<Principal, String> {
        self.agent.get_principal()
    }

    async fn update(
        &self,
        method: &str,
        arg: Vec<u8>,
        deadline: Duration,
    ) -> Result<Vec<u8>, BackingError> {
        let call = self
            .agent
            .update(&self.canister, method)
            .with_arg(arg)
            .call_and_wait();
        bounded(method, deadline, call).await
    }

    async fn query(&self, method: &str, arg: Vec<u8>) -> Result<Vec<u8>, BackingError> {
        let call = self
            .agent
            .query(&self.canister, method)
            .with_arg(arg)
            .call();
        bounded(method, FETCH_DEADLINE, call).await
    }

    /// Keeps `bytes` under `hash` with `record` as `owner`'s holding, inside `deadline`.
    ///
    /// # Errors
    /// [`BackingError::Unavailable`] when the canister does not confirm in time.
    pub async fn keep(
        &self,
        hash: &BlobHash,
        bytes: &[u8],
        owner: &str,
        record: &[u8],
        deadline: Duration,
    ) -> Result<(), BackingError> {
        let arg = encode_args((
            Bytes::new(&digest(hash)),
            Bytes::new(bytes),
            owner,
            Bytes::new(record),
        ))
        .map_err(candid_error)?;
        let reply = self.update("keep", arg, deadline).await?;
        decode_one::<Result<(), KeepError>>(&reply)
            .map_err(candid_error)?
            .map_err(|e| refused("keep", &e))
    }

    /// Sets `owner`'s record on a blob already kept, inside `deadline`.
    ///
    /// # Errors
    /// [`BackingError::NotFound`] when the canister holds no bytes for `hash`.
    pub async fn set_record(
        &self,
        hash: &BlobHash,
        owner: &str,
        record: &[u8],
        deadline: Duration,
    ) -> Result<(), BackingError> {
        let arg = encode_args((Bytes::new(&digest(hash)), owner, Bytes::new(record)))
            .map_err(candid_error)?;
        let reply = self.update("set_record", arg, deadline).await?;
        match decode_one::<Result<(), SetRecordError>>(&reply).map_err(candid_error)? {
            Ok(()) => Ok(()),
            Err(SetRecordError::NotHeld) => Err(BackingError::NotFound(hash.clone())),
            Err(e) => Err(refused("set_record", &e)),
        }
    }

    /// Ends `owner`'s holding; the canister drops the bytes with the last one. Returns whether
    /// there was such a holding.
    ///
    /// # Errors
    /// [`BackingError::Unavailable`] when the canister does not confirm in time.
    pub async fn end_holding(&self, hash: &BlobHash, owner: &str) -> Result<bool, BackingError> {
        let arg = encode_args((Bytes::new(&digest(hash)), owner)).map_err(candid_error)?;
        let reply = self.update("end", arg, self.write_deadline).await?;
        decode_one(&reply).map_err(candid_error)
    }

    /// Removes the blob's bytes and every record on it. Returns whether bytes were held.
    ///
    /// # Errors
    /// [`BackingError::Unavailable`] when the canister does not confirm in time.
    pub async fn remove(&self, hash: &BlobHash) -> Result<bool, BackingError> {
        let arg = encode_one(Bytes::new(&digest(hash))).map_err(candid_error)?;
        let reply = self.update("remove", arg, self.write_deadline).await?;
        decode_one(&reply).map_err(candid_error)
    }

    /// The bytes kept under `hash`, as one node states them: not yet checked against the hash.
    ///
    /// # Errors
    /// [`BackingError::Unavailable`] when the canister does not answer in time.
    pub async fn fetch(&self, hash: &BlobHash) -> Result<Option<Vec<u8>>, BackingError> {
        let arg = encode_one(Bytes::new(&digest(hash))).map_err(candid_error)?;
        let reply = self.query("fetch", arg).await?;
        Ok(decode_one::<Option<ByteBuf>>(&reply)
            .map_err(candid_error)?
            .map(ByteBuf::into_vec))
    }

    /// Every record the canister keeps, read through consensus, so the answer can be trusted.
    ///
    /// # Errors
    /// Fails if a page cannot be read or a record is not one this app wrote.
    pub async fn records(&self) -> Result<Vec<(BlobHash, HoldingRecord)>, BackingError> {
        let mut all = Vec::new();
        let mut after: Option<ByteBuf> = None;
        loop {
            let arg = encode_args((after, PAGE_LIMIT)).map_err(candid_error)?;
            let reply = self
                .update("list_records_certified", arg, SLOW_DEADLINE)
                .await?;
            let page: Page = decode_one(&reply).map_err(candid_error)?;
            for entry in page.records {
                let hash = BlobHash::parse(&hex::encode(&entry.hash)).ok_or_else(|| {
                    BackingError::Failed("the canister listed a malformed hash".into())
                })?;
                all.push((hash, record::decode(&entry.record)?));
            }
            match page.next {
                Some(next) => after = Some(next),
                None => return Ok(all),
            }
        }
    }

    /// Asks the canister for its status as the blob app's identity, at startup: proves the canister
    /// can be reached and that it permits this identity, before any payment is taken.
    ///
    /// # Errors
    /// Says whether the canister refused this identity or could not be reached.
    pub async fn check(&self) -> Result<CanisterStatus, String> {
        let caller = self.caller()?;
        let call = self
            .agent
            .query(&self.canister, "status")
            .with_arg(encode_args(()).map_err(|e| e.to_string())?)
            .call();
        let reply = match tokio::time::timeout(SLOW_DEADLINE, call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(
                ic_agent::AgentError::CertifiedReject { reject, .. }
                | ic_agent::AgentError::UncertifiedReject { reject, .. },
            )) => {
                return Err(format!(
                    "the canister {} refused {caller}, the identity in TOON_BLOB_IC_IDENTITY_FILE: \
                     {}. It must be the canister's permitted caller (a controller sets it with \
                     set_permitted)",
                    self.canister, reject.reject_message
                ));
            }
            Ok(Err(e)) => {
                return Err(format!(
                    "the canister {} cannot be reached: {e}",
                    self.canister
                ));
            }
            Err(_) => {
                return Err(format!(
                    "the canister {} cannot be reached: no answer within {} s",
                    self.canister,
                    SLOW_DEADLINE.as_secs()
                ));
            }
        };
        decode_one(&reply)
            .map_err(|e| format!("the canister {} answered oddly: {e}", self.canister))
    }

    /// The canister's cycles balance and what it holds.
    ///
    /// # Errors
    /// [`BackingError::Unavailable`] when the canister does not answer in time.
    pub async fn status(&self) -> Result<CanisterStatus, BackingError> {
        let reply = self
            .query("status", encode_args(()).map_err(candid_error)?)
            .await?;
        decode_one(&reply).map_err(candid_error)
    }
}

impl From<CanisterStatus> for BackingStatus {
    fn from(status: CanisterStatus) -> Self {
        Self {
            bytes_held: status.bytes_held,
            blob_count: status.blob_count,
            // A balance past u128 is far above any warning level.
            cycles: Some(u128::try_from(status.cycles.0).unwrap_or(u128::MAX)),
        }
    }
}

/// The [`Backing`] that keeps blobs in the blob canister. Its calls block on the runtime, so they
/// must run off the runtime's worker threads, as every Keeping call does.
pub struct CanisterBacking {
    client: CanisterClient,
    runtime: Handle,
}

impl CanisterBacking {
    /// Connects to the canister in `settings` and checks it answers this identity, returning the
    /// status it answered with. Call it off the runtime's worker threads.
    ///
    /// # Errors
    /// Names the setting that is wrong, or says the canister cannot be reached or refuses this
    /// identity.
    pub fn connect(
        settings: &CanisterSettings,
        runtime: Handle,
    ) -> Result<(Self, BackingStatus), String> {
        let client = runtime.block_on(CanisterClient::connect(settings))?;
        let status = runtime.block_on(client.check())?;
        Ok((Self { client, runtime }, status.into()))
    }

    #[must_use]
    pub fn client(&self) -> &CanisterClient {
        &self.client
    }

    /// What is left of a paid write's time until `until`, or the whole write deadline for a
    /// write no packet deadline bounds.
    fn time_left(&self, until: Option<Instant>) -> Duration {
        until.map_or(self.client.write_deadline, |until| {
            until.saturating_duration_since(Instant::now())
        })
    }
}

impl Backing for CanisterBacking {
    fn keep(
        &self,
        hash: &BlobHash,
        bytes: &[u8],
        record: &HoldingRecord,
        until: Option<Instant>,
    ) -> Result<(), BackingError> {
        let encoded = record::encode(record)?;
        let deadline = self.time_left(until);
        self.runtime.block_on(
            self.client
                .keep(hash, bytes, &record.owner, &encoded, deadline),
        )
    }

    fn set_record(
        &self,
        hash: &BlobHash,
        record: &HoldingRecord,
        until: Option<Instant>,
    ) -> Result<(), BackingError> {
        let encoded = record::encode(record)?;
        let deadline = self.time_left(until);
        self.runtime.block_on(
            self.client
                .set_record(hash, &record.owner, &encoded, deadline),
        )
    }

    fn write_deadline(&self) -> Option<Duration> {
        Some(self.client.write_deadline)
    }

    fn end_holding(&self, hash: &BlobHash, owner: &str) -> Result<(), BackingError> {
        self.runtime
            .block_on(self.client.end_holding(hash, owner))?;
        Ok(())
    }

    fn remove(&self, hash: &BlobHash) -> Result<(), BackingError> {
        self.runtime.block_on(self.client.remove(hash))?;
        Ok(())
    }

    fn fetch(&self, hash: &BlobHash) -> Result<Vec<u8>, BackingError> {
        self.runtime
            .block_on(self.client.fetch(hash))?
            .ok_or_else(|| BackingError::NotFound(hash.clone()))
    }

    fn records(&self) -> Result<Option<Vec<(BlobHash, HoldingRecord)>>, BackingError> {
        self.runtime.block_on(self.client.records()).map(Some)
    }

    fn status(&self) -> Result<BackingStatus, BackingError> {
        Ok(self.runtime.block_on(self.client.status())?.into())
    }

    fn is_funded(&self) -> bool {
        true
    }
}

/// `call`, or [`BackingError::Unavailable`] if it fails or has not answered by `deadline`. A
/// write abandoned at its deadline may still land later; the database never learns of it.
async fn bounded<F>(method: &str, deadline: Duration, call: F) -> Result<Vec<u8>, BackingError>
where
    F: Future<Output = Result<Vec<u8>, ic_agent::AgentError>>,
{
    match tokio::time::timeout(deadline, call).await {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(e)) => Err(BackingError::Unavailable(format!(
            "the canister's {method} failed: {e}"
        ))),
        Err(_) => Err(BackingError::Unavailable(format!(
            "the canister's {method} did not answer within {} ms",
            deadline.as_millis()
        ))),
    }
}

fn digest(hash: &BlobHash) -> Vec<u8> {
    hex::decode(hash.as_str()).unwrap_or_default()
}

fn candid_error(e: candid::Error) -> BackingError {
    BackingError::Failed(Box::new(e))
}

fn refused(method: &str, error: &impl std::fmt::Debug) -> BackingError {
    BackingError::Failed(format!("the canister refused {method}: {error:?}").into())
}

/// The identity in a PEM file: a secp256k1 key (`dfx`'s default) or an Ed25519 one.
fn identity(path: &Path) -> Result<Box<dyn Identity>, String> {
    let pem = std::fs::read(path).map_err(|e| {
        format!(
            "TOON_BLOB_IC_IDENTITY_FILE: {} cannot be read: {e}",
            path.display()
        )
    })?;
    if let Ok(identity) = Secp256k1Identity::from_pem(pem.as_slice()) {
        return Ok(Box::new(identity));
    }
    BasicIdentity::from_pem(pem.as_slice())
        .map(|identity| Box::new(identity) as Box<dyn Identity>)
        .map_err(|e| {
            format!(
                "TOON_BLOB_IC_IDENTITY_FILE: {} holds no secp256k1 or Ed25519 key: {e}",
                path.display()
            )
        })
}

fn is_loopback(url: &reqwest::Url) -> bool {
    match url.host_str() {
        Some(host) if host.eq_ignore_ascii_case("localhost") => true,
        Some(host) => host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    }
}
