# Sync server

Goal: every meeting recorded on any of Dor's machines shows up on all of them,
with audio, transcript, speaker names and summary. Machines keep recording and
transcribing locally; the server only stores and hands out what they send. It
does no transcription and needs no GPU.

## Decisions (Dor, 2026-12-01)

- Hosted on dorserver (Unraid, Docker). Data on the array under
  `/mnt/disk1/data/appdata/omn-sync` (816 GB free; the disk path, not
  `/mnt/user`, whose FUSE layer breaks SQLite's shared-memory locking); the box has about 3 GB of RAM to
  spare, so the server is one small Rust binary with SQLite.
- Reachable publicly through the existing Cloudflare tunnel, at a dorzairi.com
  hostname. Each device signs in with its own token.
- Everything syncs: audio, transcript lines, speaker names, voices, captions,
  summaries.
- Conflicts: the last edit wins, per record.
- Deletes (Dor, 2026-12-02): a meeting deleted on one machine is hidden on
  the others when they pull, and removed there 30 days after the delete. An
  edit to it from a machine that still shows it brings it back.

## What syncs and what never does

| Synced | Where it lives locally |
|---|---|
| Meeting (id, title, created/updated) | `meetings` (not `folder_path`: each machine has its own) |
| Transcript lines, word times, live text, speaker label/name/pin | `transcripts` |
| Summary and its state | `summary_processes` |
| Notes | `meeting_notes` |
| Other-side names | `meeting_other_speakers` |
| Voice samples (profiles are built from these) | `voice_samples` |
| `audio.mp4`, `speakers.json`, `captions.json`, `captions-dismissed.json`, `speaker-folds.json`, `own-voice.json`, `metadata.json`, `transcripts.json` | meeting folder |

Never synced: `settings` and `transcript_settings` (API keys, model choice per
machine), word fixes, models, logs.

Meeting ids are already random UUIDs (`meeting-<uuid>`), so two machines never
pick the same one.

## Server

A new crate `sync-server/` in this repo, built into a Docker image.

- axum + sqlx (SQLite, same stack as the app).
- Every record the server holds is stored as `(kind, id, body JSON,
  updated_at, device, seq)`. `seq` is a server-wide counter that goes up on
  every accepted change; deletes are kept as tombstones.
- Files are stored by SHA-256 under `files/`, and a meeting record lists its
  files by name and hash, so audio is uploaded once and never twice.

API (all under bearer-token auth):

- `POST /push`: a batch of records. Each is accepted when its `updated_at` is
  newer than what the server has (last edit wins); the reply lists the
  accepted ones and the current version of the rejected ones.
- `GET /pull?since=<seq>`: every record changed after `seq`, oldest first,
  paged.
- `PUT /files/<sha256>/parts/<n>` (the app sends 16 MB parts), then
  `POST /files/<sha256>/finish` with `{"parts": N}`, which joins them and
  keeps the file only when it hashes to `<sha256>`. Cloudflare refuses
  request bodies over 100 MB on the free plan, and a two-hour meeting's
  audio can pass that. A part sent twice, after a retry, is fine.
- `GET /files/<sha256>` with `Range` support; `HEAD` tells whether the
  server has the file, so a file is uploaded once.
- A `file` record (`<meeting id>/<file name>`, body with `meeting_id`,
  `name`, `sha256`, `size`) says which meeting a stored file belongs to.
- Device tokens are created and revoked with a command run in the container
  (`omn-sync token add <device name>`). The server stores only their hashes.

### Running it

```sh
cd sync-server
cargo test
docker build -t omn-sync .
docker run -d --name omn-sync --restart unless-stopped \
  -v /mnt/disk1/data/appdata/omn-sync:/data -p 8787:8787 omn-sync
docker exec omn-sync omn-sync token add laptop   # prints the token once
```

Deployed 2026-12-02 at https://sync.dorzairi.com (tunnel route to
10.0.0.200:8787). dorserver runs the image CI publishes from main, not a
local build:

```sh
docker pull ghcr.io/mashdordev/omn-sync:latest
docker rm -f omn-sync
docker run -d --name omn-sync --restart unless-stopped   -v /mnt/disk1/data/appdata/omn-sync:/data -p 8787:8787 ghcr.io/mashdordev/omn-sync:latest
```

## App

A `sync/` module in the Rust core and a Sync section in Settings (server URL,
device token, last sync time, Sync now).

- Changes are found without touching the existing tables: a `sync_state`
  table (created on first use, like `meeting_other_speakers`, so an upstream
  build can still open the database) keeps a hash of each synced record. A
  record whose hash changed is pushed, stamped with the time the change was
  seen.
- Runs after a meeting is saved, after the stop pass, every 10 minutes while
  the app is open, and from Sync now. Never while recording.
- A pulled meeting gets a folder in this machine's recordings folder; its
  audio is downloaded in the background, and the meeting page shows the
  transcript before the audio arrives.
- A pulled change to a record that also changed here since the last sync:
  the newer `updated_at` wins, the same rule the server uses.

## Pull requests, in order

1. Server: records, push/pull, tokens, Dockerfile. Tests against a temp
   database. Deployed to dorserver behind the tunnel, after Dor's go-ahead.
2. App: Settings section, push of meetings and lines (no files yet).
3. App: pull and merge into the local database; pulled meetings appear,
   meetings deleted elsewhere are hidden, then removed after 30 days.
4. Files: chunked upload and download, audio and meeting-folder files.
5. A sync status line in the sidebar.

