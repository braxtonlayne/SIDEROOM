# Backups and restores

Doc 12 section 5 sets the policy. This page is the how-to. Everything here is plain shell, so it runs from cron, systemd or CI.

## What is backed up

| What | How | Where it lives |
|---|---|---|
| Postgres | `pg_dump` custom format, one file per run, with a `.json` manifest (SHA-256, size, migration count) | `deploy/scripts/backup.sh` |
| Object storage (attachments, avatars, library pages) | Garage: both the data folder and the metadata folder (`garage-data` and `garage-meta` volumes on Compose; stop Garage or use Garage's own metadata snapshot first). A copy of the data folder alone cannot be restored. | same script, when `SR_BACKUP_REPOSITORY`, `SR_BACKUP_OBJECTS_DIR` (Garage's `data_dir`) and `SR_BACKUP_OBJECTS_META_DIR` (its `metadata_dir`) are set; both folders go into one snapshot, and the script refuses to run with only one of the two. If your bucket is your own R2 or S3 and not Garage, the provider is the backup and none of this applies |
| HLS renditions | Not backed up. They are rebuilt from originals by re-transcoding | n/a |
| Members' and servers' own buckets (BYOS mounts), including shelves, emulator saves and prompt packs | Not backed up by the instance. Only the instance bucket (mount 1) is in the object snapshot; each owner backs up their own bucket | n/a |
| `server.secret_key` and `config.toml` | **You** copy these, encrypted, next to the dumps. Without the key the TOTP secrets in the dump are unreadable | n/a |

The nightly dump alone gives a recovery point of up to 24 hours. With WAL archiving (below) the recovery point shrinks to about five minutes (`archive_timeout=300`), and you can recover to any moment in between.

## Point-in-time recovery (WAL archiving)

`deploy/compose/prod.yml` starts Postgres with `archive_mode=on`. Every finished WAL segment is copied into the `wal-archive` volume by `deploy/scripts/wal-archive.sh` (atomic, idempotent, never overwrites a different file). A nightly base backup (`deploy/scripts/basebackup.sh`, via `sideroom-basebackup.timer`) is the starting point; recovery replays the archived segments on top of it.

| Piece | What it does |
|---|---|
| `wal-archive.sh` | `archive_command`: publishes one segment into the archive |
| `basebackup.sh` | `pg_basebackup` in tar format with the WAL streamed, a manifest (checksum, first needed segment), keeps the newest `SR_BASEBACKUP_KEEP` (7) and trims archived segments older than the oldest kept one with `pg_archivecleanup` |
| `pitr-restore.sh` | unpacks a base backup into an empty data directory and writes the recovery settings (`restore_command`, `recovery_target_time`, promote at the target) |
| `wal-drill.sh` | proves all of it on a scratch cluster: 300 rows in three batches, recover to between batch two and three, expect exactly 200 rows on a new timeline |

Enable the nightly base backup on the host: copy `deploy/systemd/sideroom-basebackup.*` to `/etc/systemd/system/` and `systemctl enable --now sideroom-basebackup.timer`. The unit is for the Compose route only (no host form ships): it runs the script inside the postgres container over the local socket, so no password is involved.

To recover, on the Compose route. Every command keeps the old data until you delete it.

```
cd /opt/sideroom/deploy/compose
dc="docker compose -f prod.yml --env-file .env.prod"
$dc stop sr-server postgres

# 1. A new, empty volume for the recovered data, owned by postgres.
$dc run --rm --no-deps --user root -v sideroom_recovered:/recovered postgres chown postgres:postgres /recovered

# Base backups made by an older unit file belong to root; the restore runs as postgres and needs them.
$dc run --rm --no-deps --user root postgres chown -R postgres:postgres /var/backups/sideroom/base

# 2. List the base backups; pick the newest one that is older than the moment you want.
$dc run --rm --no-deps --user postgres postgres ls /var/backups/sideroom/base

# 3. Unpack it and write the recovery settings. Omit the time to replay the whole archive.
$dc run --rm --no-deps --user postgres -v sideroom_recovered:/recovered postgres \
  sh /opt/sideroom/scripts/pitr-restore.sh /var/backups/sideroom/base/base-<stamp> /recovered/data \
  /var/lib/postgresql/wal-archive "2026-10-14 09:30:00+00"

# 4. Switch over: set the old data aside in the new volume, then move the recovered data into the database volume.
$dc run --rm --no-deps --user root -v sideroom_recovered:/recovered postgres sh -ec '
  mkdir /recovered/old
  cp -a /var/lib/postgresql/data/. /recovered/old/
  find /var/lib/postgresql/data -mindepth 1 -delete
  cp -a /recovered/data/. /var/lib/postgresql/data/'

# 5. Start Postgres. It replays the archive (the postgres service has both mounts the recovery needs) and
#    promotes itself at the target, on a new timeline. Wait for "database system is ready to accept connections",
#    check the data, then start the server and rebuild the search index.
$dc up -d postgres
$dc logs -f postgres
$dc up -d sr-server
$dc run --rm --no-deps --entrypoint /usr/local/bin/sr-cli sr-server reindex
```

