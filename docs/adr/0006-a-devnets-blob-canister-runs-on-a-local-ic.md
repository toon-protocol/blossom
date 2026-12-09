# A devnet's blob canister runs on a local IC

Superseded for the devnet by [ADR 0007](0007-the-devnets-blob-canister-is-on-a-13-node-mainnet-subnet.md).

The devnet keeps its blobs in a blob canister on a local IC that runs beside the blob app (the `ic`
service in `deploy/docker-compose.yml`, behind the `local-ic` profile), not on mainnet. Mainnet
gets its canister when production is deployed there, all at once.

A canister on mainnet costs a creation fee and cycles for as long as it lives, and the cycles put
into it can't be taken back out in full. A devnet that throws its data away now and then doesn't
need that. The local IC runs the same canister code and the same backing, so the relay's repo
objects take the production code path on the devnet at no cost.

The local IC runs in its own container, not on the blob app's loopback, so the blob app can't
trust it to state its own root key. `TOON_BLOB_IC_ROOT_KEY` gives the key instead, read from the
local IC's status file. Its state is on a volume, and its root key stays the same across restarts.

What the devnet no longer shows: mainnet's write time, real cycle costs and the mainnet root key.
Those are checked when production moves to mainnet.
