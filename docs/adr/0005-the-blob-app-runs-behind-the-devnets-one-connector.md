# The blob app runs behind the devnet's one connector

The blob app runs behind the devnet's one connector, the relay's, and ships no standalone bundle.
Its deploy files stand up only the blob app, which joins the `edge-blossom` network.

Nobody operated the standalone bundle, and its pins drifted because nothing ran them. Only
echo_merchant keeps a standalone bundle, as the run-it-yourself demo.

Prices and handler URLs are owned by the bundle that hosts the connector (the relay's bundle test
pins the three `g.toon.blossom.*` routes and their `http://blossom:3001/...` handlers). This repo
guards only its half of the contract: the `blossom` service, its alias on `edge-blossom`, the write
port 3001, the `blob_data` volume and the paid paths the app serves. The auto-apply script always
passes `-f docker-compose.yml`, so a stale `COMPOSE_FILE` in the host's `.env` is harmless.

A future review should not suggest restoring bundle parity.
