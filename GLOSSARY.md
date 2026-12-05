# blossom

The TOON Protocol **blob app**: a Blossom server behind connector routes that keeps blobs people
have paid to store and serves them for free. Connector terms (**App**, **Route**, **Handler**,
**Price**, **Charge**) are defined in the connector's `CONTEXT.md` and are not repeated here.

## The app

**Blob app**:
This app: the one that keeps paid blobs and serves them by hash.
_Avoid_: Blob server, Blossom server, media server, store

**Bundle**:
One connector and the TOON apps behind it, stood up together. The blob app ships no bundle of its
own: it runs behind another app's connector.
_Avoid_: Stack, deployment

**Shared edge**:
The external network (`edge-blossom`) the host bundle's connector delivers to the blob app on. It
is no longer a mode.
_Avoid_: Shared connector mode, co-hosting

**Store**:
The separate Arweave upload app (toon-protocol/store) behind `g.toon.store`; never this app.
_Avoid_: Using "store" for this app, its routes or its blobs

## Blobs

**Blob**:
The bytes of a file, kept outside any event and addressed by their sha256 hash.
_Avoid_: File, attachment, media, upload (as a noun)

**Holding**:
One owner's paid claim on a blob, with its own expiry. A blob's bytes are kept while any holding
on it is live.
_Avoid_: Lease, pin, copy, subscription

**Paid write**:
What the upload, mirror and media routes share once each has turned its request into bytes, a
declared type, an owner and a payment: it verifies the payment statement and authorization,
matches the hash, has Keeping accept the blob, and answers with the descriptor and `Sunset`.
_Avoid_: Upload pipeline

**Keeping**:
What the blob app keeps and for how long: the module that owns blob bytes, holdings, takedowns and
the write lock, and offers accepting a paid blob, ending a holding, takedown, sweep, blob read, list
and preflight. Every operation takes the current time.
_Avoid_: Store, storage layer

**Backing**:
Where the blob app keeps blob bytes, under Keeping: either the **disk backing** (files on the
server, with the holdings database as the only record) or the **canister backing** (the blob
canister, which also keeps a copy of each holding). Nothing above Keeping knows which is in use.
_Avoid_: Store, storage backend, provider

**Owner**:
The Nostr pubkey that signed the upload authorization behind a holding; the only party who may
end that holding.
_Avoid_: Uploader, author, payer

**Payer**:
The channel key the connector states paid for a request. Recorded, never an identity.
_Avoid_: Owner, customer

**Retention period**:
The fixed span of time one paid upload adds to its holding, set by the operator.
_Avoid_: TTL, lease

**Blob reference**:
An event's naming of a blob by its hash. It is data only: it neither requires the blob app to hold
the blob nor keeps it held.
_Avoid_: Dependency, attachment

## Routes and reads

**Upload route**:
The paid route by which a blob is written, priced by the blob's size.
_Avoid_: Store route, blob route, upload endpoint

**Mirror route**:
The paid route by which the blob app fetches a blob from another server itself, at a flat price
that buys up to a size limit.
_Avoid_: Copy route, import

**Media route**:
The paid route by which an image is optimized before it is kept, priced by the input's size.
_Avoid_: Transcode route, processing

**Blob read**:
A fetch of a blob by its hash from the public host; free, and never a route.
_Avoid_: Get route, download

**Preflight**:
A free check, on the public host, of whether a paid request would be accepted, run before paying.
_Avoid_: Quote, dry run

## Moderation

**Report**:
A signed complaint about a blob, kept for the operator. It never removes anything by itself.
_Avoid_: Flag, takedown

**Takedown**:
The operator's removal of a blob by hash, which ends every holding on it and refuses that hash
from then on.
_Avoid_: Ban, block, delete
