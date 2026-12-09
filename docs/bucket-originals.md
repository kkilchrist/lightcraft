# Originals in a bucket

A library can keep photos whose original is an object in a bucket you own: AWS S3, Cloudflare R2, Backblaze B2 or
another S3-compatible service. The catalog, edits, thumbnails and smart previews stay on this computer; the
original is read from the bucket only when it is needed, in part (headers, embedded previews) or whole (into a
local cache of originals). Photos get there two ways: adding photos that are already in a bucket ("adopting" it,
`bucket.add`), or importing local files while their originals are copied into the bucket (`bucket.import`, see
[Importing with upload](#importing-with-upload)).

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

A library keeps its bucket references in its `prefs.json` (`buckets`):

```json
{
  "buckets": [
    {"id": "main", "provider": "s3", "endpoint": null, "region": "us-west-2", "bucket": "my-photos",
     "prefix": "", "readProfile": "s3-read", "writeProfile": "s3-upload"}
  ]
}
```

What belongs to this computer is never in a library (a library is copied and shared): the cache of originals' size
limit and the two limits on downloads nobody was asked about (`bucket-settings.json`), the references this computer approved
(`bucket-approvals.json`), and the originals waiting for their upload (the folder `bucket-pending`), all in this
computer's LightCraft settings folder. A `bucketCacheMb` an older library has in its `prefs.json` is ignored.

### Approval on this computer

A reference read from a library's `prefs.json` makes no request until this computer approves it: `bucket.connect`
(which records it) or `bucket.approve {ref}` (which checks it against this computer's credentials file, no request).
Until then `bucket.references` says `needsApproval: true`, its photos load as unreachable, and the window's Buckets
shows Connect on This Computer…. An approval is of the reference as it is: one whose provider, endpoint, bucket,
prefix or profiles changed in the library needs approving again. `bucket-approvals.json`:

```json
{"format": "lightcraft-bucket-approvals", "version": 1,
 "approvals": [{"library": "/Users/me/Pictures/LightCraft Library", "reference": "main", "readProfile": "s3-read",
                "writeProfile": "s3-upload", "provider": "s3", "bucket": "my-photos", "endpoint": "", "prefix": "",
                "approved": "2026-12-07T11:35:24Z"}]}
```

A reference with no provider or no bucket is refused when the library opens (skipped, logged), as one with an invalid
id or prefix is.

### A library on a second computer

A library copied to another computer brings its connections, never its keys. There the credentials file is missing,
or has no section of the name a connection reads with (`readProfile`). LightCraft treats both as one state, "this
computer has no keys for the bucket", found without a request:

- It is found once per connection, when the connection is first asked for something, and looked at again only when
  the credentials file's date or length changes, or after keys are saved. The log has one line per connection per
  change (the file's path and the profile's name, never a value), not one per photo or per render.
- Loads of its photos fail with `BUCKET_NO_KEYS` and send nothing. `bucket.status` says `noKeys`, and
  `bucket.references` says `keys: "noFile"` or `"noSection"` (it reads the file when asked, so it is right before
  anything was loaded). Photos with a Smart Preview or a downloaded original keep working, as while a bucket can't
  be reached.
- A file that is there with the section in it, but unreadable, malformed or for another bucket, is not this state: it
  keeps its own error.

The window says it in Buckets (a row "No keys on this computer" under the connection), on the photo (its badge, the
loupe, the Info panel) and offers **Add Keys…** in each place (`dialog.connectBucket {reference: "main"}`; a key is
never a parameter). Add Keys… is the New Credentials form set for that connection: the service and the bucket are
the connection's and are shown read only, what the library records of the address is filled in (S3's region, R2's
address in Account ID, B2's or another server's endpoint), and the person types the two keys. On Connect:

1. What was typed must reach the bucket the connection records (service, endpoint and bucket, the rule every
   connection is made under). Otherwise it is refused before any request and nothing is saved.
2. The bucket is listed with the typed keys on a worker thread. A refusal saves nothing and stays under its field.
3. The keys are saved as the section the connection reads with. A section of that name that is already in the file
   is never overwritten: the form isn't offered then, and a save that finds one refuses, naming the profile and the
   file. Edit the file by hand to change a profile.
4. `bucket.approve` runs for the connection, so typing its keys here is this computer's approval of it. Keys alone
   approve nothing: a connection that has its keys and no approval still makes no request.

Then the state clears and the photos load, with no restart. Keys put into the file by hand are noticed the same way
within a couple of seconds. A connection that uploads with another profile (`writeProfile`) which is missing too
gets a checkbox, Also upload with these credentials, that saves the same keys under that name as well; left off,
reading works and uploads wait, saying why. `bucket.approve` no longer refuses a connection because its upload
profile isn't on this computer at all (one that is there and can't be read still refuses it).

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

The file need not be written by hand: File ▸ Connect Bucket… takes new credentials and saves them as a profile (see
[In the window](#in-the-window)). What it saves is one `[name]` section, added after everything already in the file: every
other byte of the file is kept, comments included, and a section that is already there is never overwritten (the new
one is named after the connection, then `name-2`, `name-3`…). The file is written whole to a temporary file beside
it, created readable and writable by its owner only (mode 0600 on Unix, whatever the old file's mode was), and renamed
into place; the file and its folder are made when they aren't there. A file that can't be read as it is (a line that
is neither a section, a setting nor a comment) is not added to. On Windows no mode is set: the file has its folder's
permissions.

A key never goes through a command. Commands are logged, can be recorded, and are open to agents over MCP, so no
`bucket.*` command takes a key or a secret, and `dialog.connectBucket` doesn't either: the secret is typed into the
dialog, held there for as long as the form is shown, and handed to the bucket store by a plain function call
(`BucketStore::check_profile`, then `BucketStore::save_profile`), which automation cannot call. A script or an agent
that connects a bucket names a profile that is already in the file (`bucket.connect {readProfile}`), or opens the
dialog and types into its fields as a person would (`ui.text`: what is typed that way travels through the control
channel).

## The cache of originals

Whole originals are downloaded into a cache folder chosen per computer, never by a library:
`$LIGHTCRAFT_BUCKET_CACHE_DIR` (absolute), else `bucket-originals` in the cache folder of this computer. The folder
is made with a marker file, `.lightcraft-bucket-cache`; an existing folder without it is used only when it is empty,
and one with other files in it is refused (`bucket.cache` reports `error`), never cleaned. Only files of the cache's
own layout are ever removed (below), regular files at exactly that depth, never through a symbolic link. Each key is a file `<reference>/<2 hex>/<sha256 of the key>.<extension>` (the name comes from the key's hash, never
from the key; an index entry whose reference id isn't valid is ignored); a download in progress is
`*.partial` and never counts. `index.json` in the folder keeps each file's size, ETag and last use, written
atomically and merged under `index.lock` with what another LightCraft process wrote meanwhile (neither loses the
other's downloads). An `index.json` that doesn't read is set aside as `index.json.bad-<seconds>` and the cache is
rebuilt from the files of its layout (they count, and are evicted first; `bucket.cache` says so in `notice`). After
each download, the least recently used files are removed until the cache is under this computer's limit
(`bucket.cache {limitMb}`, saved in `bucket-settings.json`; `$LIGHTCRAFT_BUCKET_CACHE_MB` overrides it; default
20000 MB). Never removed: a file a load has open, the file just downloaded. Originals waiting for their upload are
not in this cache at all (below).

A cache folder (or upload folder) on a drive that isn't connected (`/Volumes/<name>`, `/mnt`, `/media/<user>/…`,
`/run/media/<user>/…`, a missing Windows drive) is refused, never made on the system disk at the mount point.

## What is read from the bucket

| Work | Original in the cache | Original only in the bucket |
|---|---|---|
| Rendering a photo with a smart preview | the original | the smart preview: no request |
| Grid thumbnail of a raw with a smart preview | the cache file | the smart preview: no request |
| Grid thumbnail of a raw (its embedded preview) | the cache file | ranged reads of the header and the preview |
| Grid thumbnail of a HEIF | the cache file | ranged reads of its own thumbnail |
| Other grid thumbnails (no ranged route) | the cache file | the whole original when it is no larger than a single file downloaded without asking (default 250 MB); else `BUCKET_REMOTE` |
| Full decodes in the background | the cache file | `BUCKET_REMOTE`: no download |
| Opening, editing at 1:1, export, Convert to DNG, Photo Merge, AI Denoise, All Metadata (asked for) | the cache file | the original is downloaded first, with a `bucketDownload` row (bytes, cancellable); past what this computer downloads without asking, only once agreed to (`BUCKET_CONFIRM`, below) |
| `bucket.add` (import in place) | the cache file | HEIF: ranged (`header`); raw: ranged headers (`planned`); else downloaded (`whole`), past the limit only once agreed to (`needsDownload`) |

Background work never downloads a whole original (the background preparation's builds, the smart-preview look
refresh, the face scan, Find Similar, the loupe's look-ahead and prefetch), with one bounded exception, the grid's
thumbnails (below). The window's thread never sends a request: there a photo whose original isn't on this computer
is `BUCKET_REMOTE` (develop tools that read its picture use what is in memory, else say it isn't downloaded), and
the window downloads on a worker first where a command needs the original. A photo with a smart preview renders from it while its original is only
in the bucket, as it does for an original on a drive that is offline.

### Smart Previews made by themselves

Whenever a photo's original is on this computer whole, its Smart Preview is made from it, with nobody asking, so
the original never has to be downloaded again to look at the photo or edit it. Every whole download counts,
whoever asked for it: `bucket.fetch` and Download Original, opening a photo at full size, an export, a merge, AI
Denoise, a grid thumbnail's whole download, and an add that has to read the whole file to describe it. So does an
import into a bucket, from the copies waiting for their upload.

- The download itself only lists the arrival (`BucketStore::note_arrival`); it is never held up. The list is
  drained by the window on its frame tick, and by `bucket.fetch`, `bucket.add` and `bucket.import` as they end
  (sessions without a window). Other commands of a session without a window list arrivals and leave them for the
  next of those three.
- A photo added by ranged reads has no content hash. It gets the one an import computes, from the cached file,
  read once off the window's thread (the object's SHA-256 was already checked while it was downloaded). This is
  LightCraft's own bookkeeping: journaled, not an undo step, and not "the file was replaced", so the photo's faces
  and decoded pictures are kept. A cached file of another size than the photo records is left for Reload from Disk.
- The Smart Preview is written once, under the name its content gives. One made earlier under the name the
  photo's location gave is moved to it, not built again. When the content has one already (made here before, or
  from a file on this computer with the same bytes) nothing is built.
- The hash fill changes the photo's content key (it was its location and size, it is its content). What is kept
  under that key goes with it or is made again, by what it costs:
  - files that can only be made again from the original are kept under the new name in the same step, off the
    window's thread: the Smart Preview (above), the AI Denoise picture (`.lcdn`, written again with its new key,
    the strips copied as they are) and the AI Defringe correction (`.lcadf`). `productsKept` in the answer lists
    the photos that had one. While an AI Denoise picture is being made the hash is not filled (the window waits
    with the arrivals), so a picture is never written under a name its photo has just left.
  - the grid thumbnail, the view cache and previews are made again when next shown, from the cached original or
    the Smart Preview: no request.
  - what is only in memory and cheap is measured again when next needed: the Find Similar signature (from the
    thumbnail) and the key an AI mask's work is remembered under (the model is asked again for that photo when a
    mask is next made). Faces are kept (the fill is not "the file was replaced").
- The build is the Smart Preview one (`library.smartPreviews` with `localOnly`): one `smartPreviews` row on the
  activity stack, the same single build slot, never a download. It takes nobody's place: it starts only when no
  build runs (not the background preparation either, which it never stops) and none waits in line; until then what
  arrives stays listed and is built after, together. And it makes way: Build Previews or Build Smart Previews
  asked for while it runs starts at once, as it does over the background preparation, and is never refused with
  "a preview build is already running" because of it. What the automatic build had not got to is listed again
  and built after the one that was asked for.
- From the moment its file is read until its Smart Preview is built, the original is held in the cache: Remove
  Download and the cache limit leave it ("in use"). An original evicted before its turn (a cache much smaller than
  what a long grid scroll downloads) gets no Smart Preview this time and is not downloaded for one.
- With `"wait": true`, `bucket.fetch`, `bucket.add` and `bucket.import` answer once the Smart Previews are there:
  `"smartPreviews": {"hashed": [ids], "existing": [ids], "renamed": [ids], "built": [ids], "failed": [[id, why]]}`.
  Without it they are built in the background and the answer says `"building": [ids]` (or `"waiting"`, behind
  another build). A one-shot process that exits after the command should pass `wait`.

A photo whose original is only in its bucket is known to be at once, from memory, and its Smart Preview is loaded
before the original is tried. So neither a grid thumbnail nor opening the photo downloads the original of a photo
that has a Smart Preview, also right after a start or a Remove Download, while the background check of which
files are there has not answered yet.

A ranged read sends `If-Match` with the ETag first seen: an object replaced in between is an error, never a mix of
two versions. The client doesn't rely on the endpoint for that: it compares the ETag of every answer to such a
read (a range, and a whole download bound to a version) with the one it asked for, and treats another as the same
failed precondition, so an endpoint that ignores `If-Match` can't serve a replaced object's bytes under the size
and ETag this computer remembers. What was known of the object is then dropped and asked for afresh, and the read
is tried once more. Bytes shared between readers are kept per ETag, so they are never mixed either. In the
background a file is not read past 75 % of its size in ranges (counted in the bytes the requests carried); an
interactive reader that asks for half of it or more gets the whole original downloaded instead.

What a ranged read fetches is the bytes asked for, kept by where they are in the object for as long as the file is
open, so no byte is asked for twice:

- **Announced ranges** are fetched as they are. The readers that know their ranges ahead say so one round at a
  time (`RangeFile::prefetch`: a raw's header and preview readers, whose planner names the ranges of each round).
  Ranges at most 32 KiB apart go in one request with the bytes between them; the others are one request each (S3
  has no request for several ranges), up to 8 at once per bucket, which is the number of connections the client
  keeps open, shared by every object being read.
- **A read nobody announced** fetches what it lacks and at least 64 KiB from there, stopping at bytes already held
  and at the object's end, so a parser that walks a header in small reads makes a few requests. A read of 64 KiB or
  more is fetched as it is. A HEIF's readers take this path: their reads are already the extents they need.
- The numbers are from adding Sony a7 V files from S3 (2026-12-09), three runs each way. A compressed ARW's planner
  reads 1.53 MB in some 20 ranges: before, in 256 KiB blocks, that was 4.2 to 4.6 MB in 12 or 13 requests one after
  another; now it is 1.53 to 1.55 MB in 16 or 17 requests, the 12 of the last round at once, and adding a folder of
  them takes about a fifth less time. A lossless ARW went from 1.6 to 2.6 MB in 3 requests to 1.5 to 2.2 MB in 6,
  and a HIF's probe from 262,144 bytes in 1 request to the 155,648 it reads in 2, in the same time. The requests
  added are the small rounds and reads just past the first 64 KiB, which the first block used to cover by chance.
- The 32 KiB gap: in those files the ranges of one round are either under 1 KiB apart or over 80 KiB, a request
  there takes 30 to 100 ms, and 32 KiB take no longer than that on a 10 Mbit/s link; where downloaded bytes are
  billed (S3: about $0.09 per GB, against $0.0004 per 1,000 requests) a joined gap costs at most a few requests'
  worth. The 64 KiB read-ahead is the prefix the header readers start with, so the first small reads of a file are
  one request.

### The object index

What the bucket says of an object (its size, ETag and modification time, from a listing, a `HEAD` or a download,
and its SHA-256 where the bucket holds one: [below](#where-a-photos-sha-256-comes-from)) is
kept for the session and on this computer: `objects.json` in the folder of the cache of originals, by reference id,
bucket and key, never in a library. A later session reads a photo's ranges without asking for its size first.

- It is only a hint. A ranged read asks for the version kept (`If-Match`); when the bucket refuses (the object was
  replaced), the entry is dropped, the bucket is asked once what the object is now (`HEAD`), and the read is made
  again. An object with no ETag is not kept.
- Entries are kept per reference id and bucket (provider, endpoint, bucket name). Two libraries on one computer
  that use the same reference id for different buckets each have their own section: neither reads the other's
  entries, and neither clears them. (A file from before this, with one section per id, still reads.)
- It is written only when something in it changed (saying again what is known is not a change): when an add, a
  listing or a thumbnail pass ends, and otherwise at most every 5 seconds, never on the window's thread. Under
  `index.lock` the file is read again and merged (the entry seen last wins), then replaced atomically, so two
  processes sharing the folder keep each other's entries. While an add learns new objects the whole file is
  written again at that pace.
- An entry that is dropped (its object changed or is gone) leaves the time it was dropped, in the file and in
  memory, for 7 days. An older picture of the index never puts it back: not a write that read the file before
  the drop and is taken in after it, not another process that still holds the entry as it saw it before. A write's
  result is merged into what is in memory, never put in its place.
- The file is not read where a library opens (in the window, its thread): a worker reads it, and until it has, a
  size comes from the catalog and a read asks the bucket. A file that is missing or doesn't read is an empty index
  (the next write replaces it), and so is one over 256 MB, which is never parsed (said in the log). At most
  200,000 entries are kept, the ones seen longest ago dropped first.
- On the window's thread, where no request is sent, sizes kept here are what the sum of a download is made from,
  then the catalog's (below).

### Where a photo's SHA-256 comes from

The SHA-256 of the whole file is a photo's content identity. For a photo in a bucket it is taken from what the
bucket already holds, never from a download made to hash it. Three sources, most trusted first:

| `source` | From | Trust |
|---|---|---|
| `provider` | The service's own checksum of the whole object: response header `x-amz-checksum-sha256` (base64) of a `HEAD` or `GET` sent with `x-amz-checksum-mode: ENABLED` | The content, as long as the object's ETag is the one it was read with. Never hashed here. |
| `download` | This computer, hashing the whole object as it downloaded it, when the bucket says nothing of what it holds | The content (`verified`), for the ETag that was downloaded |
| `metadata` | The object's `x-amz-meta-content-sha256`, when it is 64 hex digits (our uploader sets it) | Its writer's word: provisional |
| `name` | The key, when it is in our uploader's layout `…originals/<2 hex>/<64 hex>[.<ext>]` and the folder is the hash's first two digits | Its writer's word: provisional |

- A provider checksum counts only when it is of the whole object: `x-amz-checksum-type: FULL_OBJECT` (S3, B2), or no type
  header and a value that is the plain 44-character base64 of 32 bytes (R2 sends no type). A multipart upload's composite checksum (`COMPOSITE`, or a
  value ending `-<parts>`) is not the file's hash and is ignored.
- The request header is sent, and the answer's checksum taken, only where the provider is known to take it
  (`Capabilities::checksum_mode`: S3, R2 and B2 yes, each measured live on 2026-12-07; any other provider no).
- The first source there is wins. When two are there and differ, none is used, and the result carries
  `sha256Warning` naming the two sources (never a value).
- A provisional value is checked the first time the whole original is downloaded for any reason (opening,
  `bucket.fetch`, an export, an add that needs the whole file): the bytes are hashed as they are written. Agreeing,
  it is `verified`; differing, it is dropped for that version of the object, with a `sha256Warning` and a line in
  the log. No download is ever started to check one. A download isn't hashed when the SHA-256 is the provider's or
  already verified.
- An object the bucket says nothing of (no provider checksum, no metadata, a name that isn't in our layout: one
  adopted where it was) has no SHA-256 until its original is downloaded whole for any reason. That download is
  hashed as it is written, and the value is kept as `download`, `verified`. No download is started for it, and the
  file is not read again for it. (A writer's word a download showed false stays dropped, as above.)
- An original this computer uploaded is known at once, without reading it back: by the provider's checksum where
  the upload carried one, else by the metadata the upload sent (`verified`, because the object was shown to be the
  file hashed here).
- A listing gives no checksum: an object only listed so far has at most its `name`'s value until a `HEAD` or a
  download says more (`bucket.add` with `keys` looks each object up; an object added from a listed folder isn't
  looked up again).
- It is kept in the object index with the ETag it belongs to, so a later session knows it without a request; a
  changed ETag drops it with the rest of the entry.

`bucket.status`, each file of `bucket.add` and each `fetched` entry of `bucket.fetch` report
`"sha256": {"value", "source", "verified"}` or `null`. The
catalog itself has no SHA-256 field yet.

### Downloads that are asked about first

Two limits, both this computer's (`bucket-settings.json` in its settings folder, never in a library), say when a
download of whole originals needs the person's agreement first:

| Constant | `bucket.cache` setting | Default | What it bounds |
|---|---|---|---|
| `MAX_UNPROMPTED_DOWNLOAD_PER_FILE` | `maxUnpromptedDownloadPerFileMb` | 250 | the largest single original downloaded whole: in every action, one photo or many, and a grid cell's thumbnail |
| `MAX_UNPROMPTED_DOWNLOAD_PER_FOLDER` | `maxUnpromptedDownloadPerFolderMb` | 1024 | what one action on several files downloads whole in all |

"Per folder" is the name the second was given, for adding a folder; it holds for **any action on several files**:
`bucket.add` of a prefix or of a list of keys, and `bucket.fetch`, an export, a Smart Preview build or another
command over several photos. For both, `0` always asks and `null` goes back to the default. Ranged reads count for
neither, and neither does an original already on this computer.

An action needs agreement when any one of its files is over the per-file limit, or (several files) its total is over
the per-folder limit. What it is told names the limit: `perFolder` when the total is over, else `perFile`.

An original's size, for this count, is the object's as this computer knows it (said in this session, or kept in
its object index), else the size the catalog records for the photo (`Photo.file_size`, written when it was added:
every computer that opens the library has it, also one with an empty object index, a new cache folder, or an
index past its cap). An original with neither is of unknown size. It is never counted as 0: an action with one
needs agreement even under both limits, and is told `unknownSize`. The count then says "at least" the known
bytes and how many are unknown. Whatever was counted, a download nobody agreed to stops once it has taken as many
bytes as the per-file limit: that is the hard stop when a recorded size turns out stale.

- `bucket.add` describes every object by ranged reads first, then looks at the ones that can only be described from
  the whole file. Without `"allowDownloads": true`: when they add up to more than the per-folder limit, none of
  them is downloaded or added; else the ones larger than the per-file limit aren't, and the smaller ones are added.
  The answer lists what was left out in `needsDownload` (`{"files": [{"key", "size": bytes | null}], "bytes",
  "unknown": how many have no size, "limit": "perFile" | "perFolder" | "unknownSize" | null}`), and the rest is
  added as usual.
- An object whose ranged reads failed because the bucket couldn't be reached is not handed to the import (its
  reader would download it whole once the bucket answers again, outside the total above). It is left out and
  listed in `failed` with `BUCKET_OFFLINE`; add again when the bucket answers.
- `bucket.fetch`, `app.export`, `library.smartPreviews`, `library.buildPreviews` (for photos with no Smart Preview),
  `photo.convertToDng`, the Photo Merge commands and `photo.allMetadata` look at the originals of their photos that
  are not on this computer. Over a limit they are refused before anything is downloaded, with `BUCKET_CONFIRM`,
  everything they would download (count and bytes) and the limit (`…: the originals need to be downloaded in full
  first: confirm the download (3 originals, 1288490188 bytes, limit perFolder)`, or with unknown sizes
  `(3 originals, at least 41323520 bytes, 2 of unknown size, limit unknownSize)`); the same call with
  `"allowDownloads": true` runs. The error's kind is `ErrorKind::ConfirmDownloads(ConfirmNeed {files, bytes,
  unknown, limit})`: code decides on that, not on the words.
- Any other load that downloads an original for the asking (opening a photo, AI Denoise, a develop tool at 1:1)
  is one photo: it downloads when that original is no larger than the per-file limit, and is refused with
  `BUCKET_CONFIRM` (`1 original, <bytes> bytes, limit perFile`) when it is larger. `bucket.fetch {"ids",
  "allowDownloads": true}` first is the way on for a script. A download that wasn't agreed to also stops once it
  has taken as many bytes as the per-file limit.
- On the window's thread no request is sent to learn a size: the object index, then the catalog, then "unknown"
  as above.
- In the window each of these opens a question, "N originals need to be downloaded in full (X GB)." and which
  limit it is past ("LightCraft asks before downloading a file larger than 250 MB." / "… before an action downloads
  more than 1.0 GB."; with sizes this computer doesn't know, "N originals need to be downloaded in full (at least
  X; M of unknown size)."), with Download and Cancel; Download runs the same action with the agreement. A command from
  the control channel gets the refusal as its answer instead, and no dialog.

### Grid thumbnails

A grid thumbnail is looked for in this order: the library's thumbnail cache; the smart preview, when the photo has
one (no request); the original's own small picture by ranged reads (a raw's embedded preview, a HEIF's thumbnail);
else the whole original, downloaded in the background only when its object is no larger than the per-file limit
(each cell is an action of its own, and is never asked about), and then rendered from the cache of originals like
any cached original. A larger one is not downloaded, and the cell shows the photo as in the bucket.

- Only a grid thumbnail's job downloads so (the grid's thumbnail and its stand-in, `photo.gridThumbnail`); any
  other work gets `BUCKET_REMOTE`.
- The download asks for the version that was sized (`If-Match` on the ETag listed or looked up) and takes at most that
  many bytes and the limit: an object replaced since, or one that says or turns out to be larger, is not downloaded
  (nothing is kept) and is looked up afresh next time.
- At most 2 such downloads run at once; another waits at most 2 seconds for its turn, then is not downloaded (so
  render workers don't queue behind downloads). They are counted under the label `thumbnail:whole` in `bucket.stats`,
  go into the cache of originals (and its limit), and show a `bucketDownload` row.
- The trade-off: a folder of formats the ranged readers can't serve (NEF, ORF, PEF, CRW, ERF, MRW, MEF, SRW, NRW,
  and raws with no embedded preview, such as some DNGs) gets thumbnails by downloading each original once, about
  10 to 50 MB each, where without it those cells stay empty until each original is opened. The per-file limit
  applies to each cell by itself and there is no total for a session. Said plainly: scrolling through a folder of
  such formats downloads every original that comes into view, each up to the per-file limit, with no question
  asked and no sum kept. What stays on disk is bounded by the cache of originals' size limit (the least recently
  used originals are evicted past it); what is transferred, and billed as egress, is not bounded at all. (A cell whose thumbnail is in the library's thumbnail cache downloads nothing; one whose
  thumbnail was cleared downloads its original again if that was evicted.) To stop it, set the per-file limit to `0`
  (`maxUnpromptedDownloadPerFileMb`): no grid cell downloads an original then, and every other whole download
  asks first. An original over the per-file limit leaves its cell empty: open the photo, build its smart
  preview, or raise that limit.
- A DNG with no preview at all (one uncompressed CFA image, as in some converted files) has no small picture to
  read: its thumbnail needs the sensor data, so the whole original, within the limit.

When photos are added (`bucket.add`) or imported (`bucket.import`), each one's grid thumbnail is made while the
bytes are in hand and kept at every grid size: from the original when it is on this computer (an import, an add
that downloaded it whole), else from ranged reads only (a raw's embedded preview, a HEIF's thumbnail; never a whole
download). Each file of the answer says so: `"thumbnail": {"stored": true, "source": "embedded", "bytesDown": 0}`
(`source`: `cached`, `embedded`, `rendered`; `stored: false` with `error` when it couldn't be made). Describing an
object and making its thumbnail read through one set of fetched bytes for the add, so no byte of it is asked for
twice (a raw's header and embedded preview are the same bytes for both); the bytes are let go as each thumbnail is
made, and at most 512 MiB of them are kept at once (past that a later reader asks again). The window does
the same off its UI thread for those commands, for Import into Bucket and for its sidebar's Add to My Photos (which
is `bucket.add` in its steps). The thumbnail cache is the library's (`thumbs/` in its cache folder): kept across restarts, at
most the library's preview cache size (Settings, default the larger of 2 GB and 1.5 MB a photo), least recently
used removed first when it is over, and emptied by clearing the preview cache.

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
| `pendingUpload` | On this computer in the folder of originals waiting to upload (below). |
| `uploading` | Being uploaded: `done`, `total` bytes (with an upload queue registered). |
| `unreachable` | The reference is in its backoff after an unreachable answer. |
| `noKeys` | Not in the cache, and this computer has no keys for its bucket ([A library on a second computer](#a-library-on-a-second-computer)), as found when the connection was last asked for something or by `bucket.references`. |
| `unknown` | Not in the cache, and the folder of originals waiting to upload can't be read now: it may wait there, so it is never said to be in the bucket. |

## Importing with upload

`bucket.import` imports local files (files and folders, folders walked as `library.import` walks them) as photos
whose original is an object the import puts in the bucket:

1. Each file is read once for its size and SHA-256.
2. Its catalog path is the object it will be: `bucket://<reference>/<prefix>originals/<first 2 hex of the
   SHA-256>/<SHA-256>.<extension in lower case>` (no `.<extension>` when the name has none of plain letters and
   digits). The photo keeps its file name (`IMG_0001.JPG`); the key never holds any of it.
3. The file is copied into this computer's folder of originals waiting to upload (`pendingUpload`, below), with a
   record of where it goes: the bucket (provider, endpoint, bucket, as this computer's credentials resolve the
   reference's read profile; its write profile must resolve on this computer to the same one, or the import is
   refused before anything is read: an import that could never upload would only keep its originals here), the
   reference, key, profiles, name, size, SHA-256, capture time, import and library. Nothing there
   is ever evicted or removed before its upload is verified.
4. The normal import runs on those paths (mode add: presets, keywords, duplicates, one undo step). Everything it
   reads (the header, the thumbnail, the metadata, and then the Smart Preview, [made by
   itself](#smart-previews-made-by-themselves)) comes from the waiting copy: no request to the bucket. The photo is
   usable at once.
5. The upload runs in the background (below). Once the object is verified the file moves into the cache of
   originals as an ordinary original (`local`), evicted like any other when the cache is over its limit, and its
   record goes.

An import that fails part-way (after the catalog took some of its photos) still queues the uploads of the photos the
library has; the others' copies are removed. The answer then carries `errors`.

Two imports at once (in one process or two) may stage the same file. Each import holds a claim on what it staged
(`claims/<nonce>.lock`, held, and `claims/<nonce>/<id>`), and a staged original is not uploaded while an import that
holds it is still deciding. An import takes a copy back only when no other import claims it and no photo was added
for it; otherwise it is kept and uploaded (when in doubt, keep and upload). An import that crashed or stopped
without deciding leaves its claim unheld: its originals are then kept and uploaded. A cancelled import takes back
what only it staged, so nothing is uploaded for photos it didn't add. An original another process uploaded
meanwhile counts as done for this import's manifest.

A file whose content is already in the library has the same object name, so it is a duplicate (`reason: path`, or
`content` for a second copy in the same import) and is not uploaded again. Files the import doesn't add (failed,
duplicates) have their copies removed.

Undo of the import removes the photos from the library only. Uploads already queued go on, and nothing in the bucket
is ever deleted (no command deletes an object; the client has no delete).

### The upload queue

At most 4 uploads at once, with one `bucketUpload` row on the activity stack (Unit bytes, the file being sent as its
detail, cancellable) while any runs. For each original:

- The object is looked up first with the reference's read profile (`HEAD`): one there with the same size, and the same
  MD5 when its ETag is one, is the same file (same name, same content) and counts as `skipped`. One that differs is a
  conflict and is never replaced.
- The upload is signed with the reference's write profile. On S3 and R2 it also carries `If-None-Match: *`, so the
  service itself refuses to replace an object; B2 answers that header with 501, so it is never sent there (the lookup
  before is what keeps an object on B2).
- On S3, R2 and B2 (`Capabilities::checksum_sha256_put`) it also carries the file's SHA-256 as `x-amz-checksum-sha256`
  (base64): the service refuses a body that differs (400 `BadDigest`, no object) and keeps the checksum with the object.
- After it, the object is checked by content, never by size alone: its size must be the file's, and then, in this
  order, the service's own SHA-256 of it (`x-amz-checksum-sha256` of the lookup) when there is one, which is proof
  by itself and a failure when it differs; else its ETag when it is the file's MD5, else its
  `x-amz-meta-content-sha256` the file's SHA-256 (only when the object looked up is the one this upload sent: its
  ETag is the one the upload was answered with), else it is read back (up to 512 MiB, in 8 MiB ranges with
  `If-Match`) and hashed. An object that can only be checked by size is `failed` ("unverified … the original is
  kept"), never counted as uploaded.
- An object found at the key before the upload (`skipped`) is the file only when the service's own SHA-256 of it
  is the file's, its ETag is the file's MD5, or its bytes read back as the file: metadata on it is whatever its writer put. An ETag of an MD5's shape that isn't the
  file's MD5 (an SSE-KMS bucket's) is not a mismatch by itself: the object is read back and its bytes decide.
- Requests are counted in `bucket.stats` under the labels `upload` (the uploads) and `upload:verify` (the lookups).

### The folder of originals waiting to upload

Per computer: `bucket-pending` in its settings folder (`$LIGHTCRAFT_BUCKET_PENDING_DIR` overrides it, unless the host
chose the folder). It is made with the marker `.lightcraft-bucket-pending`; one that exists without it is refused,
never written into. Its layout:

```
bucket-pending/
  .lightcraft-bucket-pending
  <id>.<ext>          the original (id: SHA-256 of provider, endpoint, bucket, reference and key)
  <id>.json           its record
  <id>.lock           held while a process uploads it (and while one stages it)
  <id>.done           a record whose upload is verified, being put away (finish: the record is renamed to it, the
                      file moved into the cache, then it is removed; one a crash left is removed when the folder is read)
  incoming/<token>-<n>.partial  a copy being made, named after its process (removed once that process is gone;
                      one with no owner file once older than an hour); an upload's temporary manifest
                      (lightcraft-manifest-….json.partial) likewise
  incoming/<token>.owner  held by a running process for as long as it runs
  claims/<nonce>.lock, claims/<nonce>/<id>  an import's claim on what it staged (above)
  batches/<batch>/batch.json, done-<id>.json, and batches/<batch>.lock (an import's manifest, once all are in)
```

A record has `staging: true` while the import that staged it decides; such an original is uploaded only once no
running import claims it.

A folder LightCraft made is listed in `bucket-pending-made.txt` in this computer's settings folder (on the system
disk). One listed there and gone (its drive unmounted, whatever its mount point) is never made afresh: importing
with upload is refused with "is its drive connected?", and the folder reads as unreadable. To start afresh after
removing it on purpose, take its line out of that file.

A folder that can't be read (a drive gone, no permission) keeps what was read before: `bucket.uploads` says so in
`error`, `bucket.cache` in `pendingUnreadable`, a photo not downloaded is `unknown`, and the window never says every
original is in its bucket.

A record (`format` `lightcraft-bucket-pending`, version 1):

```json
{"format": "lightcraft-bucket-pending", "version": 1, "reference": "main", "key": "photos/originals/52/52a3…9645.arw",
 "destination": {"provider": "s3", "endpoint": "https://s3.us-west-2.amazonaws.com", "bucket": "my-photos"},
 "readProfile": "s3-read", "writeProfile": "s3-upload", "name": "DSC00001.ARW", "size": 41323520,
 "sha256": "52a3…9645", "captured": "2026-12-02T21:34:10", "batch": "18a2f…",
 "library": "/Users/me/Pictures/LightCraft Library", "created": "2026-12-07T11:35:24Z"}
```

The queue is in memory only, rebuilt from the folder whenever it is read: when a library opens, every original there
is queued again (uploads resume after a restart, a crash, or in another process). An upload goes only to the
`destination` its record names, with the record's profiles: before every attempt, the profiles' provider, endpoint
and bucket are compared with it, and an upload never goes anywhere else, whatever the library's reference says now.
One that can't start waits, with the reason in `bucket.uploads` (no write profile on this computer, a profile that
now resolves to another bucket, a reader that is another bucket). Upload jobs are keyed by the record's id, so two
records for one catalog path (two libraries' references of the same name) are both uploaded. Manifests are written on
a worker thread of their own, never when the queue is read again, and not while the bucket is in its backoff. Another process uploading it (it holds
`<id>.lock`) shows as `elsewhere` and is watched until it ends. Failed and cancelled uploads are tried again with
`bucket.uploads {"retry": true}` or when the library next opens.

What a crash can leave is kept and reported, never removed: a record whose file is gone (`missing` in
`bucket.uploads`, `pendingMissing` in `bucket.cache`), a file with no record (`pendingOrphans`). Disconnecting a
reference, undoing the import, a damaged cache index or a second process lose nothing: the folder is the only place
the waiting originals are, and nothing in it is removed before its upload is verified. Originals an older version
pinned in the cache are moved here (with a record) the first time a library opens.

### Object metadata

| `x-amz-meta-` | Value |
|---|---|
| `original-name` | The file name, `%XX`-encoded outside printable ASCII and for `%` itself (UTF-8 bytes), at most 1 KB |
| `capture-date` | The capture time as the catalog has it (`2026-12-07T10:00:00`), when known |
| `content-sha256` | The SHA-256 of the bytes (also the object's name) |

### Manifests

When every file of an import is in the bucket (uploaded or found there), and at least one was uploaded, one manifest
is written last: `<prefix>manifests/<UTC time, YYYYMMDDTHHMMSSZ>-<8 hex>.json`, never over an existing object (the
same conditional write and lookup as originals). A re-run of the same import uploads nothing and writes none.

```json
{"format": "lightcraft-upload-manifest", "version": 1, "id": "6ba5d31c", "created": "2026-12-07T11:35:24Z",
 "files": [{"key": "photos/originals/52/52a3…9645.arw", "name": "DSC00001.ARW", "size": 41323520,
            "sha256": "52a3…9645", "captured": "2026-12-02T21:34:10"}]}
```

An import with a file that failed writes its manifest once a retry has put that file in the bucket (in that session or
a later one).

### Providers

- **B2** has no conditional writes (`If-None-Match: *` answers 501): never sent; existence is checked with the read
  profile instead, so a B2 reference needs a read profile that can `HEAD` the prefix. A B2 key with `writeFiles` can
  also hide files (B2's own "hide" marker makes an object look deleted): give the upload key only what it needs and
  keep versions on the bucket.
- **R2** has no write-only token: its read-and-write token can read too. The read profile still does the lookups.
- **S3**: an upload key can be write-only (`s3:PutObject` on the prefix); the lookups use the read profile.
- **Checksums** (live probe, 2026-12-07): S3, R2 and B2 all take `x-amz-checksum-sha256` on an upload, repeat it
  in the answer, refuse a wrong one with 400 `BadDigest` leaving no object, and give it back to a `HEAD` sent
  `x-amz-checksum-mode: ENABLED` (S3 and B2 with `x-amz-checksum-type: FULL_OBJECT`, R2 with no type header).
  Backblaze's documentation says otherwise for B2. So all three are sent both headers (`Capabilities::checksum_mode`,
  `checksum_sha256_put`); any other provider is sent neither. A `HEAD` with the mode header of an object that has
  no checksum is a plain 200 on S3 and R2 (not measured on B2).
- **MD5** is never sent (no `Content-MD5`) and no longer computed with every upload. A new upload is proven by the
  provider's SHA-256. The local file is read once more for its MD5 only where an ETag is all there is to compare
  with: an object already at the key with no provider SHA-256 and an ETag of an MD5's shape (uploaded before
  checksums were sent), or a provider that is sent no checksum. That read also re-hashes the SHA-256, so the MD5
  is never of other bytes than the ones named.
- **One read per upload, hashed as it is sent.** The SHA-256 taken while an original is copied into the folder of
  waiting uploads is the one value: it names the object, signs the request (`x-amz-content-sha256`) and is the
  checksum sent. The upload then reads the waiting copy once: that same read sends the bytes and hashes them
  (`Client::put_file_with`), and the last bytes are held back until the hash is known. A copy that went bad since
  it was hashed (also at the same size) is therefore never sent whole, to any provider: the request is cut short,
  the upload is `failed` with "the file to upload is damaged … nothing was uploaded", nothing is stored, the copy
  and its record are kept, and it is not tried again until someone retries it. This does not rely on the endpoint:
  one that compares no body with `x-amz-content-sha256` or `x-amz-checksum-sha256` gets no complete body to store.
  (S3, R2 and B2 would also refuse a wrong body with 400 `BadDigest`, measured on 2026-12-07.) Only because the
  bytes sent are known to be the bytes hashed may the object's own `content-sha256` metadata, or a checksum the
  answer repeats, count as proof afterwards. So per upload: one read and one SHA-256 pass at the copy, one read
  and one SHA-256 pass at the upload, for every provider (the separate hash before the upload that "any other
  provider" had is gone), and MD5 only in the cases above.
- **An original already in the bucket.** When the object is at the key already and verified without the waiting
  copy being read (the provider's checksum, or a read-back), the copy is hashed once before it becomes the cached
  original. One that went bad while it waited is removed and said so in the log; it is never kept as the
  download. The bucket's copy is the good one and is downloaded when next needed.

## Errors a frontend matches

The whole error string is one of these when it is about the bucket (`crates/engine/src/media/render.rs`):

| Constant | Text |
|---|---|
| `BUCKET_REMOTE` | `the original is in the bucket; it isn't downloaded in the background` |
| `BUCKET_OFFLINE` | `the bucket can't be reached` |
| `BUCKET_NO_KEYS` | `this computer has no keys for the bucket` |
| `BUCKET_CANCELLED` | `the download of the original was cancelled` |
| `BUCKET_CONFIRM` | `the originals need to be downloaded in full first: confirm the download` |

`BUCKET_CONFIRM` is followed by what would be downloaded, ` (N originals, B bytes, limit
perFile|perFolder|unknownSize)` (` (1 original, B bytes, limit perFile)` for one; ` (N originals, at least B bytes,
M of unknown size, limit …)` when sizes aren't known). It is never matched as a substring: an object's key, a
file's name or a server's answer can hold any text, also this one with numbers of its choosing. An engine
command's refusal is `EngineError::ConfirmDownloads` (kind `ErrorKind::ConfirmDownloads`, which carries the
numbers), and the window asks only on that kind. Where an error travels as text only (the control channel and MCP,
an export, a render's failure), a refusal is one only when the whole text is exactly the refusal, optionally after
`<the command run>: ` (`lightcraft_engine::bucket::confirm_of`, `confirm_of_command`): nothing before, nothing
after. The same call with
`"allowDownloads": true` is the agreement ([Downloads that are asked about first](#downloads-that-are-asked-about-first)).

A failure of the bucket itself (unreachable, refused, no such object) is never `invalid parameters`: `bucket.list`,
`bucket.add`'s listing and `bucket.connect`'s check fail as `<command>: <the bucket's words>` (kind `other`, or
`cancelled`), so these texts stay matchable inside them. Wrong parameters stay `badParams`.

Requests: plain `http://` endpoints are refused unless the host connected to is this computer (`localhost`,
`127.0.0.0/8`, `::1`), and then only path-style; object keys with a `.` or `..` segment or a control character are
refused and left out of listings; a listing is followed for at most 200 pages and 10000 folders, and stops at a
repeated continuation token; profiles never show their key id or secret (`Debug` included).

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
connected. Originals imported into it and not uploaded yet stay in this computer's folder of originals waiting to
upload, each with its record; their uploads go on with the record's bucket and profiles (or wait, saying why), still
only to the bucket each record names. Nothing is lost; the window's Disconnect… names how many there are.

```json
→ {"ref": "main"}
← {"removed": "main", "photos": 120}
```

### `cmd:bucket.references`

```json
→ {}
← {"references": [{"id": "main", "provider": "s3", "endpoint": null, "region": "us-west-2", "bucket": "my-photos",
                   "prefix": "adopt/", "readProfile": "s3-read", "writeProfile": "s3-upload",
                   "display": "s3://my-photos/adopt/", "photos": 120, "offline": false,
                   "needsApproval": false, "keys": "present"}],
   "credentialsFile": "/Users/me/.config/lightcraft/bucket-credentials",
   "profiles": ["s3-read", "s3-upload"]}
```

`keys` says whether this computer's credentials file has the connection's read profile, read now and without a
request: `present`, `noFile` (there is no credentials file) or `noSection` (the file has no section of that name).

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
`bucketAdd` row on the activity stack counts the files, says how many bytes were read for them so far (ranged reads
and downloads: `bytesRead` in `activity.list`, "312 of 1000 · 1.4 GB read" in the window) and can stop the import.

```json
→ {"ref": "main", "prefix": "adopt/test-shots/01-arw-compressed-hq-a/"}
← {"imported": [41, 42], "duplicates": [], "restored": [], "failed": [],
   "files": [{"key": "adopt/test-shots/01-arw-compressed-hq-a/DSC00001.ARW",
              "path": "bucket://main/adopt/test-shots/01-arw-compressed-hq-a/DSC00001.ARW",
              "location": "s3://my-photos/adopt/test-shots/01-arw-compressed-hq-a/DSC00001.ARW",
              "id": 41, "route": "planned", "bytes": 262144, "size": 41323520}],
   "routes": {"planned": {"files": 2, "bytes": 524288, "objectBytes": 82647040}},
   "needsDownload": {"files": [], "bytes": 0, "limit": null}, "cancelled": false}
```

Every object is described by ranged reads first. The ones that need their whole original are downloaded within
this computer's two limits ([Downloads that are asked about first](#downloads-that-are-asked-about-first)): over the
per-folder limit in all, none of them; else all but the ones over the per-file limit. What is left out is listed in
`needsDownload` (`files`: `{key, size}` each, `bytes` in all, and `limit`: `perFile` or `perFolder`), and added by the
same call with those keys and `"allowDownloads": true`.

Each file also has `"sha256"`: `{"value", "source": "provider" | "download" | "metadata" | "name", "verified"}` or `null`, and
`"sha256Warning"` when the bucket says one that isn't used
([Where a photo's SHA-256 comes from](#where-a-photos-sha-256-comes-from)).

`route` is how the file was described: `header` (a HEIF's boxes, ranged), `planned` (a raw's headers, ranged),
`whole` (downloaded into the cache), `null` when it was not read (a duplicate). `bytes` is what was read for it.

### `cmd:bucket.import`

Imports local files with their originals uploaded to the reference's bucket ([Importing with
upload](#importing-with-upload)). `ref` must have a `writeProfile`. Optional: `preset`, `keywords`,
`wait` (return once the uploads are done, at most `timeoutS`, default 3600, and the Smart Previews are there).
The Smart Previews are always made, from the local copies; `smartPreviews: true`, from before that, waits for
them without waiting for the uploads. A `bucketImport` row counts the files hashed and the import, and can stop it.

```json
→ {"ref": "main", "paths": ["/Volumes/Card/DCIM/100MSDCF"], "wait": true}
← {"imported": [41, 42], "duplicates": [], "restored": [], "failed": [],
   "files": [{"source": "/Volumes/Card/DCIM/100MSDCF/DSC00001.ARW",
              "path": "bucket://main/photos/originals/52/52a3…9645.arw",
              "key": "photos/originals/52/52a3…9645.arw",
              "location": "s3://my-photos/photos/originals/52/52a3…9645.arw",
              "id": 41, "size": 41323520, "sha256": "52a3…9645", "upload": {"state": "inBucket"}}],
   "skipped": {"unreadable": 0, "unsupported": 0},
   "uploads": {"batch": "18a2f…", "queued": 2, "finished": true,
               "report": {"batch": "18a2f…", "uploaded": 2, "skipped": 0,
                          "manifest": "photos/manifests/20261207T113524Z-6ba5d31c.json", "manifestError": null}},
   "smartPreviews": {"hashed": [], "existing": [], "renamed": [], "built": [41, 42], "failed": []},
   "cancelled": false,
   "undo": "undo removes the photos from the library only: uploads already queued go on, and nothing in the bucket is ever deleted"}
```

`upload.state` of each file: `queued`, `uploading` (`done`, `total`), `waiting` (`reason`), `failed` (`error`),
`cancelled`, `inBucket` (verified), `duplicate` (the library had it: nothing uploaded), `notImported` (the import
didn't add it). `duplicates` entries carry `source` (the local file) beside the import's `path`, `existing` and
`reason`. Errors: no `writeProfile`, a write profile that doesn't resolve on this computer or resolves to another
bucket than the read profile ("can't upload from this computer"), no paths, a `bucket://` path (that is
`bucket.add`), no cache folder on this machine.

### `cmd:bucket.uploads`

The uploads not yet verified, with their state; `retry` (`true`, or a list of catalog paths) queues failed, cancelled
and waiting ones again (each is checked against the bucket its record names again); `confirm` (a reference id)
records that reference's current bucket for waiting originals an older version left without one (`confirmed`: how
many); `wait` returns once none is queued or running (at most `timeoutS`). An upload leaves the list once its object
is verified. Each upload carries `file` (its copy in the folder); `missing` lists records whose file is gone, and
`folder` the folder; `error` says when the folder can't be read now (the list is what was read before, and more may
wait). `imports` lists the imports whose files were all tried in this session. States: `queued`,
`uploading`, `waiting` (`reason`), `elsewhere` (another process), `failed` (`error`), `cancelled`.

```json
→ {"retry": true, "wait": true}
← {"retried": 1, "finished": true, "pending": 1,
   "uploads": [{"path": "bucket://main/photos/originals/f7/f7ee…4809.hif",
                "location": "s3://my-photos/photos/originals/f7/f7ee…4809.hif", "name": "DSC00002.HIF",
                "size": 5521408, "batch": "18a2f…", "state": "waiting",
                "reason": "credentials: no profile 's3-upload' in /Users/me/.config/lightcraft/bucket-credentials"}],
   "imports": [{"batch": "18a2f…", "uploaded": 11, "skipped": 0,
                "manifest": "photos/manifests/20261207T113524Z-6ba5d31c.json", "manifestError": null}]}
```

### `cmd:bucket.status`

```json
→ {"ids": [41, 7]}
← {"photos": [{"id": 41, "state": "remote", "path": "bucket://main/adopt/…/DSC00001.ARW",
               "location": "s3://my-photos/adopt/…/DSC00001.ARW", "ref": "main",
               "key": "adopt/…/DSC00001.ARW", "smartPreview": false,
               "sha256": {"value": "52a3…9645", "source": "provider", "verified": true}}],
   "notInBucket": [7]}
```

`sha256` is what the bucket holds of the object's SHA-256 as this computer knows it (no request is made), or `null`;
`sha256Warning` says why there is none when the bucket says one
([Where a photo's SHA-256 comes from](#where-a-photos-sha-256-comes-from)).

A downloading photo adds `"done"` and `"total"` (bytes).

### `cmd:bucket.fetch`

Downloads the originals now, one after another, and returns when done. Each has a `bucketDownload` row (bytes); a
`bucketFetch` row counts the photos. Cancelling either stops it.

```json
→ {"ids": [41, 42]}
← {"fetched": [{"id": 41, "bytes": 41323520, "ms": 3120,
               "sha256": {"value": "52a3…9645", "source": "download", "verified": true}}],
   "alreadyLocal": [42], "failed": [], "notInBucket": []}
```

`failed` entries carry `error`, often one of the sentinels. When one of the originals not on this computer is over
the per-file limit, or several add up to more than the per-folder limit, the command is refused with
`BUCKET_CONFIRM` and nothing is downloaded; `"allowDownloads": true` is the agreement.

The Smart Previews of the originals now on this computer are [made by themselves](#smart-previews-made-by-themselves):
in the background, or before the answer with `"wait": true` (`smartPreviews` in the answer). `bucket.add` takes
`wait` the same way.

### `cmd:bucket.evict`

Removes cached originals (of `ids`, else all). The originals stay in the bucket.

```json
→ {"ids": [41]}
← {"evicted": 1, "bytes": 41323520, "kept": []}
```

`kept` lists `{path, reason: pendingUpload | inUse}` (a waiting original is in its own folder, never evicted).

### `cmd:bucket.cache`

Reports the cache and the folder of originals waiting to upload; with `limitMb` or `reset` (the default limit),
`maxUnpromptedDownloadPerFileMb` or `maxUnpromptedDownloadPerFolderMb` (or `null` for their defaults), saves this computer's setting in `bucket-settings.json` and
applies it. The folder is not a library setting (`dir` is refused): set `LIGHTCRAFT_BUCKET_CACHE_DIR`.

```json
→ {"limitMb": 5000}
← {"dir": "/Volumes/Big/LightCraft originals", "limitBytes": 5242880000, "usedBytes": 41323520, "files": 1,
   "pinned": 2, "limitMb": 5000, "usedMb": 39.4, "limitFrom": "settings",
   "maxUnpromptedDownloadPerFileMb": 250, "maxUnpromptedDownloadPerFileFrom": "default",
   "maxUnpromptedDownloadPerFolderMb": 1024, "maxUnpromptedDownloadPerFolderFrom": "default",
   "pendingDir": "/Users/me/Library/Application Support/LightCraft/bucket-pending", "pendingFiles": 2,
   "pendingBytes": 47114240, "pendingMissing": 0, "pendingOrphans": 0}
```

`pinned` counts the originals waiting to upload (in their own folder). `notice` is added when the cache's index
was set aside and rebuilt, `pendingError` when the upload folder can't be used (then nothing can be imported with
upload), `pendingUnreadable` when it can't be read now (what was read before is kept).

`error` is added when the folder is not in use (one with other files in it, a symbolic link); `dir` is then
`null` and nothing is cached.

### `cmd:bucket.stats`

Requests and bytes since the session started (or the last `reset`), in total, per operation and label, and for
ranged reads the bytes fetched against the opened objects' sizes. Labels: `list`, `probe:<ext>`,
`thumbnail:<ext>`, `thumbnail:whole` (a grid thumbnail's bounded whole download), `preview:<ext>`, `original:<ext>`,
`upload`, `upload:verify`, `other`.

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

A thumbnail that can't be made is the command's error (kind `other`), worded `photo.gridThumbnail: <reason>`, so the
sentinel stays matchable, e.g. `photo.gridThumbnail: the original is in the bucket; it isn't downloaded in the
background`. (Before, it answered `ok: true` around an inner `"ok": false`.)

## For a UI

- Badges: `bucket.status` (from memory, no request): `pendingUpload` (on this computer, waiting), `uploading` (`done`,
  `total` bytes), `local`, `remote`, `downloading`, `unreachable`.
- Activity rows: `bucketImport` (Unit count: files hashed, then the import; cancellable), `bucketUpload` (Unit bytes
  over all the queued uploads, the file being sent as its detail; cancelling stops every upload, which stay waiting as
  `cancelled`), `bucketDownload` (bytes), `bucketFetch`, `bucketAdd`.
- An uploads list: `bucket.uploads` (state, reason or error per file; `retry`), and its `imports` for the manifests.
- Waiting originals (engine): `BucketStore::stage_pending`, `pending_items()`, `pending_uploads()`, `finish_pending`
  ([`crate::bucket::pending`]); the queue is `bucket::Uploads`, registered as the store's `UploadQueue`.
- Requests that wait on a bucket (`bucket.add`, `bucket.import`, `bucket.fetch`, `bucket.list`, `bucket.uploads
  {wait}`) come in steps (`BucketAdd`, `UploadImport`, `BucketFetch`, `BucketList`): a window runs the requests on a
  worker and never on its UI thread; `bucket.connect` lists after a check of the same reference
  (`bucket::connect_check`, run on a worker) without listing again. `approve`, `disconnect`, `cache` and `uploads`
  without `wait` make no request.
- The window marks its thread (`bucket::set_window_thread`, by the frame loop and the headless harness): the
  store refuses any request there (`BUCKET_ON_WINDOW_THREAD`) and counts it (`bucket::window_violations`), so a
  path that would block the window fails loudly in tests instead.

## In the window

The desktop app (and `lightcraft-cli snapshot`) shows buckets wherever the session has a bucket store; the web build
has none, so none of this shows there.

- **Sidebar ▸ Buckets**: one row per reference (its name and bucket; the `s3://` address on hover), its folders
  listed with `bucket.list`'s store call on a worker thread (`Headless::busy` waits for them), each with the number
  of library photos under it. A folder with photos not in the library offers **Add N Photos**: they are added
  where they are by `bucket.add` in its steps, off the UI thread (activity row `bucketAdd`, which counts and stops
  it), and the ones that need their whole original are asked about first when they are past the limit. Choosing a folder that holds library photos shows them (`library.source {kind: "libraryFolder",
  path: "bucket://<ref>/<prefix>"}`). While a reference can't be reached its rows say so and offer **Try Again**.
  The context menu has Add to My Photos, Refresh, Import Photos to This Bucket… (off, with the reason as its
  tooltip, without an upload profile on this computer) and Disconnect… (a confirmation that says nothing in the
  bucket is deleted and, when originals imported into it aren't uploaded yet, how many and that they wait for the
  bucket to be connected again under the same name). While any original waits to upload, a row "N Uploads Waiting"
  (or "N Uploads Stopped", "N Uploads · M Stopped"; "Uploads Unknown" while the folder can't be read) opens Bucket
  Uploads. The header's + and the last row open
  Connect Bucket.
- **File ▸ Connect Bucket…** (`dialog.connectBucket {name?, readProfile?, writeProfile?, prefix?, newCredentials?,
  provider?}`): a name, the credentials profile (the profiles found), an optional upload profile and folder. The
  profile's service, bucket, region and endpoint show read-only (`bucket.profile`). Connect lists the bucket on a
  worker thread, then runs `bucket.connect`; a refusal stays under the field it is about.

  **New Credentials…** (what the dialog shows when this computer has no profile; `newCredentials: true`, with
  `provider: "s3" | "r2" | "b2" | "other"`) takes the keys in the dialog instead. The service is picked first, and its
  fields are named as its own console names them, with one line on where to find them:

  | Service | Fields | What is derived |
  |---|---|---|
  | Amazon S3 | Access key ID, Secret access key, Region, Bucket name | the endpoint, from the region |
  | Cloudflare R2 | Account ID, Access Key ID, Secret Access Key, Bucket name | the endpoint `https://<account id>.r2.cloudflarestorage.com` and the region `auto`. The bucket's S3 API address pasted whole into Account ID is taken too, with a jurisdiction such as `.eu` kept |
  | Backblaze B2 | keyID, applicationKey, Bucket name, Endpoint | the region, from the Endpoint (`s3.us-west-004.backblazeb2.com`, with or without `https://`, gives `us-west-004`) |
  | Other S3-compatible service | Endpoint URL, Region, Access key ID, Secret access key, Bucket name, Addressing (path-style or virtual-hosted) | `https://` when the address has no scheme |

  The secret's field shows dots and gives no value to a screen reader. Also upload with these credentials
  makes the new profile the connection's upload profile too. Connect first checks what was typed, without a request,
  and says what is wrong under each field: an empty field, an Account ID or Endpoint that isn't one, a bucket name
  outside the naming rules, a key with a space or a line break in it, and plain `http://` to anything but this
  computer. The white space a paste brings around a value is dropped. Then it lists the bucket with the typed
  credentials on a worker thread, and only when the bucket answers saves them as a profile of the credentials file
  (see [References and credentials](#references-and-credentials)) and runs `bucket.connect` with that profile's name.
  A refusal saves nothing and stays under the field to look at: a key the bucket doesn't know under the key's ID, a
  refused signature under the secret, no such bucket under the bucket's name, and a bucket that can't be reached or
  that denies the listing under the form. What was typed is forgotten when the dialog closes, when Use a Saved
  Profile… is chosen, and once it is saved; it is in no command, log, catalog, prefs file or report of the window's
  state (`ui.inspect`), and a screenshot shows its dots.

  **Add Keys…** (`dialog.connectBucket {reference}`) is this form for a connection the library already has, on a
  computer with no keys for it: see [A library on a second computer](#a-library-on-a-second-computer).
- **File ▸ Import to Bucket…** (`dialog.importToBucket {ref?, paths?, choose?: "files" |
  "folder"}`): the bucket (references with an upload profile; one whose profile isn't in this computer's credentials
  file says so and Import stays off), the files and folders (one per line, typed or pasted; Choose Files… / Choose
  Folder… where there is a file dialog, which add to the list), and a sentence on what happens. Import reads the files on a worker (`bucket.import` in steps: `bucket::UploadImport`; the `bucketImport`
  row counts and stops it), then adds the photos at once and queues their uploads (`bucketUpload` row); Smart
  Previews build in the background. The command is off, with the reason, when no bucket has an upload profile.
- **File ▸ Bucket Uploads…** (`dialog.bucketUploads`): each original not in its bucket yet, the stopped ones first,
  with its state (waiting its turn, uploading N of M MB, "Waiting: <reason>", "Upload failed: <reason>",
  cancelled), where it goes and its size; Try Again for one and Try Again for All (`bucket.uploads {retry}`). Read
  from the queue in memory, repainted while uploads run; no command per frame.
- **Badges** on grid cells and the filmstrip: only in the bucket (cloud), downloading or uploading (a ring that
  fills), waiting to upload (clock), an upload that stopped or can't start (i), unreachable (warning); downloaded shows a check only with Badges ▸ Always.
  Read from the store's memory (`BucketStore::state`), as `bucket.status`.
- **Info**: the original's `s3://` address (selectable), its state ("Original in the bucket · editing the Smart
  Preview", "Original in the bucket · a copy is on this computer", "Bucket can't be reached · no Smart Preview"…),
  its size, and Download Original (or Remove Download), and Build Smart Preview for a downloaded original that has
  none (one whose build failed: they are otherwise made by themselves). No reveal or rename. An original not
  uploaded yet has a boxed "Original on this computer only · not in the bucket yet" under the camera card, and by
  its address "Waiting to upload", "Uploading… 3.1 of 20.0 MB", "Waiting: <reason>" or "Upload failed: <reason>"
  (the engine's full reason on hover) with Try Again and Bucket Uploads…; Remove Download shows off, saying why.
- **Loupe**: a pill while the original downloads ("Downloading original… 3.1 of 20.0 MB"), or, with no picture to
  show, why and what to do: "Bucket can't be reached · Try Again", "Download cancelled · Download Original",
  "Original in the bucket · Download Original", and for an original over the per-file limit
  "Original in the bucket (1.2 GB) · Download Original", which asks first. A photo with a Smart Preview
  renders from it meanwhile.
- **Download Originals question**: "N originals need to be downloaded in full (X GB).", the limit it is past, Download
  and Cancel, wherever the window would download past one of this computer's two limits: Add N Photos in Buckets (the
  photos that could be described by ranged reads are added first), Download Original, export, building Smart
  Previews and previews, Convert to DNG, Photo Merge and All Metadata.
- **Settings ▸ Performance ▸ Bucket originals**: the cache's size limit (`bucket.cache {limitMb}`), "Ask
  before downloading a file larger than" and "Ask before an action downloads more than" (`bucket.cache
  {maxUnpromptedDownloadPerFileMb, maxUnpromptedDownloadPerFolderMb}`; Always, or a size), what is in it,
  Clear Downloads (`bucket.evict`, which never removes an original waiting to upload: the section says how many it
  keeps and why), the folder (read-only: it is this computer's), `bucket.cache`'s `error`, and this
  session's request counts (`bucket.stats`) with Reset Counts.
- **Filter**: `library.filter {inBucket: true | false}` and the filter bar's "In a bucket" picker. Whether an
  original is *downloaded* is not a filter: it changes outside the catalog (the cache on this computer, emptied by
  its size limit at any time), so a view or a smart album built on it would go stale without a catalog change.
  `bucket.status` answers it.
- The features that need a file on this computer (above) are off in the photo menu with the reason as their
  tooltip, and off in the menu bar.
- Quitting never asks: uploads that don't finish go on when the library next opens.

## Security notes

- **Commands that need a person.** `bucket.approve` and `bucket.connect` approve a reference on this computer, and
  any automation client (MCP, the control channel) can call them like any other command: LightCraft has no notion
  of a command only a person may run (`CommandSpec` has `read_only` and MCP tools carry read-only and destructive
  hints, but nothing refuses an agent). An agent fed text from a crafted library could approve that library's
  reference. What it can't do: reach a bucket of its choosing. A reference only resolves through this computer's
  credentials profiles, which are the authority on where requests go, and the write and read profiles must resolve
  to the same bucket. So the exposure is uploading local files of supported formats to one of the user's own
  buckets. Closing the gap needs a per-command "interactive only" flag the automation interfaces honour; it isn't
  added here.
- **Add Keys… and approval.** Saving keys for a connection approves nothing by itself: the window then runs
  `bucket.approve`, as the person who typed the keys for the bucket named in the form agreed to it. The keys must
  reach the bucket the connection records, or nothing is saved, so a crafted library can't have a person's keys
  saved for an address of its choosing under a name it picked; and a profile that is already on this computer is
  never replaced through the window.
  What remains is the address itself: for a connection that records an endpoint, the form's address is the
  library's word, and the keys typed are used with it (a signed request, which shows the key's ID and never the
  secret) and saved for it. The form says the address in full with "check that it is yours" before the keys are
  typed; only `https://` is accepted (plain `http://` to this computer only), and R2 and B2 addresses must be those
  services' own. For a connection to another server (`other`), Connect stays off and nothing at all is sent to the
  address until the person ticks "This address is my server: <host>"; the box starts unticked each time, and editing
  the address unticks it. A person who types real keys into a form for a server they don't know, in a library from someone
  else, sends that server signed requests.
- **No read roots for `bucket.import`.** Its paths are not limited to the automation read root (as for
  `library.import`: LightCraft holds no session to folders yet).
- **Keys typed into Connect Bucket.** They go from the dialog to the credentials file by plain function calls, never
  through a command (see [References and credentials](#references-and-credentials)). While the form is shown the
  secret is in the window's memory, and the text field keeps its own copy for editing; closing the dialog overwrites
  the form's copy and drops the field's Undo steps, which is as far as the process can reach (memory the allocator
  moved earlier is not wiped). The credentials file itself holds the keys as text, readable by its owner: protect the
  account, and prefer a key limited to the one bucket.
- **Network shares.** The folder of waiting originals relies on advisory file locks (`flock`); on SMB or NFS they may
  not hold between computers. Two uploads of one key are harmless (same name, same content), but keep the folder
  on a local disk.

## Not yet

- Multipart uploads: each original is one `PUT` (S3 takes up to 5 GB in one; larger files fail).
- Uploading from the import dialog or with `library.import`: Import to Bucket (`bucket.import`) is a dialog of its
  own, without the import dialog's move/copy, rename, DNG, backup, preset and album options.
- Dragging files onto a bucket in the sidebar to import them.
- An export from the smart preview when the bucket can't be reached (there is no proxy-size export option yet).
- Writing XMP sidecars into the bucket.