Then take a new base backup (`systemctl start sideroom-basebackup.service`). Once you no longer need the old data, `docker volume rm sideroom_recovered`. Copy the new `sideroom-basebackup.service` if you have an older one. On the plain-binary route run `pitr-restore.sh` as the Postgres user into an empty directory and start that directory with `pg_ctl`.

The base backups and the archive live on the same host as the database: copy both off the machine (rustic or restic over the `pg-backups` and `wal-archive` volumes) or a dead disk takes the backups with it.

`wal-drill.sh` runs weekly in `.github/workflows/backup-drill.yml` (job `wal-drill`) and by hand with the Postgres 17 binaries on `PATH`: `deploy/scripts/wal-drill.sh`.

## One-off setup

1. Create `/etc/sideroom/backup.env` (mode 0600, owner `sideroom`):

   ```
   SR_DATABASE_URL=postgres://sideroom:<password>@127.0.0.1:5432/sideroom
   SR_BACKUP_DIR=/var/backups/sideroom
   SR_BACKUP_KEEP=14,8,12
   # Optional object snapshots to a Storage Box:
   # SR_BACKUP_OBJECTS_DIR=/var/lib/garage/data
   # SR_BACKUP_OBJECTS_META_DIR=/var/lib/garage/meta
   # SR_BACKUP_REPOSITORY=sftp:u123@u123.your-storagebox.de:/sideroom
   # RUSTIC_PASSWORD_FILE=/etc/sideroom/rustic.pass
   ```

2. `install -d -o sideroom -g sideroom -m 700 /var/backups/sideroom`
3. Copy `deploy/systemd/sideroom-backup.*` and `sideroom-restore-drill.*` to `/etc/systemd/system/`, then
   `systemctl enable --now sideroom-backup.timer sideroom-restore-drill.timer`.

These two units are for the plain-binary route: they run the script on the host as `sideroom` and need `pg_dump` there. On the Compose route use `sideroom-backup-compose.*` and `sideroom-restore-drill-compose.*` instead (next section); do not enable the host-form pair there, it fails every night.

## From the command line

`sr-cli backup [--dir ./backups]` writes the same file and manifest as `backup.sh` (`db/sideroom-<stamp>.dump` + `.dump.json`), using `pg_dump` from `PATH` and the database in `SR_DATABASE__URL`; the password is passed in the environment, never as an argument. `sr-cli restore <dump> [--force]` verifies the manifest, refuses a non-empty database unless `--force`, reads the dump's table of contents with `pg_restore --list` before it drops anything (a file `pg_restore` cannot read, or a dump of some other database, stops there with the schema untouched; SEC-AUD-028), and runs `pg_restore`. `sr-cli upgrade` takes this backup automatically before it migrates. Retention pruning stays with `backup.sh`. Like the script, it first removes a `*.dump.partial` older than one hour.

## On the Compose stack

The postgres container of `deploy/compose/prod.yml` has the scripts at `/opt/sideroom/scripts` and the backup folder as the `pg-backups` volume at `/var/backups/sideroom`, so the packaged route needs nothing on the host but Docker:

```
cd /opt/sideroom/deploy/compose
dc="docker compose -f prod.yml --env-file .env.prod"
$dc exec -T -u postgres postgres sh -c 'SR_DATABASE_URL=postgres://sideroom@/sideroom SR_BACKUP_DIR=/var/backups/sideroom SR_BACKUP_DIR_MODE=750 sh /opt/sideroom/scripts/backup.sh'
```

