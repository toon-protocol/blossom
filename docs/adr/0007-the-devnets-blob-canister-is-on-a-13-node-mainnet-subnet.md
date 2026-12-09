# The devnet's blob canister is on a 13-node mainnet subnet

Supersedes [ADR 0006](0006-a-devnets-blob-canister-runs-on-a-local-ic.md) for the devnet. The
devnet keeps its blobs in blob canister `pxq2b-naaaa-aaaab-qhsha-cai` on mainnet, on a 13-node
application subnet (`pae4o-…-fqe`), not on a local IC.

A local IC needs about 500 MB of memory at rest, and the devnet host has 1 GB that is already in
use. A bigger host costs about $7 a month more. The canister cost about 1T cycles (about $1.35) to
start: a 0.5T creation fee, which a 13-node subnet charges and a 34-node one charges at 1.3T, and
0.5T left in it. Idle, it burns about 1.8B cycles a day, about $0.07 a month. Its freezing threshold
is 90 days, and `STORAGE_CAP_BYTES` on the devnet is 200 MB, so what it holds stays a few cents a
month.

The devnet now also shows mainnet's write time, real cycle costs and the mainnet root key. The
`ic` service and `TOON_BLOB_IC_ROOT_KEY` stay, for a devnet or a test that wants no mainnet.

The owner allowed an agent to create and install this one canister. Only 13-node subnets are used,
and no throwaway canisters are made.
