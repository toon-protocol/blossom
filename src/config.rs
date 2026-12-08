use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;

use crate::hash::BlobHash;

const THIRTY_DAYS_SECS: u64 = 30 * 24 * 60 * 60;
const ONE_HOUR_SECS: u64 = 60 * 60;

/// Just under the connector's 2 MiB body cap (about 1.9 MiB).
const DEFAULT_MAX_BLOB_BYTES: u64 = 1_992_294;

/// Well inside the connector's packet deadline.
const DEFAULT_MEDIA_DEADLINE_MS: u64 = 5_000;

/// How long a paid write may wait for the canister to confirm it. A canister update takes about
/// 2 s on mainnet; this leaves room for a slow round while a media write (optimizing, then
/// keeping) still fits inside the shortest packet deadline a client sets (10 s, less 1 s a hop).
pub const DEFAULT_CANISTER_WRITE_DEADLINE_MS: u64 = 3_000;

/// The canister backing warns when its cycles balance covers fewer days than this of holding what
/// it holds now: the runbook's 90-day freezing threshold, and 30 days to notice and top up.
pub const DEFAULT_CYCLES_WARNING_DAYS: u64 = 120;

/// The largest blob one canister call can carry. One blob is one call, and a call's message is at
/// most 2 MiB: this leaves 64 KiB for the holding record (its own limit) and 4 KiB for the hash,
/// holding key, signature and envelope.
pub const CANISTER_CALL_MAX_BLOB_BYTES: u64 = 2 * 1024 * 1024 - 64 * 1024 - 4 * 1024;

/// Where the blob app keeps blob bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum BackingKind {
    /// Files under the storage directory.
    Disk,
    /// A blob canister on the Internet Computer.
    Canister,
}

/// The settings of the canister backing, each one present.
#[derive(Clone, Debug)]
pub struct CanisterSettings {
    pub canister_id: String,
    pub ic_url: String,
    pub identity_file: PathBuf,
    /// The network's root key, DER-encoded, when the operator gives it: used as is, never fetched.
    pub root_key: Option<Vec<u8>>,
    pub write_deadline: std::time::Duration,
}

/// Settings: each is an environment variable and a matching flag.
#[derive(Clone, Debug, Parser)]
#[command(version, about = "The TOON Protocol blob app")]
pub struct Config {
    /// Where the write port listens: reached only by the connector, never published.
    #[arg(long, env = "TOON_BLOB_WRITE_ADDR", default_value = "0.0.0.0:3001")]
    pub write_addr: SocketAddr,

    /// Where the public port listens: blob reads, free.
    #[arg(long, env = "TOON_BLOB_PUBLIC_ADDR", default_value = "0.0.0.0:3000")]
    pub public_addr: SocketAddr,

    /// The public URL blob descriptors use, with no trailing slash needed.
    #[arg(long, env = "TOON_BLOB_PUBLIC_URL")]
    pub public_url: String,

    /// The directory holding blob bytes and the holdings database.
    #[arg(long, env = "TOON_BLOB_STORAGE_DIR", default_value = "/data")]
    pub storage_dir: PathBuf,

    /// The retention period one paid upload adds to its holding, in seconds (default 30 days).
    #[arg(long, env = "TOON_BLOB_RETENTION_SECS", default_value_t = THIRTY_DAYS_SECS)]
    pub retention_secs: u64,