(The URL has no host and no password: the container's own socket is trusted. The same shape is in `deploy/systemd/sideroom-basebackup.service`.)

The release ships the schedule for this route as three units, each with its timer, to copy to `/etc/systemd/system/` (then `systemctl daemon-reload`): `sideroom-backup-compose.*` (the dump above, nightly at 03:15), `sideroom-restore-drill-compose.*` (the drill, with `restore-drill.sh` run the same way, Sundays at 05:00) and `sideroom-basebackup.*` (the base backup, nightly at 02:30). Enable the three timers with `systemctl enable --now sideroom-backup-compose.timer sideroom-restore-drill-compose.timer sideroom-basebackup.timer`. Their `ExecStart` lines are the commands of `deploy/scripts/prod-smoke.sh` (`backups` stage). The host-form `sideroom-backup.*` and `sideroom-restore-drill.*` belong to the plain-binary route above; the first comment line of every unit file names its route. Copy `/var/lib/docker/volumes/<project>_pg-backups/_data` off the host, or `docker cp` from the container.

**Admin > System shows the last backup.** sr-server mounts the `pg-backups` volume read-only at the same path and is in the postgres group (`group_add: ["999"]`), and the folder is mode 750 (`SR_BACKUP_DIR_MODE=750`, which `backup.sh` and `basebackup.sh` honour; the default stays 700). Point the platform setting at it once, in Admin > Limits (group `alerts`) or with `PATCH /admin/settings`:

```
ops.backup_dir = /var/backups/sideroom
```

Then Admin > System reports the newest `*.dump` or manifest time, the `restore-drill.ok` time (run `restore-drill.sh` the same way) and, when objects are snapshotted, `snapshot.ok`. The folder is readable by the server because the server can already read the whole database; do not widen it further.

### Script path and `sr-cli` path

Both write the same dump format and manifest, and both verify the checksum before restoring. They differ in where they run and what else they do:

| | `backup.sh` / `restore.sh` | `sr-cli backup` / `restore` |
|---|---|---|
| Runs | where `pg_dump` / `pg_restore` / `psql` and a shell are: in the postgres container (Compose), or on the host with the client tools | where `sr-cli` runs and `pg_dump` / `pg_restore` are on `PATH`. The server image is distroless, so there is **no** `sr-cli backup` inside it: use the static binary on the host and reach Postgres over its container address, or publish it on loopback |
| Database named by | `SR_DATABASE_URL` (backup) and the target URL argument (restore) | `SR_DATABASE__URL` / `SR_CONFIG`, the same configuration as the server; restore always targets the configured database |
| Folder | `SR_BACKUP_DIR`, mode `SR_BACKUP_DIR_MODE` (default 700) | `--dir`, always 700 |
| Stale `*.dump.partial` (older than one hour) removed first | yes | yes |
| Retention (14 daily, 8 weekly, 12 monthly) | yes | no |
| Object snapshot (`rustic` / `restic`), `snapshot.ok` | yes | no |
| Non-empty target | refused unless `SR_RESTORE_FORCE=1` | refused unless `--force` |
| Emptying the database before restoring | `pg_restore --clean --if-exists` with `SR_RESTORE_FORCE=1` | with `--force`: `DROP SCHEMA public CASCADE`, then a fresh `public` schema, in one transaction |
| The dump is read before anything is dropped (SEC-AUD-028) | no | yes: `pg_restore --list` must read it and it must contain the `_sqlx_migrations` table and data, otherwise it stops with "nothing was changed" |
| Tampered dump | refused (`checksum mismatch`) | refused |
| After restoring | prints a reminder to run `sr-cli migrate` | prints the same reminder |
| Also does | nothing else | `sr-cli upgrade` takes this backup before it migrates; `upgrade --dry-run` only lists the pending migrations |

`.github/workflows/prod-smoke.yml` runs both paths against a freshly installed Compose stack (`deploy/scripts/prod-smoke.sh backups` and `cli-backups`): `backup.sh`, the base backup of the systemd unit, `restore.sh` into a second database (and a refused second restore), `restore-drill.sh`, `wal-drill.sh`, a live WAL segment reaching the archive, then `sr-cli upgrade --dry-run`, `backup`, `restore`, `restore --force` and a refused tampered dump. `wal-drill.sh` itself builds a scratch cluster inside the postgres image; it proves the archive scripts, not the live archive, which the last check covers.

## File uploads on the Compose route, and restoring to a new host

Attachments, avatars and library pages live in two volumes, `sideroom_garage-meta` and `sideroom_garage-data`. A copy of one without the other cannot be restored. The nightly dump does not contain them.

`deploy/scripts/backup-objects.sh` copies both to your own rustic or restic repository. It stops Garage for the copy, so file uploads are unavailable for a short time while it runs, and it always starts Garage again. To turn it on: install rustic or restic on the host, put `SR_BACKUP_REPOSITORY` and `RUSTIC_PASSWORD_FILE` in `/etc/sideroom/backup.env` (mode 0600), initialise the repository once, run the script once by hand as root, then copy `deploy/systemd/sideroom-object-backup-compose.*` to `/etc/systemd/system/` and `systemctl enable --now sideroom-object-backup-compose.timer` (weekly). The repository must be off this machine.

Also keep, off the machine: `deploy/compose/.env.prod` (it holds the secret key; without it the sealed values in the database cannot be read), `deploy/compose/garage/garage.prod.toml`, `/etc/sideroom/server.env` and the secrets folder if you use them, and the dumps with their `.json` manifests.

To restore to a new host:

```
# 1. Put deploy/ and the web build of the same release in place (GO-LIVE section 3), then your copies of
#    .env.prod and garage.prod.toml. Do not run install.sh: it would be a new installation.
cd /opt/sideroom/deploy/compose
dc="docker compose -f prod.yml --env-file .env.prod"
$dc create garage
$dc up -d postgres

# 2. Both Garage volumes, from the same snapshot, while Garage is not running. The snapshot keeps full paths.
restic -r <repo> restore latest --tag sideroom-objects --target /restore
for v in sideroom_garage-meta sideroom_garage-data; do
  to=$(docker volume inspect -f '{{.Mountpoint}}' $v)
  cp -a /restore/var/lib/docker/volumes/$v/_data/. "$to"/
done

# 3. The database: copy the dump and its manifest in, start from an empty database, restore.
db=$($dc ps -q postgres)
docker cp sideroom-<stamp>.dump "$db":/var/backups/sideroom/
docker cp sideroom-<stamp>.dump.json "$db":/var/backups/sideroom/
$dc exec -T postgres sh -c 'chown postgres:postgres /var/backups/sideroom/sideroom-*.dump*'
$dc exec -T postgres psql -X -U sideroom -d postgres -c 'drop database sideroom with (force)' -c 'create database sideroom'
$dc exec -T -u postgres postgres sh -c 'sh /opt/sideroom/scripts/restore.sh /var/backups/sideroom/sideroom-<stamp>.dump postgres://sideroom@/sideroom'

# 4. Migrate, start everything, rebuild the search index.
$dc run --rm --no-deps --entrypoint /usr/local/bin/sr-cli sr-server migrate
$dc up -d
$dc run --rm --no-deps --entrypoint /usr/local/bin/sr-cli sr-server reindex
```

With rustic the restore is `rustic -r <repo> restore latest /restore` (check the flags of the version you installed). Then sign in and **open an attachment that is older than the backup**. If it opens, the two volumes and the database belong together.

## Retention

`backup.sh` keeps the newest dump of each of the last 14 days, 8 ISO weeks and 12 months (`SR_BACKUP_KEEP=14,8,12`), and deletes the rest with their manifests. Run it more often than daily and only the newest of each day survives.

**Stale `.partial` files.** A dump is written to `sideroom-<stamp>.dump.partial` and renamed only when `pg_dump` succeeds, so a failed run leaves no fresh `.dump` and never refreshes the backup age shown in Admin > System. Both `backup.sh` and `sr-cli backup` remove a `*.dump.partial` older than one hour before they start (a younger one may be a dump still running, so it stays), and retention only ever looks at finished `*.dump` files, so a `.partial` is never counted as a backup (RDY-OPS-008).

## Restoring

Stop `sr-server` first, so nothing writes during the restore.

```
# 1. Pick a dump. The manifest is verified automatically.
ls /var/backups/sideroom/db/

# 2. Restore into a new, empty database...
createdb sideroom_restored
deploy/scripts/restore.sh /var/backups/sideroom/db/sideroom-20261013T031500Z.dump \
  postgres://sideroom:<password>@127.0.0.1:5432/sideroom_restored

# 3. ...or over the existing one (drops the objects the dump contains first; tables a newer migration added stay, so
#    for a rollback after an upgrade drop and recreate the database instead, deploy/UPGRADE.md "Rolling back"):
SR_RESTORE_FORCE=1 deploy/scripts/restore.sh <dump> <url-of-the-live-database>

# 4. Apply migrations newer than the dump, then start the server.
sr-cli migrate
systemctl start sr-server
```

5. Rebuild the message search index: `sr-cli reindex` (it queues the job; the running server does the work, and search returns partial results until it finishes). The index is not part of any backup; it is derived from the database.

`restore.sh` refuses a non-empty database unless `SR_RESTORE_FORCE=1`, and refuses a dump whose checksum does not match its manifest.

Object storage (Garage): restore **both** folders from the same snapshot, with Garage stopped, then start Garage. The snapshot keeps absolute paths, so restore it to a scratch folder and move the two folders into place: `restic -r <repo> restore latest --target /restore` (rustic: `rustic -r <repo> restore latest /restore`; the flag shapes are to be confirmed against the version you installed), stop Garage, then put `/restore<SR_BACKUP_OBJECTS_DIR>` back at the data folder and `/restore<SR_BACKUP_OBJECTS_META_DIR>` back at the metadata folder, and start Garage. On Compose the two folders are the `garage-data` and `garage-meta` volumes (mounted at `/var/lib/garage/data` and `/var/lib/garage/meta` in `prod.yml`); `docker volume inspect <project>_garage-data` prints each one's path on the host. `sr-cli reindex` is not needed for objects: Garage's metadata is the index, and it comes back with the snapshot. Orphaned objects are harmless; missing ones show as broken attachments, so restore objects from the same night as the dump.

**Taking the copy.** The Garage config shipped here (`deploy/compose/garage/garage.prod.toml.example`) uses the `lmdb` metadata engine and sets no automatic metadata snapshot, so a copy of a running Garage can be torn. Stop Garage for the copy (`docker compose -f prod.yml stop garage`, run `backup.sh`, start it again). Garage's own metadata snapshot, to copy instead of the live folder, is to be confirmed against the version in `prod.yml` (v1.0.1) before you rely on it.

## The restore drill

A backup nobody has restored is a hope. `deploy/scripts/restore-drill.sh` restores the newest dump into a throwaway database, checks that migrations and tables are present and that none failed, and drops the database. It fails when the newest backup is more than 36 hours old (`SR_DRILL_MAX_AGE_HOURS`). The systemd timer (`sideroom-restore-drill.timer`, or `sideroom-restore-drill-compose.timer` on the Compose route) runs it every Sunday; `.github/workflows/backup-drill.yml` runs the same scripts weekly against a migrated, seeded CI database so the scripts themselves cannot rot. Wire the service's failure to your alerting (for example `OnFailure=` with an email unit). When the object backup is configured (the three variables above), the drill ends by restoring the latest object snapshot into a scratch folder and failing unless the metadata folder is in it and non-empty and the data folder holds at least one block; it starts no Garage. `.github/workflows/storage.yml` ("Object backup keeps data and metadata together") proves the other half in CI: one object put, both folders copied, wiped and restored with a real Garage started again and the object compared byte for byte (a `tar` of both folders stands in for rustic or restic there). A successful drill touches `restore-drill.ok` in the backup folder, and a backup that snapshotted the objects touches `snapshot.ok`; Admin > System shows their times next to the newest dump (`GET /admin/system`, `backups`).

## Secrets rotation

Rotating `server.secret_key`: move the old value to `server.secret_key_previous`, set the new one, run `sr-cli rotate-secret-key`, and take a fresh backup of both keys. Older dumps need the key that was current when they were made.
