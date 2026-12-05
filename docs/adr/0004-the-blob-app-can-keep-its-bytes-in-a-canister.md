# The blob app can keep its bytes, and a copy of its holdings, in a canister

The blob app keeps blobs in files and its holdings in SQLite on the box. It can instead keep the
bytes, and a copy of the holdings, in an Internet Computer canister, the blob canister (`canister/`
in this repo). A canister charges only for what it holds now, a blob in it can be deleted when its
last holding ends, and the bytes outlive the server: the box can be lost and rebuilt without
losing a paid blob.

The canister is deep and dumb. It holds bytes named by sha256 and one opaque record per holding,
under a holding key the blob app chooses, and knows no rule about retention, price or acceptance.
Its one invariant is that a blob's bytes are held exactly while it has at least one record. It
answers one permitted identity, set when it is installed, and refuses every other caller, queries
included. A controller of the canister can replace the permitted identity, so an operator can
replace a server's key; nobody else can.

## Rejected

- **The canister as the Blossom server itself.** It cannot take payment through a connector, its
  address would be public (anyone could call it, and the connector's route could be bypassed), and
  clients would have to fit the canister's message limit of about 2 MiB on every request.
- **The holding rules inside the canister.** What a payment buys, when a holding expires and what
  is taken down stay in one place, the blob app (ADR 0002). A canister that knew them would split
  the rules between two codebases that deploy separately.

## Consequences

- The canister has its own workspace and lockfile under `canister/`, so the app's `gate` job never
  builds it and needs no Internet Computer tooling. Its tests run under PocketIC in a second CI job.
- Agents work against a local network only; see `CLAUDE.md`.
- The bytes are one unbounded value per hash in a `StableBTreeMap`. Measured under PocketIC with a
  blob just under 2 MiB (`a_blob_just_under_2_mib_is_kept_and_fetched`): keeping it cost about
  4.8 billion cycles, most of which is the charge for receiving a 2 MiB message, and stable memory
  stayed at its first 8 MiB bucket per map (385 pages in all). That is good enough, so the layout
  stays as it is; chunking the bytes is not needed at this size.