    /// How often the sweep ends expired holdings and deletes unheld blobs, in seconds (default 1 hour).
    #[arg(long, env = "TOON_BLOB_SWEEP_INTERVAL_SECS", default_value_t = ONE_HOUR_SECS,
          value_parser = clap::value_parser!(u64).range(1..))]
    pub sweep_interval_secs: u64,

    /// The largest blob one paid upload may carry, in bytes. Over it is `413`. With the canister
    /// backing it may be at most [`CANISTER_CALL_MAX_BLOB_BYTES`], or startup is refused.
    #[arg(long, env = "TOON_BLOB_MAX_BLOB_BYTES", default_value_t = DEFAULT_MAX_BLOB_BYTES)]
    pub max_blob_bytes: u64,

    /// The total bytes of kept blobs the operator allows. There is no default: until it is set,
    /// every upload is refused.
    #[arg(long, env = "TOON_BLOB_STORAGE_CAP_BYTES")]
    pub storage_cap_bytes: Option<u64>,

    /// Comma-separated content types uploads may carry (for example `image/png,image/jpeg`).
    /// When unset, any type is accepted.
    #[arg(long, env = "TOON_BLOB_ALLOWED_CONTENT_TYPES", value_delimiter = ',')]
    pub allowed_content_types: Option<Vec<String>>,

    /// The largest source one paid mirror may fetch, in bytes: a fetch is cut off past it. Over it
    /// is `413`. With the canister backing it may be at most [`CANISTER_CALL_MAX_BLOB_BYTES`].
    #[arg(long, env = "TOON_MIRROR_MAX_BYTES", default_value_t = DEFAULT_MAX_BLOB_BYTES)]
    pub mirror_max_bytes: u64,

    /// Comma-separated origins (`scheme://host[:port]`) a mirror may fetch from without the
    /// mirror guard: no `https` requirement, and any address. Empty by default. An entry that is
    /// not an origin fails startup.
    #[arg(long, env = "TOON_MIRROR_ALLOWED_ORIGINS", value_delimiter = ',')]
    pub mirror_allowed_origins: Option<Vec<String>>,

    /// Comma-separated sha256 hashes to take down: read at startup, an entry that is not a hash
    /// fails startup. Every holding on a listed blob ends and its bytes go; the hash is refused
    /// from then on.
    #[arg(long, env = "TOON_BLOCKED_BLOBS", value_delimiter = ',')]
    pub blocked_blobs: Option<Vec<String>>,

    /// How long the media route may spend optimizing an image, in milliseconds. It must stay well
    /// inside the connector's packet deadline: past it the request is refused with `R00`.
    #[arg(long, env = "TOON_BLOB_MEDIA_DEADLINE_MS", default_value_t = DEFAULT_MEDIA_DEADLINE_MS)]
    pub media_deadline_ms: u64,

    /// Where blob bytes are kept: `disk` (the default) or `canister`.
    #[arg(long, env = "TOON_BLOB_BACKING", value_enum, default_value_t = BackingKind::Disk)]
    pub backing: BackingKind,

    /// The blob canister's id, for the canister backing.
    #[arg(long, env = "TOON_BLOB_CANISTER_ID")]
    pub canister_id: Option<String>,

    /// The network address the canister is reached at, for the canister backing. Only a loopback
    /// address is trusted to state its own root key: a local network, never mainnet.
    #[arg(long, env = "TOON_BLOB_IC_URL")]
    pub ic_url: Option<String>,

    /// The path of the PEM file holding the identity the canister permits, for the canister
    /// backing. The key is always a file the operator mounts, never a value in the environment.
    #[arg(long, env = "TOON_BLOB_IC_IDENTITY_FILE")]
    pub ic_identity_file: Option<PathBuf>,

    /// The network's root key, DER-encoded, as hex, for the canister backing on a local network
    /// that is not on loopback (a devnet's local network in its own container). When set it is
    /// trusted as given and never fetched. Leave it unset for mainnet.
    #[arg(long, env = "TOON_BLOB_IC_ROOT_KEY")]
    pub ic_root_key: Option<String>,

    /// How long a paid write may wait for the canister to confirm it, in milliseconds. It must
    /// stay well inside the connector's packet deadline: past it the request is refused with `R00`
    /// and nothing is recorded.
    #[arg(long, env = "TOON_BLOB_CANISTER_WRITE_DEADLINE_MS",
          default_value_t = DEFAULT_CANISTER_WRITE_DEADLINE_MS,
          value_parser = clap::value_parser!(u64).range(1..))]
    pub canister_write_deadline_ms: u64,

    /// A fixed cycles balance below which the canister backing logs a warning, read at startup
    /// and on every sweep. Unset by default: the runway warning (`--cycles-warning-days`) needs no
    /// level. The blob app never sends cycles: topping up is the operator's, by hand.
    #[arg(long, env = "TOON_BLOB_CYCLES_WARNING_LEVEL")]
    pub cycles_warning_level: Option<u128>,

    /// The canister backing warns when its cycles balance covers fewer than this many days of
    /// holding the bytes it holds now (default 120: a 90-day freezing threshold and 30 days to top
    /// up). The days are an estimate at a fixed storage rate, which moves with network prices.
    #[arg(long, env = "TOON_BLOB_CYCLES_WARNING_DAYS",
          default_value_t = DEFAULT_CYCLES_WARNING_DAYS)]
    pub cycles_warning_days: u64,

    /// A one-off operator task to run instead of serving.
    #[command(subcommand)]
    pub command: Option<Task>,
}

/// An operator task the binary runs and then exits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::Subcommand)]
pub enum Task {
    /// Copies every live blob and its holdings from the disk deployment in the storage directory
    /// into the canister the canister settings name. It deletes nothing from disk and changes
    /// nothing in the database; what the canister already has is skipped, so an interrupted run
    /// is resumed by running it again. Exits non-zero if any blob failed.
    CopyToCanister,
}

impl Config {
    #[must_use]
    pub fn public_url(&self) -> &str {
        self.public_url.trim_end_matches('/')
    }

