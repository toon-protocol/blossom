# Running the canister backing

The blob app can keep its blobs in a blob canister on the Internet Computer instead of on the
server's disk ([ADR 0004](adr/0004-the-blob-app-can-keep-its-bytes-in-a-canister.md)). This runbook
is the operator's: creating the canister, installing its code, setting the identity it permits,
funding it, setting its freezing threshold, replacing a server's key, upgrading the canister's
code, and moving a disk deployment over.

**Every step here is done by hand, by the operator.** An agent never runs them: it never holds a
controller key or a mainnet identity, and never buys or sends cycles (`CLAUDE.md`). The blob app
itself never sends cycles either. It only reads the balance and warns. The one exception is
[A devnet on a local IC](#a-devnet-on-a-local-ic): no mainnet, no cycles bought.

The settings are listed in the [README](../README.md#canister-backing).

## Read this first: the risks

- **An unfunded canister is frozen, then deleted with everything in it.** Below its freezing
  threshold a canister stops answering, reads included. When its cycles run out, its code and every
  blob in it are deleted, and they can't be brought back. The canister backing moves the risk from
  "the disk dies" to "nobody tops up". Treat the cycles balance as part of keeping blobs.
- **The server is still in the path.** Every read goes through the blob app, so the blob app has to
  be up. The canister keeps the bytes safe if the server is lost; it doesn't replace the server.
- **Writes are slower.** A canister write takes around two seconds on mainnet, against milliseconds
  on disk. Each paid write holds the blob app's write lock for that long, so paid writes, deletes
  and the sweep run one at a time.

## Cost

As measured on 2026-12-04, on a 13-node application subnet:

| | Cost |
| --- | --- |
| Holding bytes | about **$13.40 per GiB per year** |
| Uploading | about **$0.28 per 100 MiB** |
| Reading | nothing: reads are queries, and queries are free |

These figures move with the network's prices. Work them out again before you rely on them.

**The formula.** One trillion cycles (1T) is one XDR, fixed. On a 13-node subnet:

- holding: 317,500 cycles per GiB per second, so about 10.0T per GiB per year;
- uploading: 2,000 cycles per byte received, plus 1,200,000 cycles per call. Keeping a blob just
  under 2 MiB cost about 4.8 billion cycles in all, nearly all of it the per-byte charge;
- the canister itself: 10,000 cycles per second, about $0.42 a year, however much it holds.

Costs scale by `nodes / 13` on a bigger subnet. To get dollars, multiply XDR by the XDR's dollar
price (1 XDR was $1.338 on 2026-12-04).

**Where to read the live rates.**

- Cycle costs per operation: <https://docs.internetcomputer.org/references/cycle-costs>.
- ICP per XDR: <https://ic-api.internetcomputer.org/api/v3/icp-xdr-conversion-rates?limit=1>.
  Divide ICP's dollar price by it to get the XDR's dollar price.

**Setting the upload route's price.** The price is set in the host bundle's `connector.toml`, not
in this repo ([ADR 0005](adr/0005-the-blob-app-runs-behind-the-devnets-one-connector.md)). Price
each KiB to cover receiving it plus holding it for one retention period:

```
per KiB = 2,000 × 1,024                                       receiving it
        + 317,500 × TOON_BLOB_RETENTION_SECS / 1,048,576      holding it for one period
```

With the 30-day retention period that is 2,048,000 + 784,836 ≈ 2.83 million cycles, about
$0.0000038 per KiB at the 2026-12-04 rate. If the settlement asset's smallest unit is worth
$0.000001 (six decimals, like USDC), `per_kib` must be at least 4. The devnet's `per_kib = 10`
covers it with room to spare. Each call also costs 1,200,000 cycles, which `base` covers many
times over. Re-check this when the rates or the retention period change. Bytes are kept once
however many owners hold them, and an extend sends no bytes, so the formula errs on the safe side.

**The sweep's cost.** Each sweep pass checks the database against the canister's records. It reads
them through consensus so the answer can be trusted: one update call per 1,000 records, each taking
about two seconds on mainnet and costing cycles (not measured yet). On a large canister, a longer
`TOON_BLOB_SWEEP_INTERVAL_SECS` keeps this cheap.

## Sizing

- **One canister holds up to 500 GiB** of stable memory. Set `TOON_BLOB_STORAGE_CAP_BYTES` below
  that, with room to spare: the cap counts blob bytes only, and the canister also keeps a record per
  holding. For example, 450 GiB is `483183820800`.
- **One blob is one canister call**, so a blob can be at most 2,027,520 bytes: 2 MiB, less 64 KiB
  for the holding record and 4 KiB for the call's envelope. `TOON_BLOB_MAX_BLOB_BYTES` and
  `TOON_MIRROR_MAX_BYTES` must be at most that, or the blob app refuses to start. Their default,
  1,992,294, is under it.
- Pick a subnet whose state is well under 750 GiB. Above that, growing memory locks extra cycles
  into a reserve you can't get back.

## What you need

- `dfx`, the Internet Computer's command-line tool
  (<https://docs.internetcomputer.org/building-apps/getting-started/install>), on your own machine.
- A controller identity in `dfx` that only you hold. It is never put on the server:
  `dfx identity new operator`, then `dfx identity use operator`.
- Cycles. See <https://docs.internetcomputer.org/building-apps/getting-started/tokens-and-cycles>.
  `dfx cycles balance --network ic` shows what your identity holds.
- The canister's code, built from a checkout of this repo at the commit you run:

  ```sh
  rustup target add wasm32-unknown-unknown
  cd canister
  cargo build --locked --target wasm32-unknown-unknown --release -p blob-canister
  # The module: canister/target/wasm32-unknown-unknown/release/blob_canister.wasm
  ```

- A working directory for `dfx`, with this `dfx.json` (paths relative to it). Keep the
  directory: `dfx` writes the canister's id to `canister_ids.json` there.

  ```json
  {
    "canisters": {
      "blob": {
        "type": "custom",
        "candid": "blob.did",
        "wasm": "blob_canister.wasm"
      }
    }
  }
  ```

  Copy `canister/blob/blob.did` and the built `blob_canister.wasm` in beside it. Every `dfx`
  command below runs from that directory.

## Create the canister

1. Pick an application subnet with 13 nodes from
   <https://dashboard.internetcomputer.org/subnets>. More nodes cost more, in proportion.
2. Create the canister there, with some cycles to start:

   ```sh
   dfx canister create blob --network ic --subnet <subnet id> --with-cycles 3000000000000
   dfx canister id blob --network ic       # the canister's id: CANISTER_ID
   ```

3. Optionally, add a second controller whose key you keep somewhere else. A controller is needed
   to upgrade the code or replace the server's key; without one, neither can ever be done again.

   ```sh
   dfx canister update-settings blob --network ic --add-controller <backup principal>
   ```

## Make the server's identity

The server calls the canister as its own identity, from a key file. Make a fresh one for each
server; never reuse your controller identity.

```sh
dfx identity new blossom-server --storage-mode plaintext
dfx identity get-principal --identity blossom-server     # the server's principal
dfx identity export blossom-server > ic-identity.pem
dfx identity remove blossom-server
```

Copy `ic-identity.pem` to the server, then delete your local copy. On the server, let only the
blob app's user read it (the image runs as uid 10001):

```sh
sudo chown 10001 ic-identity.pem && sudo chmod 400 ic-identity.pem
```

The blob app logs the principal it calls as at startup (`keeping blobs in canister <id> as
<principal>`), so you can check the right key is mounted.

## Install the code and set the permitted identity

The canister answers one identity, the permitted one, and refuses every other caller, queries
included. It is set when the code is installed:

```sh
dfx canister install blob --network ic --argument '(principal "<server principal>")'
```

## Set the freezing threshold

The freezing threshold is a floor on the balance, in seconds of running costs. Below it the
canister freezes: it stops answering, and the blob app answers reads `503` and refuses uploads. The
default is 30 days. Set it long enough that you notice a frozen canister and top it up before the
cycles run out and it is deleted. 90 days is a reasonable start:

```sh
dfx canister update-settings blob --network ic --freezing-threshold 7776000
```

The floor grows with what the canister holds: at 90 days it is about 2.47T cycles per GiB held.

## Fund it

Anyone can top up any canister; you don't need to be its controller.

```sh
dfx cycles top-up <canister id> 10000000000000 --network ic     # 10T cycles
dfx canister status blob --network ic                           # balance, threshold, memory
```

The canister spends about 0.0274T cycles per GiB held per day, plus 0.00086T a day for itself.

### Watch the balance

The blob app reads the canister's status at startup and after every sweep, and logs:

```
canister status: cycles balance N, bytes held N, blob count N, runway about D days
```

The runway is how many days the balance pays for holding the bytes held now, at 317,500 cycles per
GiB per second (the 13-node rate above). It is an estimate: it leaves out the canister's own small
daily cost and the cost of uploads, and it moves with the network's prices. With nothing held it
reads `runway unbounded (nothing held)`.

When the runway is shorter than `TOON_BLOB_CYCLES_WARNING_DAYS` (default 120) it also logs:

```
warning: the canister's cycles balance N covers about D days of holding the B bytes held, under the 120-day warning: top it up, or it is frozen and then deleted with every blob in it
```

If the status can't be read (the canister is frozen, stopped or unreachable), it logs
`warning: the canister's status could not be read: <error>` and carries on.

**Set the warning days.** The canister freezes once its balance falls below the freezing threshold,
so the warning has to come before then, with time left to act:

```
warning days = freezing threshold in days + days you need to notice and top up
```

The default, 120, is the 90-day threshold above plus 30 days. Raise it if you set a longer
threshold or need longer to react. Because the runway is worked out from the bytes held, the
warning keeps pace as the canister grows; you don't have to retune it.

**A fixed level, if you want one.** `TOON_BLOB_CYCLES_WARNING_LEVEL` is optional and has no
default. When set, the app also logs
`warning: the canister's cycles balance N is below the warning level L: ...` below it. A fixed level
does not grow with the canister. With a 90-day threshold and 14 days to react, a level has to be
about 2.9T per GiB held, so 5T, for example, stops being enough **above** about 2 GiB held. The
runway warning has no such limit.

The blob app only logs. Nothing alerts you unless you watch the log, so point your log alerts at
the word `warning:`.

## Run the blob app on the canister

`deploy/docker-compose.yml` reads the canister settings from `deploy/.env`, marked `canister
backing`. With `BACKING` unset it keeps blobs on disk.

1. Put the server's key file on the host (above). Create it before `docker compose up`: a bind
   mount of a missing file makes an empty directory instead.
2. Add to `deploy/.env`:

   ```sh
   BACKING=canister
   CANISTER_ID=<canister id>
   IC_IDENTITY_FILE=/root/ic-identity.pem
   ```

   `IC_URL` defaults to mainnet's API address, `https://icp-api.io`.
3. Start it: `docker compose up -d`. To move an existing deployment, follow
   [Move a disk deployment over](#move-a-disk-deployment-over) instead.

`.env` is gitignored, so the switch leaves the checkout clean and a host that runs
`deploy/auto-apply.sh` keeps applying.

### When startup is refused

With the canister backing the blob app checks everything before it takes a payment. If anything is
wrong it exits before it listens, with one of these:

| Message | What to do |
| --- | --- |
| `TOON_BLOB_CANISTER_ID is needed with TOON_BLOB_BACKING=canister` (or `TOON_BLOB_IC_URL`, `TOON_BLOB_IC_IDENTITY_FILE`) | Set it. |
| `TOON_BLOB_MAX_BLOB_BYTES (...) is N bytes, over the 2027520 bytes one canister call can carry ...` (or `TOON_MIRROR_MAX_BYTES`) | Lower it to at most 2027520. |
| `TOON_BLOB_IC_IDENTITY_FILE: <path> cannot be read: ...` | Mount the file; check uid 10001 can read it. |
| `TOON_BLOB_IC_IDENTITY_FILE: <path> holds no secp256k1 or Ed25519 key: ...` | Mount the PEM file `dfx identity export` wrote. |
| `the canister <id> cannot be reached: ...` | Check the network address and the host's outbound access. |
| `the canister <id> refused <principal>, the identity in TOON_BLOB_IC_IDENTITY_FILE: ...` | That principal isn't the permitted one: mount the right key, or set it with `set_permitted`. A stopped, frozen or deleted canister lands here too: check `dfx canister status`. |
| `the holdings could not be checked against the backing: <error>` | The canister answered the first check but not the records listing. Retry; check its status. |

## Write deadline

A paid write waits at most `TOON_BLOB_CANISTER_WRITE_DEADLINE_MS` (default 3,000 ms) for the
canister to confirm it. Past that the upload is refused `504` with an `R00` reason, nothing is
recorded and the payer isn't charged.

Why 3 seconds: on a local test network a write took about 0.2 to 0.25 s end to end, even for a
1.9 MB blob. Mainnet adds about 2 s for consensus, so about 2.3 to 2.5 s is expected; this has not
been measured on mainnet yet. The deadline must also sit inside the connector's packet deadline.
The shortest a client sets is 10 s, less 1 s for each hop. The media route can spend up to
`TOON_BLOB_MEDIA_DEADLINE_MS` (5 s) optimizing before it writes, so 5 s + 3 s = 8 s fits under 9 s.

If uploads are refused with `504 R00` while the canister is healthy, the deadline is too tight for
your subnet. Raise it only if the media deadline plus the write deadline stays under 9 s; lower the
media deadline to make room.

**A refused write can still land.** A write that missed the deadline may still reach the canister
later. The next sweep, or the next restart, finds it and adds it as a holding. That owner then holds
the blob, unpaid, until the holding expires one retention period later. It is bounded, and you pay
to keep those bytes for that period.

## Replace a server's key

Do this when you move to a new server, or if a key may have leaked.

1. Make a new server identity (above) and put its key file on the host.
2. Stop the blob app: `docker compose stop blossom`.
3. As a controller, permit the new principal. From that moment the old key is refused for
   everything, reads included:

   ```sh
   dfx canister call blob set_permitted '(principal "<new server principal>")' --network ic
   ```

4. Point `IC_IDENTITY_FILE` at the new file and `docker compose up -d`. Check the startup line
   names the new principal.
5. Destroy the old key file.

If the old key leaked, do step 3 first, right away.

## Lose a server

The canister holds the bytes and a copy of every holding. Start the blob app on a new server with
the same canister and a permitted key (replace the key if the old one is gone with the server), on
an empty volume. At startup it rebuilds every holding from the canister and logs
`holdings checked against the backing: N added, N dropped, N corrected`. Owners see the same blobs
and lists as before.

Reports are not rebuilt: they live only in the server's database.

## Upgrade the canister's code

Blobs and holdings are in stable memory and survive an upgrade, and so does the permitted identity.

1. Build the new module (above) and copy it into the `dfx` directory.
2. Stop the canister. While it is stopped the blob app refuses uploads (`504`, not charged) and
   answers reads `503`; nothing is lost.

   ```sh
   dfx canister stop blob --network ic
   ```

3. Take a snapshot, so you can go back:

   ```sh
   dfx canister snapshot create blob --network ic     # prints the snapshot's id
   ```

4. Install the new code and start the canister again. The argument is the current permitted
   principal:

   ```sh
   dfx canister install blob --network ic --mode upgrade --argument '(principal "<server principal>")'
   dfx canister start blob --network ic
   ```

5. Check the module hash matches what you built: `dfx canister info blob --network ic` against
   `sha256sum blob_canister.wasm`. Check the blob app's next status line.
6. If something is wrong, stop the canister, load the snapshot
   (`dfx canister snapshot load blob <snapshot id> --network ic`) and start it. Once you are
   satisfied, delete the snapshot (`dfx canister snapshot delete blob <snapshot id> --network ic`):
   it costs cycles to keep, like the memory it copies.

## Move a disk deployment over

The `copy-to-canister` command copies every live blob and its holdings from the disk deployment in
`TOON_BLOB_STORAGE_DIR` into the canister. It checks each blob's hash before it sends it, skips what
the canister already has, and deletes nothing from disk. It copies only holdings live when it runs,
and leaves out blobs in `TOON_BLOCKED_BLOBS`. It needs the same settings as the app, including
`TOON_BLOB_BACKING=canister`; the subcommand comes after any flags.

1. Create, install, fund and set the threshold of the canister (above).
2. Lower `TOON_BLOB_MAX_BLOB_BYTES` and `TOON_MIRROR_MAX_BYTES` to at most 2,027,520 if they are set
   higher.
3. Put the key file on the host and add `BACKING=canister`, `CANISTER_ID` and `IC_IDENTITY_FILE`
   to `deploy/.env` (see [Run the blob app on the canister](#run-the-blob-app-on-the-canister)).
   On a host with auto-apply, stop its timer first, so it doesn't restart the app mid-copy:
   `systemctl stop toon-auto-apply-blossom.timer`.
4. Stop the blob app, so no upload arrives after the copy has read the database:

   ```sh
   docker compose stop blossom
   ```

5. Copy:

   ```sh
   docker compose run --rm blossom copy-to-canister
   ```

   It prints `copied <hash>` or `skipped <hash>` for each blob, `failed <hash>: <reason>` on
   stderr for each one that failed, and ends with `copied N blob(s), skipped M, failed K`. It exits
   non-zero if any blob failed. Each blob may take up to 60 s.
6. Run it again until it reports `copied 0 blob(s), skipped N, failed 0`. Re-running is safe; it
   picks up where it stopped.
7. Start the blob app on the canister, on the same volume: `docker compose up -d`. Check the
   startup lines (`keeping blobs in canister ...`, `canister status: ...`) and read back a blob you
   know.
8. Start the auto-apply timer again.

The blob files stay on the volume under `/data/blobs`. Delete them by hand once you are satisfied;
the command never does. Until the first new upload you can go back by removing `BACKING=canister` from `.env`:
disk still holds everything. After that, going back loses the new blobs: nothing copies from the
canister back to disk.

## A devnet on a local IC

A devnet can keep its blob canister on a local IC that runs beside the blob app, instead of on
mainnet ([ADR 0006](adr/0006-a-devnets-blob-canister-runs-on-a-local-ic.md)). The TOON devnet
doesn't: its canister is on a 13-node mainnet subnet
([ADR 0007](adr/0007-the-devnets-blob-canister-is-on-a-13-node-mainnet-subnet.md)). It runs the same
canister code and the same backing, costs no cycles, and needs no mainnet identity, so an agent may
do these steps (local network only, `CLAUDE.md`). The local IC is the `ic` service in
`deploy/docker-compose.yml`, behind the `local-ic` profile.

What it doesn't show: mainnet's write time (about 0.2 s locally against about 2 s), real cycle
costs, and the mainnet root key. Every blob is in the `ic_state` volume: lose it and they are lost,
as with the disk backing's volume. The local IC needs about 500 MB of memory at rest.

You need `icp` (icp-cli) on your own machine and SSH access to the host.

1. Add to `deploy/.env` and start the local IC alone:

   ```sh
   COMPOSE_PROFILES=local-ic
   ```

   ```sh
   docker compose up -d ic
   docker compose exec ic cat /app/status/status.json     # once it exists, the network is up
   ```

   Its `root_key` stays the same across restarts, because its state is on the volume.
2. From your machine, open a tunnel to it, and keep it open for the next steps:

   ```sh
   ssh -N -L 4943:127.0.0.1:4943 root@<host>
   ```

3. Make the server's identity ([above](#make-the-servers-identity)) and note its principal.
4. Create and install the canister on the local IC. The anonymous identity is funded there, and
   it is the canister's controller. `ROOT_KEY` is the `root_key` from step 1:

   ```sh
   NET="-n http://127.0.0.1:4943 -k $ROOT_KEY"
   icp cycles mint --cycles 100T $NET --identity anonymous
   icp canister create --detached --cycles 50T $NET --identity anonymous   # prints CANISTER_ID
   icp canister install $CANISTER_ID $NET --identity anonymous \
     --wasm blob_canister.wasm --args '(principal "<server principal>")'
   ```

5. Add to `deploy/.env`, then follow [Move a disk deployment over](#move-a-disk-deployment-over)
   from its step 2 (skip its `.env` lines: these replace them):

   ```sh
   BACKING=canister
   CANISTER_ID=<canister id>
   IC_URL=http://ic:4943
   IC_ROOT_KEY=<root_key from step 1>
   IC_IDENTITY_FILE=/root/ic-identity.pem
   ```

   The blob app checks the network's answers against `IC_ROOT_KEY` (`TOON_BLOB_IC_ROOT_KEY`); it
   never asks a network that is not on loopback for its key.

The canister's controller is the anonymous identity on that local network, so anyone who can reach
the local IC can upgrade it or change the permitted identity. That is why its port is published on
the host's loopback only. To upgrade the canister's code, open the tunnel and follow
[Upgrade the canister's code](#upgrade-the-canisters-code) with `$NET --identity anonymous`.
