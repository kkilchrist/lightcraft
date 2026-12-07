# Originals in a bucket

A library can keep photos whose original is an object in a bucket you own: AWS S3, Cloudflare R2, Backblaze B2 or
another S3-compatible service. The catalog, edits, thumbnails and smart previews stay on this computer; the
original is read from the bucket only when it is needed, in part (headers, embedded previews) or whole (into a
local cache of originals). This is the read side: adding photos that are already in a bucket ("adopting" it).
Uploading originals into a bucket is not built yet (see [Not yet](#not-yet)).

Native builds only (desktop app, `lightcraft-cli`, MCP). The browser build has no bucket support.

## Where a photo is

A photo in a bucket has the catalog path

```
bucket://<reference>/<key>
```

`<reference>` is the id of one of the library's bucket references (1 to 32 of `a-z`, `0-9` and `-`); `<key>` is
the object's full key, stored as it is (no percent-encoding: `/`, spaces, `#`, `?`, unicode and a key that looks
like another URL all survive). `crates/engine/src/bucket/location.rs` holds the one parser and the one formatter.

People and logs see the bucket's own address instead: `s3://<bucket>/<key>`, `r2://<bucket>/<key>` or
`b2://<bucket>/<key>`, from the reference's provider. Never an `https://` URL, a signed URL or a credential.

## References and credentials

A library keeps its bucket references in its `prefs.json` (`buckets`), with the cache's size limit:

```json
{
  "buckets": [
    {"id": "main", "provider": "s3", "endpoint": null, "region": "us-west-2", "bucket": "my-photos",
     "prefix": "", "readProfile": "s3-read", "writeProfile": "s3-upload"}
  ],
  "bucketCacheMb": 20000
}
```

`readProfile` and `writeProfile` name sections of the credentials file on this computer; the library never holds
a key. `prefix` is where the library's photos are in the bucket (what `bucket.list` and `bucket.add` start from):
no leading `/`, no `.` or `..` segment, no control character (a reference with another is skipped when the library
opens); locations always hold the full key.

The credentials profile on this computer is the only authority on where requests go: provider, endpoint, region and
bucket all come from it, never from the library. A library is a folder that is copied and shared, so the reference's
`provider`, `endpoint`, `region` and `bucket` are only a record of what it expects, for display and for a check:
when the reference is used, a provider, endpoint (compared trimmed, with the scheme and host in lower case and no
trailing `/`; none recorded stands for the provider's default) or bucket that differs from the profile's refuses it
with `bucket reference '<id>' doesn't match the credentials profile '<profile>' on this computer (<what>)`, before
any request. `bucket.connect` records the profile's values.

The credentials file is `$LIGHTCRAFT_BUCKET_CREDENTIALS` when that is set, else `bucket-credentials` in the
configuration folder. It is an INI-like file of `[profile]` sections:

```ini
[s3-read]
provider = s3          # s3 | r2 | b2 | other
region = us-west-2
bucket = my-photos
key_id = ...
secret = ...
# endpoint = https://<account>.r2.cloudflarestorage.com   (R2, B2 and others)
# addressing = path | virtual
```

Error messages name the file and the profile, never a line of it; `bucket.references` lists section names only.

## The cache of originals

Whole originals are downloaded into a cache folder chosen per computer, never by a library:
`$LIGHTCRAFT_BUCKET_CACHE_DIR` (absolute), else `bucket-originals` in the cache folder of this computer. The folder
is made with a marker file, `.lightcraft-bucket-cache`; an existing folder without it is used only when it is empty,
and one with other files in it is refused (`bucket.cache` reports `error`), never cleaned. Only files of the cache's
own layout are ever removed (below), regular files at exactly that depth, never through a symbolic link. Each key is a file `<reference>/<2 hex>/<sha256 of the key>.<extension>` (the name comes from the key's hash, never
from the key; an index entry whose reference id isn't valid is ignored); a download in progress is
`*.partial` and never counts. `index.json` in the folder keeps each file's size, ETag, last use and pin, written
atomically. After each download, the least recently used files are removed until the cache is under
`bucketCacheMb` (default 20000 MB). Never removed: a file pinned as waiting for its upload, a file a load has open,
the file just downloaded.

## What is read from the bucket

| Work | Original in the cache | Original only in the bucket |
|---|---|---|
| Rendering a photo with a smart preview | the original | the smart preview: no request |
| Grid thumbnail of a raw (its embedded preview) | the cache file | ranged reads of the header and the preview |
| Grid thumbnail of a HEIF | the cache file | ranged reads of its own thumbnail |
| Other thumbnails, full decodes, in the background | the cache file | `BUCKET_REMOTE`: no download |
| Opening, editing at 1:1, export, Convert to DNG, Photo Merge, AI Denoise, All Metadata (asked for) | the cache file | the original is downloaded first, with a `bucketDownload` row (bytes, cancellable) |
| `bucket.add` (import in place) | the cache file | HEIF: ranged (`header`); raw: ranged headers (`planned`); else downloaded (`whole`) |

Background work never downloads a whole original: the grid's thumbnails, the background preparation's builds, the
smart-preview look refresh, the face scan. A photo with a smart preview renders from it while its original is only
in the bucket, as it does for an original on a drive that is offline.

A ranged read sends `If-Match` with the ETag first seen: an object replaced in between is an error, never a mix of
two versions. Small reads are gathered into 256 KiB blocks. In the background a file is not read past 75 % of its
size in ranges; an interactive reader that asks for half of it or more gets the whole original downloaded instead.

### Reachability

A request that finds the bucket unreachable (no connection, DNS, timeout) marks the reference unreachable for 15
seconds: loads in that time fail at once with `BUCKET_OFFLINE` and send nothing. The first load after that tries
again. Smart previews and cached originals keep working meanwhile.

## States

`bucket.status` reports each photo's state, from memory (no request):

| `state` | Meaning |
|---|---|
| `local` | The original is in the cache. |
| `remote` | Only in the bucket. |
| `downloading` | Being downloaded: `done`, `total` bytes. |
| `pendingUpload` | In the cache waiting for its upload (pinned). |
| `uploading` | Being uploaded: `done`, `total` bytes (with an upload queue registered). |
| `unreachable` | The reference is in its backoff after an unreachable answer. |

## Errors a frontend matches

The whole error string is one of these when it is about the bucket (`crates/engine/src/media/render.rs`):

| Constant | Text |
|---|---|
| `BUCKET_REMOTE` | `the original is in the bucket; it isn't downloaded in the background` |
| `BUCKET_OFFLINE` | `the bucket can't be reached` |
| `BUCKET_CANCELLED` | `the download of the original was cancelled` |

## What a photo in a bucket can't do

These need a file on this computer and refuse with `<what> isn't available for a photo in a bucket`:

| Feature | Command |
|---|---|
| Rename | `cmd:photo.rename`, `cmd:photo.renamePreview` |
| Move to a folder | `cmd:photo.moveToFolder` (a bucket photo, or a `bucket://` destination) |
| Rename or move a folder | `cmd:folder.rename`, `cmd:folder.move` (a `bucket://` folder) |
| Synchronize a folder | `cmd:folder.scanChanges`, `cmd:folder.synchronize` (a `bucket://` folder) |
| Duplicate the file | `cmd:photo.duplicate` |
| Save or read an XMP sidecar | `cmd:photo.saveMetadataToFile`, `cmd:photo.readMetadataFromFile` (with local photos too: those are done and the bucket ones listed in `failed`) |
| Locate the original | `cmd:photo.relink` |
| Open in another application, show in the file manager | `cmd:app.showInFinder`, Open Original in Other Editor |
| Export into the original's folder | `cmd:app.export` with `destinationMode: sameAsOriginal` |

Automatic XMP writing passes a photo in a bucket by quietly (its settings live in the library). A photo in a bucket
is never under Missing Photos and is not offered to Find Missing Photos. The focus-point scan leaves it out (its
point is what the import read). Edit Copy for External Editor, Convert to DNG and Photo Merge write their file into
`Originals/` in the library's folder instead of beside the original. Export of a photo in a bucket is made from its
original, never from its smart preview: with the bucket unreachable it fails with `BUCKET_OFFLINE`.

## Commands

Every command below is in `lightcraft-cli run`, MCP and the desktop app's control channel. `ref` is a reference id.

### `cmd:bucket.connect`

Adds a reference (or replaces the one with the same id) after listing one page of the bucket at its prefix. Its
provider, endpoint, region and bucket are recorded from the read profile; when the call states any of them, they
must match the profile.

```json
→ {"id": "main", "readProfile": "s3-read", "writeProfile": "s3-upload", "prefix": "adopt/"}
← {"reference": {"id": "main", "provider": "s3", "endpoint": null, "region": "us-west-2",
                 "bucket": "my-photos", "prefix": "adopt/", "readProfile": "s3-read", "writeProfile": "s3-upload"},
   "display": "s3://my-photos/adopt/", "folders": 2, "objects": 0}
```

Optional: `provider`, `bucket`, `region`, `endpoint` (checked against the profile). Errors: an unknown profile,
an invalid id or prefix, a stated value the profile doesn't have, a bucket that refuses the listing.

### `cmd:bucket.disconnect`

Removes the reference from `prefs.json` only. Photos stay; they load again once a reference with the same id is
connected.

```json
→ {"ref": "main"}
← {"removed": "main", "photos": 120}
```

### `cmd:bucket.references`

```json
→ {}
← {"references": [{"id": "main", "provider": "s3", "endpoint": null, "region": "us-west-2", "bucket": "my-photos",
                   "prefix": "adopt/", "readProfile": "s3-read", "writeProfile": "s3-upload",
                   "display": "s3://my-photos/adopt/", "photos": 120, "offline": false}],
   "credentialsFile": "/Users/me/.config/lightcraft/bucket-credentials",
   "profiles": ["s3-read", "s3-upload"]}
```

### `cmd:bucket.profile`

What a credentials profile on this computer points at, read from the credentials file (no request), never a key or
a secret: the Connect Bucket dialog shows it read-only once a profile is picked.

```json
→ {"name": "s3-read"}
← {"name": "s3-read", "provider": "s3", "bucket": "my-photos", "region": "us-west-2", "endpoint": null,
   "display": "s3://my-photos/"}
```

### `cmd:bucket.list`

One level by default (folders by `/`); `recursive: true` for everything under the prefix. At most `max` (10000)
objects.

```json
→ {"ref": "main", "prefix": "adopt/test-shots/01-arw-compressed-hq-a/"}
← {"ref": "main", "prefix": "adopt/test-shots/01-arw-compressed-hq-a/",
   "display": "s3://my-photos/adopt/test-shots/01-arw-compressed-hq-a/",
   "folders": [],
   "objects": [{"key": "adopt/test-shots/01-arw-compressed-hq-a/DSC00001.ARW", "name": "DSC00001.ARW",
                "size": 41323520, "photo": true, "inLibrary": null, "local": false}],
   "truncated": false}
```

### `cmd:bucket.add`

Adds objects as photos in place (import mode add: duplicates by path skipped, `preset` and `keywords` applied, one
undo step). `keys` names objects; without it, the photo objects under `prefix` (one level unless `recursive`). A
`bucketAdd` row on the activity stack counts the files and can stop the import.

```json
→ {"ref": "main", "prefix": "adopt/test-shots/01-arw-compressed-hq-a/"}
← {"imported": [41, 42], "duplicates": [], "restored": [], "failed": [],
   "files": [{"key": "adopt/test-shots/01-arw-compressed-hq-a/DSC00001.ARW",
              "path": "bucket://main/adopt/test-shots/01-arw-compressed-hq-a/DSC00001.ARW",
              "location": "s3://my-photos/adopt/test-shots/01-arw-compressed-hq-a/DSC00001.ARW",
              "id": 41, "route": "planned", "bytes": 262144, "size": 41323520}],
   "routes": {"planned": {"files": 2, "bytes": 524288, "objectBytes": 82647040}},
   "cancelled": false}
```

`route` is how the file was described: `header` (a HEIF's boxes, ranged), `planned` (a raw's headers, ranged),
`whole` (downloaded into the cache), `null` when it was not read (a duplicate). `bytes` is what was read for it.

### `cmd:bucket.status`

```json
→ {"ids": [41, 7]}
← {"photos": [{"id": 41, "state": "remote", "path": "bucket://main/adopt/…/DSC00001.ARW",
               "location": "s3://my-photos/adopt/…/DSC00001.ARW", "ref": "main",
               "key": "adopt/…/DSC00001.ARW", "smartPreview": false}],
   "notInBucket": [7]}
```

A downloading photo adds `"done"` and `"total"` (bytes).

### `cmd:bucket.fetch`

Downloads the originals now, one after another, and returns when done. Each has a `bucketDownload` row (bytes); a
`bucketFetch` row counts the photos. Cancelling either stops it.

```json
→ {"ids": [41, 42]}
← {"fetched": [{"id": 41, "bytes": 41323520, "ms": 3120}], "alreadyLocal": [42], "failed": [], "notInBucket": []}
```

`failed` entries carry `error`, often one of the sentinels.

### `cmd:bucket.evict`

Removes cached originals (of `ids`, else all). The originals stay in the bucket.

```json
→ {"ids": [41]}
← {"evicted": 1, "bytes": 41323520, "kept": []}
```

`kept` lists `{path, reason: pendingUpload | inUse}`.

### `cmd:bucket.cache`

Reports the cache; with `limitMb` or `reset` (the default limit), saves the limit in `prefs.json` and applies it.
The folder is not a library setting (`dir` is refused): set `LIGHTCRAFT_BUCKET_CACHE_DIR`.

```json
→ {"limitMb": 5000}
← {"dir": "/Volumes/Big/LightCraft originals", "limitBytes": 5242880000, "usedBytes": 41323520, "files": 1,
   "pinned": 0, "limitMb": 5000, "usedMb": 39.4}
```

`error` is added when the folder is not in use (one with other files in it, a symbolic link); `dir` is then
`null` and nothing is cached.

### `cmd:bucket.stats`

Requests and bytes since the session started (or the last `reset`), in total, per operation and label, and for
ranged reads the bytes fetched against the opened objects' sizes. Labels: `list`, `probe:<ext>`,
`thumbnail:<ext>`, `preview:<ext>`, `original:<ext>`, `other`.

```json
→ {"reset": true}
← {"total": {"requests": 14, "retries": 0, "errors": 0, "bytesDown": 812331, "bytesUp": 0, "wallMs": 2210},
   "byOp": [{"op": "get-range", "label": "preview:arw", "requests": 6, "retries": 0, "errors": 0,
             "bytesDown": 786432, "bytesUp": 0, "wallMs": 1650}],
   "ranged": [{"label": "preview:arw", "opens": 3, "requests": 6, "bytesFetched": 786432,
               "objectBytes": 123970560}],
   "reset": true}
```

### `cmd:photo.gridThumbnail`

Not bucket-specific: makes one photo's grid thumbnail as the grid does, as background work, so a script can see
what the grid would show and what it cost.

```json
→ {"id": 41, "edge": 256, "fresh": true}
← {"id": 41, "ok": true, "width": 256, "height": 171, "source": "embedded", "ms": 410}
```

## For an uploader and a UI

- Pinning: `BucketStore::pin_pending_upload(path, src)` copies `src` into the cache as the original of `path`,
  pinned (never evicted, state `pendingUpload`); `unpin(path)` once the object is verified in the bucket;
  `pending_uploads()` lists the pinned paths (they survive a restart through `index.json`).
- Progress: `register_upload_queue(Arc<dyn UploadQueue>)`. The queue reports `progress(path) -> (done, total)`
  for `uploading`, and `resume(paths)` is handed the pending paths when it is registered.
- A UI reads `bucket.status` for badges (no request), matches the three sentinels for its own text and icons, and
  shows activity rows `bucketDownload` (Unit bytes), `bucketFetch` and `bucketAdd`.

## In the window

The desktop app (and `lightcraft-cli snapshot`) shows buckets wherever the session has a bucket store; the web build
has none, so none of this shows there.

- **Sidebar ▸ Buckets**: one row per reference (its name and bucket; the `s3://` address on hover), its folders
  listed with `bucket.list`'s store call on a worker thread (`Headless::busy` waits for them), each with the number
  of library photos under it. A folder with photos not in the library offers **Add N Photos**: they are added
  where they are by the background import (activity row `import`, which counts and stops it), as `bucket.add`
  reads them. Choosing a folder that holds library photos shows them (`library.source {kind: "libraryFolder",
  path: "bucket://<ref>/<prefix>"}`). While a reference can't be reached its rows say so and offer **Try Again**.
  The context menu has Add to My Photos, Refresh and Disconnect… (a confirmation that says nothing in the bucket
  is deleted). The header's + and the last row open Connect Bucket.
- **File ▸ Connect Bucket…** (`dialog.connectBucket {name?, readProfile?, writeProfile?, prefix?}`): a name, the
  credentials profile (the profiles found; with none, the file it reads and a section to add, without values),
  an optional upload profile and folder. The profile's service, bucket, region and endpoint show read-only
  (`bucket.profile`). Connect lists the bucket on a worker thread, then runs `bucket.connect`; a refusal stays under
  the field it is about.
- **Badges** on grid cells and the filmstrip: only in the bucket (cloud), downloading or uploading (a ring that
  fills), waiting to upload (clock), unreachable (warning); downloaded shows a check only with Badges ▸ Always.
  Read from the store's memory (`BucketStore::state`), as `bucket.status`.
- **Info**: the original's `s3://` address (selectable), its state ("Original in the bucket · editing the Smart
  Preview", "Original downloaded", "Bucket can't be reached · no Smart Preview"…), its size, and Download Original
  (or Remove Download) and Build Smart Preview. No reveal or rename.
- **Loupe**: a pill while the original downloads ("Downloading original… 3.1 of 20.0 MB"), or, with no picture to
  show, why and what to do: "Bucket can't be reached · Try Again", "Download cancelled · Download Original",
  "Original in the bucket · Download Original". A photo with a Smart Preview renders from it meanwhile.
- **Settings ▸ Performance ▸ Bucket originals**: the cache's size limit (`bucket.cache {limitMb}`), what is in it,
  Clear Downloads (`bucket.evict`), the folder (read-only: it is this computer's), `bucket.cache`'s `error`, and this
  session's request counts (`bucket.stats`) with Reset Counts.
- **Filter**: `library.filter {inBucket: true | false}` and the filter bar's "In a bucket" picker. Whether an
  original is *downloaded* is not a filter: it changes outside the catalog (the cache on this computer, emptied by
  its size limit at any time), so a view or a smart album built on it would go stale without a catalog change.
  `bucket.status` answers it.
- The features that need a file on this computer (above) are off in the photo menu with the reason as their
  tooltip, and off in the menu bar.

## Not yet

- Importing local files with an upload (`bucket.import`), the upload queue, manifests.
- An export from the smart preview when the bucket can't be reached (there is no proxy-size export option yet).
- Writing XMP sidecars into the bucket.
- The object index is kept in memory only: after a restart the first read of each object asks for its size.