    /// The hashes to take down. An empty setting (`TOON_BLOCKED_BLOBS=`) lists nothing.
    ///
    /// # Errors
    /// Names the first entry that is not a sha256 hash.
    pub fn taken_down(&self) -> Result<HashSet<BlobHash>, String> {
        let mut taken_down = HashSet::new();
        for entry in self.blocked_blobs.iter().flatten() {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let hash = BlobHash::parse(entry)
                .ok_or_else(|| format!("TOON_BLOCKED_BLOBS: {entry:?} is not a sha256 hash"))?;
            taken_down.insert(hash);
        }
        Ok(taken_down)
    }

    /// The origins exempt from the mirror guard, normalized. An empty setting lists nothing.
    ///
    /// # Errors
    /// Names the first entry that is not an `http` or `https` origin.
    pub fn mirror_origins(&self) -> Result<HashSet<String>, String> {
        let mut origins = HashSet::new();
        for entry in self.mirror_allowed_origins.iter().flatten() {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let origin = reqwest::Url::parse(entry)
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
                .map(|u| u.origin().ascii_serialization())
                .ok_or_else(|| {
                    format!("TOON_MIRROR_ALLOWED_ORIGINS: {entry:?} is not an http(s) origin")
                })?;
            origins.insert(origin);
        }
        Ok(origins)
    }

    /// The canister backing's settings, or `None` on the disk backing.
    ///
    /// # Errors
    /// Names the first setting the canister backing needs that is missing, or a size limit over
    /// what one canister call carries.
    pub fn canister(&self) -> Result<Option<CanisterSettings>, String> {
        if self.backing == BackingKind::Disk {
            return Ok(None);
        }
        let missing = |name: &str| format!("{name} is needed with TOON_BLOB_BACKING=canister");
        let settings = CanisterSettings {
            canister_id: self
                .canister_id
                .clone()
                .ok_or_else(|| missing("TOON_BLOB_CANISTER_ID"))?,
            ic_url: self
                .ic_url
                .clone()
                .ok_or_else(|| missing("TOON_BLOB_IC_URL"))?,
            identity_file: self
                .ic_identity_file
                .clone()
                .ok_or_else(|| missing("TOON_BLOB_IC_IDENTITY_FILE"))?,
            root_key: self
                .ic_root_key
                .as_deref()
                // An empty value (a compose file's unset default) is no key.
                .filter(|key| !key.trim().is_empty())
                .map(|key| {
                    hex::decode(key.trim())
                        .map_err(|e| format!("TOON_BLOB_IC_ROOT_KEY: {key:?} is not hex: {e}"))
                })
                .transpose()?,
            write_deadline: std::time::Duration::from_millis(self.canister_write_deadline_ms),
        };
        for (name, limit) in [
            (
                "TOON_BLOB_MAX_BLOB_BYTES (the upload and media limit)",
                self.max_blob_bytes,
            ),
            (
                "TOON_MIRROR_MAX_BYTES (the mirror limit)",
                self.mirror_max_bytes,
            ),
        ] {
            if limit > CANISTER_CALL_MAX_BLOB_BYTES {
                return Err(format!(
                    "{name} is {limit} bytes, over the {CANISTER_CALL_MAX_BLOB_BYTES} bytes one \
                     canister call can carry with TOON_BLOB_BACKING=canister: lower it to at most \
                     {CANISTER_CALL_MAX_BLOB_BYTES}"
                ));
            }
        }
        Ok(Some(settings))
    }

    /// This server's lowercase domain name, from the public URL: no scheme, port or path.
    #[must_use]
    pub fn domain(&self) -> String {
        let url = self.public_url();
        let host = url.split_once("://").map_or(url, |(_, rest)| rest);
        let host = host.split('/').next().unwrap_or(host);
        let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
        let host = match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => host,
        };
        host.to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn domain(public_url: &str) -> String {
        Config::parse_from(["blossom", "--public-url", public_url]).domain()
    }

    #[test]
    fn domain_drops_scheme_port_and_path() {
        assert_eq!(domain("https://Blobs.Example.com/"), "blobs.example.com");
        assert_eq!(domain("http://127.0.0.1:8080"), "127.0.0.1");
        assert_eq!(domain("blobs.test"), "blobs.test");
    }

    #[test]
    fn blocked_blobs_are_hashes_and_a_malformed_entry_is_an_error() {
        let hash = BlobHash::of(b"x");
        let taken_down = |list: &str| {
            Config::parse_from(["blossom", "--public-url", "u", "--blocked-blobs", list])
                .taken_down()
        };
        assert_eq!(taken_down(""), Ok(HashSet::new()));
        let upper = hash.as_str().to_uppercase();
        assert_eq!(
            taken_down(&format!("{hash}, {upper},")),
            Ok(HashSet::from([hash.clone()]))
        );
        assert!(taken_down(&format!("{hash},nothex")).is_err());
    }
}
