# blossom

The TOON Protocol **blob app**: a [Blossom](https://github.com/hzrd149/blossom) server behind a
connector route. People pay per KiB to store a blob, through the connector, and anyone reads it for
free by its sha256 hash. Events that use a file name it by that hash in a NIP-92 `imeta` tag.

**Status: design.** There is no code yet. The decisions are below and in
[`docs/adr/`](docs/adr/); the vocabulary is in [`GLOSSARY.md`](GLOSSARY.md); the research behind
them is [`docs/research/blob-storage-for-relay.md`](docs/research/blob-storage-for-relay.md).

Like the relay, this is a plain HTTP app. It speaks no ILP and validates no payment: a paid
request reaches it only through the connector, which states the payment on the delivery
(`X-TOON-Payer` / `-Amount` / `-Chain`, connector ADR 0040). The blob app records that statement
and trusts it. All payment validation lives in
[toon-protocol/connector](https://github.com/toon-protocol/connector).

## Design

### Paid routes

Reached only through the connector. Devnet prices are in the settlement asset's smallest unit.

| Route | Handler | Devnet price | BUD |
| --- | --- | --- | --- |
| `g.toon.blossom.upload` | `PUT /upload` | `{ base = 1000, per_kib = 10 }` | 02 |
| `g.toon.blossom.mirror` | `PUT /mirror` | flat 25,000, buys a blob of up to 1.9 MiB | 04 |
| `g.toon.blossom.media` | `PUT /media`, images only | `{ base = 1000, per_kib = 10 }` of input | 05 |

Media optimization strips metadata and re-encodes, and keeps only the output. The original is
never stored. Optimizing must finish within `TOON_BLOB_MEDIA_DEADLINE_MS` (default 5 seconds,
well inside the connector's packet deadline); slower work is refused `504` with an `R00` reason.
Mirror fetches only public `https` addresses, checked on the resolved address and on every redirect,
so it can never reach a service on the host bundle's internal network.

### Free, on the public host

| Request | BUD |
| --- | --- |
| `GET` / `HEAD /<sha256>`: blob reads | 01 |
| `HEAD /upload`: preflight, running exactly the paid path's checks | 06 |
| `DELETE /<sha256>`: ends the owner's holding | 12 |
| `GET /list/<pubkey>` | 12 |
| `PUT /report`: a NIP-56 report, kept for the operator | 09 |

A `PUT` to a paid path sent directly to the public host is refused with `403`: uploads go through TOON.
Every write carries a kind 24242 authorization (BUD-11), and blob descriptors carry `nip94` tags
(BUD-08). BUD-03 and BUD-10 are client-side. BUD-07 is not implemented
([ADR 0003](docs/adr/0003-bud-07-is-not-implemented.md)).

### Holdings and retention

The signer of the upload's authorization is the blob's **owner**; the connector's payer is recorded
but is not an identity. Each upload is a **holding** with one owner and one expiry. Identical bytes
are kept once, for as long as any holding on them is live, so one owner's delete never ends
another's holding.

One paid upload buys a fixed **retention period** (30 days on devnet). Uploading again extends the
holding to max(now, current expiry) plus the period. The expiry is advertised with `Sunset`
([ADR 0002](docs/adr/0002-a-payment-buys-a-fixed-retention-period.md)). Expired holdings are
swept, and a blob's bytes go with its last holding. The sweep interval is set with
`TOON_BLOB_SWEEP_INTERVAL_SECS` (default 1 hour) and the period with `TOON_BLOB_RETENTION_SECS`;
a blob whose last holding has expired is `404` even before the sweep runs.

A **blob reference** in an event is data only: nothing is enforced, and nothing is kept alive
because an event names it.

### Limits and moderation

- The connector caps a paid request at 2 MiB, so blobs go up to about 1.9 MiB.
- An operator total storage cap (`TOON_BLOB_STORAGE_CAP_BYTES`), with no default, keeps uploads off
  until it is set. Settings: `TOON_BLOB_MAX_BLOB_BYTES` (default about 1.9 MiB, over it is `413`) and
  `TOON_BLOB_ALLOWED_CONTENT_TYPES` (optional, comma-separated, `415` outside it); each has a flag.
  Cap refusals are `507`. The preflight and the paid upload run one acceptance check, and so does
  a mirror.
- Mirror: `TOON_MIRROR_MAX_BYTES` (default about 1.9 MiB) cuts a fetch off while streaming, and
  `TOON_MIRROR_ALLOWED_ORIGINS` (empty by default, comma-separated `scheme://host[:port]`) exempts
  origins from the mirror guard. A guard refusal is `400`, a hash that is not the authorization's
  `x` is `409`, an unreachable source is `502`.
- Reports never remove anything. A takedown is `TOON_BLOCKED_BLOBS`, a list of blocked hashes
  read at startup (a malformed entry fails startup), as the relay's event blocklist is: it ends
  every holding, and the preflight and upload refuse the hash. There is no admin endpoint.

A report is a signed kind 1984 event with an `x` tag holding the blob's sha256 (and, as the tag's
third element, the report type). A bad signature, the wrong kind or no hash is refused with `400`,
and a body over 64 KiB with `413`. An accepted report is kept in the `reports` table of
`blossom.db` in the storage directory, one row per reported blob, with the reporter's pubkey, the
type, the content, the receipt time and the event as sent. The image has no `sqlite3`, so the
operator reads them with a `sqlite3` outside it, against the volume's copy of the database:
`sqlite3 <volume dir>/blossom.db 'SELECT sha256, report_type, reporter, content FROM reports ORDER BY received_at'`
(`docker volume inspect` gives the directory; the database is in WAL mode, so a copy of it needs
`blossom.db-wal` too). To act, they add the hash to `TOON_BLOCKED_BLOBS`.

### Storage

A content-addressed directory on a named volume, with metadata in SQLite. No S3 server until there
is a second box; then Garage or SeaweedFS, not MinIO.

### Canister backing

Instead of the disk, the blob app can keep blob bytes, and a copy of each holding, in a blob
canister on the Internet Computer ([ADR 0004](docs/adr/0004-the-blob-app-can-keep-its-bytes-in-a-canister.md)).
The holdings database stays on the volume as a working copy, and a fresh server pointed at the same
canister rebuilds it. Nothing changes for clients. Disk is the default.

An unfunded canister is frozen and then deleted with every blob in it, so someone has to keep it
topped up. The server is still in the path: reads go through the blob app. Writes take around two
seconds, against milliseconds on disk. Creating, funding and upgrading the canister are operator
steps, done by hand: [`docs/canister-backing-runbook.md`](docs/canister-backing-runbook.md), which
also gives the cost (about $13.40 per GiB per year and $0.28 per 100 MiB uploaded, as of
2026-12-04 on a 13-node subnet).

| Setting (flag) | Default | What it does |
| --- | --- | --- |
| `TOON_BLOB_BACKING` (`--backing`) | `disk` | `disk` or `canister`. |
| `TOON_BLOB_CANISTER_ID` (`--canister-id`) | none, needed with `canister` | The blob canister's id. |
| `TOON_BLOB_IC_URL` (`--ic-url`) | none, needed with `canister` | The network address: `https://icp-api.io` for mainnet. Only a loopback address is trusted to state its own root key. |
| `TOON_BLOB_IC_ROOT_KEY` (`--ic-root-key`) | none | The network's root key, DER-encoded, as hex: only for a local network that is not on loopback, such as a devnet's local IC in its own container. Trusted as given, never fetched. Leave it unset for mainnet. |
| `TOON_BLOB_IC_IDENTITY_FILE` (`--ic-identity-file`) | none, needed with `canister` | Path of the PEM key file (secp256k1 or Ed25519) of the identity the canister permits. Always a mounted file, never a value in the environment. |
| `TOON_BLOB_CANISTER_WRITE_DEADLINE_MS` (`--canister-write-deadline-ms`) | `3000` | How long a paid write may take, waiting for other writes included. Past it: `504` with `R00`, nothing recorded. |
| `TOON_BLOB_CYCLES_WARNING_DAYS` (`--cycles-warning-days`) | `120` | A warning is logged at startup and after every sweep when the cycles balance covers fewer than this many days of holding the bytes held now: a 90-day freezing threshold plus 30 days to top up. The days are an estimate at a fixed storage rate. |
| `TOON_BLOB_CYCLES_WARNING_LEVEL` (`--cycles-warning-level`) | none | Optional: a fixed balance, in cycles, below which a warning is logged too. |

With the canister backing, `TOON_BLOB_MAX_BLOB_BYTES` and `TOON_MIRROR_MAX_BYTES` may be at most
2,027,520 bytes (one canister call), and `TOON_BLOB_STORAGE_CAP_BYTES` should sit below the
canister's 500 GiB. Startup is refused when a setting is missing or too big, the key file can't be
read, or the canister can't be reached or doesn't permit the identity. Each sweep
(`TOON_BLOB_SWEEP_INTERVAL_SECS`) also checks the database against the canister and logs its
cycles balance and about how many days it lasts.

`blossom copy-to-canister`, with the canister settings, copies every live blob and its holdings from
a disk deployment into the canister. It is safe to run again and deletes nothing.

## Deployment

The blob app ships no bundle of its own (ADR 0005). `deploy/docker-compose.yml` has one service,
`blossom`, which joins the external `edge-blossom` network with the alias `blossom` and publishes no
ports. The host bundle's connector creates that network and delivers to `blossom:3001`; its
`connector.toml` and Caddyfile carry the blob app's routes and public host. Blobs are kept on the
named volume `blob_data`. `tests/deploy_guard.rs` checks this file. The canister backing's settings
are in it too, commented out, with the identity key file mounted read-only; the runbook says how
to turn them on.

On the devnet host the blob app runs from a checkout at `/root/blossom`, behind the relay's
connector (the devnet's one connector, which carries the three routes) and the edge at
`blossom.devnet.toonprotocol.dev`, which fronts the public port. `deploy/.env` there holds
`DOMAIN`, `STORAGE_CAP_BYTES` (200 MB) and the canister backing's `BACKING`, `CANISTER_ID` and
`IC_IDENTITY_FILE`: the devnet keeps its blobs in canister `pxq2b-naaaa-aaaab-qhsha-cai` on a
13-node mainnet subnet ([ADR 0007](docs/adr/0007-the-devnets-blob-canister-is-on-a-13-node-mainnet-subnet.md)). `deploy/auto-apply.sh`, run every 5 minutes by
`toon-auto-apply-blossom.timer`, applies `main`'s head with the image CI built from that commit,
`:sha-<commit>`, never whatever `:release` is at the time. Until CI has published that image the
script logs that it is waiting and changes nothing; once it exists, the script fast-forwards, pulls
it and runs `docker compose -f docker-compose.yml up -d` (ignoring any `COMPOSE_FILE`), then checks
that the app accepts connections on its public port. A merge is live a tick or two after its CI run
goes green. If the image is still missing 30 minutes after the merge (a red or skipped CI run), each
tick logs a `FAILED` line and exits non-zero until it appears or a later merge's image does.

## Build and release

Rust, on the relay's toolchain pin and `docs/rust-coding-standards.md`. CI builds the image once
and runs two suites against that image: the app's own black-box suite (holdings, retention, the
`403`, the mirror guard, takedown, the storage cap, the preflight) and
[blossom-compliance](https://github.com/v0l/blossom-compliance) through a test-only proxy that adds a
stated payment to the paid paths. Pull requests build and run both suites but never publish. On a
push to `main` where the gate and both suites are green, the workflow pushes that same image to
`ghcr.io/toon-protocol/blossom` as an immutable `:sha-<full commit SHA>` tag and, if that commit is
still `main`'s head, the moving `:release` tag. A red suite publishes nothing.

## License

MIT
