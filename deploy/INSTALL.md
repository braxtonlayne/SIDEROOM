# Installing SIDE ROOM

This guide installs a single-node instance: one `sr-server` process behind a TLS reverse proxy, with Postgres, S3-compatible object storage and an SMTP server. The steps follow [docs/dev/server.md](../docs/dev/server.md), which describes the commands and configuration keys in more detail. Doc 12 covers the production architecture.

Running the instance after the install (daily checks, settings, Admin > System, the playbooks): [OPERATOR.md](OPERATOR.md).

## Quick install (Docker Compose, one host)

`deploy/install.sh` does sections 3 to 5 for the Compose stack. It asks for the domain, the mail server and the Owner account, generates every secret fresh (`deploy/compose/.env.prod` and `garage.prod.toml`, mode 0600), then starts Postgres and Garage, creates the bucket and key, applies the migrations and the bucket CORS rule, creates the Owner, installs the starter packs that ship with the release (`packages/starter-packs`), brings the whole stack up and ends with `sr-cli preflight`, whose table says whether the box is ready for the first invite (`SR_INSTALL_PREFLIGHT=warn|strict|skip`; a FAIL row is reported, and with `strict` makes the script exit 3). It also asks whether to fetch the emulator cores (`SR_INSTALL_EMU_CORES`, [EMULATOR.md](EMULATOR.md)) and whether to run the optional `electrs` container for donations (`SR_PAYMENTS_ELECTRS`, doc 12). The server image carries `sr-cli`, so no host binary is needed.

```
deploy/install.sh              # interactive
deploy/install.sh --yes        # answers from SR_DOMAIN, SMTP_HOST, SR_OWNER_EMAIL, ... (see the header of the script)
deploy/install.sh --no-start   # write the files and print the commands instead of running them
```

**Running it again.** If a run stops part way (a failed image pull, a wrong Owner password, a missing web build), fix the cause and run `deploy/install.sh` again with the same answers: it finds `.env.prod` and `garage.prod.toml`, reads them (it never rewrites them and never makes a new secret), and goes on. Every step is safe to repeat; the Owner account is the one step with state, and a second run of it that finds the Owner already made is read as done. It asks only what it still needs: the Owner's username, email and password (give the same ones as the first run if the Owner was half made: finishing a half-made first run needs the Owner's password, the username and email are not enough, and if that password is lost and the installation has no data yet, start again with an empty database) and, for the emulator cores, whether to fetch them. A domain, an image or other answer you pass on a resume is ignored with a warning that names both values: edit `.env.prod` to change one (for the image, edit `SR_IMAGE` and run the installer again). The image must be a real reference, `ghcr.io/<owner>/sideroom-server:<tag>` with the tag's leading `v`: the example's placeholder (`example-owner`) is refused before anything is written, on a first run and on a rerun whose stored file still holds it. If the first run made the Owner and then stopped, the generated password and the one-time sign-in link are not shown again (the first run prints both as soon as the Owner exists); use "Forgot password" on the sign-in page with the Owner's email, or give `SR_OWNER_PASSWORD` yourself on the first run. **`--force`** is the other way and a different thing: it writes new files with new secrets, for a machine whose data volumes are gone (a database volume that still exists holds the old password and will not accept the new one), and it keeps every file it replaces as `<file>.bak.<UTC date and time>` (for example `.env.prod.bak.20261114T093000Z`, mode 0600), never over an earlier backup. Every value in `.env.prod` is written in single quotes, so a mail password with `;`, `&`, `(` or a backtick is stored as typed; a single quote or a line break in an answer is refused, naming the answer. The Owner password's length and the web build are checked before anything is written. The web build must be unpacked into `SR_WEB_DIR` (`/opt/sideroom/web` by default) before the installer starts anything (it stops, naming the folder, when `app/csp.txt` is not there: the server would refuse to start without it): it is the release file `sideroom-<tag>-web.tar.gz` (its top-level directory is `web/`, so `tar -xzf sideroom-<tag>-web.tar.gz -C /opt/sideroom` fills `/opt/sideroom/web`; check it against `SHA256SUMS` first). That build fits every configuration: Activities, a separate voice host, PeerTube and media hosts and your own `SR_CSP_*` origins need no rebuild, because `sr-server` adds the origins its configuration implies to the app's Content-Security-Policy when it starts (D-682; OPERATOR.md, "The app's Content-Security-Policy origins"). `VITE_PUBLIC_URL`, `VITE_ACTIVITIES_ENABLED` and `VITE_VOICE_PUBLIC_URL` are for the dev server and for a build from source, which then already holds those origins (nothing is added twice). Back up `.env.prod`: `SR_SECRET_KEY` decrypts every stored TOTP secret. The rest of this page is the manual route and the reference for what the script does.

**Local import folder.** The installer also asks for a folder on the host (default `/srv/sideroom/ingest`, created when missing; type `none` to leave local folders off). Compose mounts it into `sr-server` read-only at the same path and sets `SR_INGEST__ROOTS` to it (`SR_INGEST_DIR` and `SR_INGEST_ROOTS` in `.env.prod`; an empty `SR_INGEST_ROOTS` turns local folders off). There is one root; put the series under a `library/` sub-folder, named as in [ingest-naming-conventions](../docs/specs/ingest-naming-conventions.md). The mount is read-only and the ingest ledger never moves, renames or deletes files in it. The Hetzner Storage Box is a backup target, not a mount: until the owner mounts one on the host, pointing `SR_INGEST_DIR` at the mounted path is the only change needed.

The ordered path from an empty server to the first invites (harden, DNS, install, preflight, a restore, monitoring, the Setup checklist, the lawyer settings) is [GO-LIVE.md](GO-LIVE.md).

## 1. What you need

| Piece | Notes |
|---|---|
| Postgres 17 | Reached over TLS. See section 2. |
| S3-compatible storage | Garage is used in development. Create one bucket and one access key for it. |
| SMTP server | Use STARTTLS or implicit TLS. `tls = "none"` is for Mailpit only. |
| Reverse proxy | Terminates HTTPS. Forwards `/api/*`, `/gateway` and `/cdn/*` to the server. Never expose `/internal/*` except `POST /internal/csp-report` (browser CSP violation reports; counters only). |
| A public hostname | Set as `server.public_url`, for example `https://chat.example.org`. |

## 2. Database connection and TLS

The server is built with sqlx's `tls-rustls` feature, so connections can be encrypted without a C library. Put the `sslmode` in the database URL. The development default is `prefer`, which does not require TLS. Do not use it in production.

```
SR_DATABASE__URL=postgres://sideroom:<password>@db.example.org:5432/sideroom?sslmode=require
```

- `sslmode=require` is the minimum for production. It encrypts the connection but does not check the server certificate.
- If Postgres runs on another host, use `sslmode=verify-full` with `sslrootcert=/path/to/ca.pem`, so the server certificate is checked too.
- Keep the password out of files that are committed. Pass the URL through the environment (`SR_DATABASE__URL`).

(Q13)

## 3. Secrets

Generate every secret fresh for each installation. Never reuse the development values in `deploy/compose/.env.example`.

- **`server.secret_key`**: 64 hexadecimal characters (32 random bytes). It encrypts TOTP secrets at rest. Set it, because the server refuses to start with an empty key unless `public_url` is a localhost address. **If the key is lost, every stored TOTP secret is lost.** To rotate it, move the old key into `server.secret_key_previous`, set the new key, and run `sr-cli rotate-secret-key`.
- Database password, storage access and secret keys, SMTP password and Discord client secret.

Keep these in the environment (`SR_SERVER__SECRET_KEY`, `SR_STORAGE__SECRET_KEY`, and so on) or in a file readable only by the service account.

## 4. Configuration

Configuration layers, lowest to highest: built-in defaults, the TOML file named by `SR_CONFIG`, then `SR_*` environment variables. Nested keys use a double underscore, so `SR_SMTP__TLS` sets `smtp.tls`.

```toml
[server]
bind = "127.0.0.1:8080"                  # public listener: REST /api/v1, gateway /gateway
public_url = "https://chat.example.org"
metrics_bind = "127.0.0.1:9100"          # /internal/metrics; keep it loopback (other addresses need metrics_token)
trust_forwarded_for = true               # only behind your reverse proxy (see section 6)
shutdown_grace_secs = 25

[search]
dir = "/var/lib/sideroom/search"        # absolute; the built-in default is the relative data/search (see the systemd table below)

[storage]
endpoint = "https://s3.example.org"
region = "garage"
bucket = "sideroom"

[smtp]
host = "mail.example.org"
port = 587
tls = "starttls"                         # "tls" for port 465; "none" is for Mailpit only
from = "SIDE ROOM <no-reply@example.org>"
```

Put `database.url`, `server.secret_key`, `storage.access_key`, `storage.secret_key`, `smtp.password` and `discord.client_secret` in the environment, not in this file.

A release build of `sr-server` (the image and the release binaries) refuses to start, naming the key, when it finds a setting meant for tests: an empty `server.secret_key`, `unfurl.allow_private_for_tests`, `storage.endpoint = "memory:"`, `activities.origin_mode = "same_host_sandboxed"`, or a `server.metrics_bind` that is not loopback while `server.metrics_token` is empty (UPGRADE.md, wave 54). `gateway.max_unidentified_per_ip` (default 32) limits the sockets one client address may hold before they sign in; raise it when many members share one address.

Limits that are product settings (upload size, invite caps) are stored in the database and set from the admin pages, not here. (doc 12 §3)

**Voice, Activities and PeerTube on the Compose route.** All three are off by default and switched on from `.env.prod`; `prod.yml` passes them to `sr-server`.

- Voice: the SFU runs inside `sr-server`. Set `SR_VOICE_ENABLED=true` and `SR_VOICE_ANNOUNCE_IPS` to the host's public IP (comma-separated for several), and open UDP 50000-50099 on the firewall (Compose publishes that range). Members whose network blocks direct UDP need the TURN relay: copy `deploy/compose/coturn/turnserver.prod.conf.example` to `turnserver.prod.conf` and fill it in, put the certificate and key for port 5349 in `SR_TURN_TLS_DIR` (Caddy does not write them there: copy `<host>.crt` as `fullchain.pem` and `<host>.key` as `privkey.pem` from the `caddy-data` volume (mode 0600, readable by coturn), and repeat after every renewal; or serve TURN on 3478 only and drop the `turns:` URL), set `SR_VOICE_TURN_URLS` and `SR_VOICE_TURN_SECRET` (the `static-auth-secret`), open 3478 udp+tcp, 5349 tcp and 49152-49999 udp, and start with `--profile turn`.
- Activities and the Arcade's house games: `SR_ACTIVITIES_ENABLED=true`, plus the web build and Caddy changes in doc 12 "Switching Activities on".
- PeerTube "Play here" and Watch Together: `SR_PEERTUBE_HOSTS` (comma-separated host names), and build the web app with the same list. When an instance serves its files or HLS segments from another host (object storage, a CDN), list that host in `SR_MEDIA_HOSTS` for both as well; without it, parties of that instance's videos are refused with a clear reason.

## 5. Install walkthrough

1. **Get the binary or image.** Build the static server image from the repository root:

   ```
   docker build -f deploy/docker/server.Dockerfile -t sideroom-server .
   ```

   The image is a static musl binary on distroless. Or use the release image `ghcr.io/<owner>/sideroom-server:<tag>`.

The image tag is the release tag with its leading v (for example `:v0.1.0`). There is no `latest` tag; write the tag you mean in `SR_IMAGE`.

2. **Write the configuration** (section 4) and export the secrets (section 3).

3. **Apply the migrations.** The server does not migrate on boot unless `database.auto_migrate = true`, so run this first:

   ```
   sr-cli migrate
   ```

4. **Bootstrap the instance.** This creates the system user and the Owner account, and prints a one-time login link. The link is single use and valid for one hour, so open it right away. Give the password through `SR_OWNER_PASSWORD` or the prompt, not as a command-line argument, because other local users can read command-line arguments:

   ```
   sr-cli bootstrap --owner-username <name> --owner-email <email>
   ```

   Then give the bucket its CORS rule. Chat uploads are presigned `PUT`s from the browser straight to the bucket (D-175), so without the rule the browser blocks them. The command reads the `[storage]` settings and does not need the database. It is safe to run again, because the rule is replaced, not appended:

   ```
   sr-cli storage ensure-cors --origin https://chat.example.org
   ```

   The rule allows `PUT`, `GET` and `HEAD` from the origin, allows the `Content-Type` and `Range` request headers (the music player reads audio by byte range) and exposes `ETag`, `Content-Range`, `Accept-Ranges` and `Content-Length` (see [GARAGE.md](GARAGE.md)). Without `--origin` it uses `server.public_url`. If the web app is also served from another origin (a second hostname, a dev URL), repeat `--origin`.

5. **Start the server.** `sr-server` (or `sr-server serve`) reads `SR_CONFIG`. Check `GET /healthz` (liveness) and `GET /readyz` (checks Postgres and object storage); `sr-server healthcheck` runs the `/readyz` probe from the command line and is what the container health check uses.

   Cinema needs a connected transcode worker ([TRANSCODER.md](TRANSCODER.md)): it probes every upload as well as encoding it. Without one, uploads wait at "Checking the file". `SR_FFPROBE` is optional: set it only to have the server probe with its own ffprobe.

6. **Put the reverse proxy in front, and give the server the web build.** Set `web.root` (`SR_WEB__ROOT`) to the unpacked web build (the release file `sideroom-<tag>-web.tar.gz`, which is `apps/web/dist`): `sr-server` serves the app (`/app`, `/app/*`, every in-app path) from it to a signed-in session only and refuses to start when `app/csp.txt` is missing; the proxy serves only the public files and forwards every other path to the server (D-385). Forward `/api/*`, `/gateway` and `/cdn/*` to `server.bind`. Do not forward `/internal/*` (the shipped Caddyfile forwards only `POST /internal/csp-report`, the browsers' CSP violation reports) or `/readyz` (it names each dependency and its error; the shipped Caddyfile answers it with 404), and keep `metrics_bind` on loopback. `deploy/compose/caddy/Caddyfile.prod` does this and also serves the public part of the web app (landing, sign-in, invite, fonts, icons, service worker) with the security headers and the public Content-Security-Policy, proxying everything else to the server; `deploy/compose/prod.yml` is the whole stack as Docker Compose, and `deploy/systemd/` has the units for the plain-binary route. For everything around the install see [BACKUP.md](BACKUP.md), [UPGRADE.md](UPGRADE.md), [RUNBOOK.md](RUNBOOK.md), [GARAGE.md](GARAGE.md) and the [FAQ](FAQ.md).

7. **Set the stop timeout.** The server drains for `shutdown_grace_secs` after SIGTERM, then for jobs again. Set the container or service stop timeout above `2 * shutdown_grace_secs` (50 s by default, so use 60 s). Docker's default of 10 s cuts the drain short.

Do not run `sr-cli seed` on an installation you care about. It refuses unless `server.public_url` is local, and `--force` overrides that check (and then needs `--password`: at least 12 characters, not the built-in development password).

Backups: `sr-cli backup` takes a one-off dump with a checksum manifest and `sr-cli restore` loads one back (both need the PostgreSQL client tools); the scripts in `deploy/scripts` add the schedule, retention, object snapshots, WAL archiving and the restore drill. See [BACKUP.md](BACKUP.md). Keep the `server.secret_key` value with the backups, because the TOTP secrets in the database cannot be read without it.

### Plain binary with systemd (no Docker)

The same steps without Compose, as `deploy/scripts/smoke-systemd.sh user-service` walks them in CI (RDY-OPS-003). The units in `deploy/systemd/` expect this layout:

| Path | What goes there |
|---|---|
| `/opt/sideroom/bin/sr-server`, `/opt/sideroom/bin/sr-cli` | the static musl binaries: unpack `sideroom-<tag>-<arch>-unknown-linux-musl.tar.gz` from the release (check it against `SHA256SUMS`; the programs are in the folder named for the target), or take them out of the server image with `docker cp`, or build them, mode 0755 |
| `/opt/sideroom/web` | the web build of the same release (`sideroom-<tag>-web.tar.gz`, the built `apps/web/dist`), readable by `sideroom`. The unit sets `SR_WEB__ROOT` to it and the server refuses to start when `app/csp.txt` is missing there (D-385, step 6 above); another path goes in `server.env` |
| `/etc/sideroom/config.toml` | the template of section 4, edited for your host (mode 0640, owned by root, group `sideroom`, so the service can read it). The folder `/etc/sideroom` is mode 0750, owned by root, group `sideroom` |
| `/etc/sideroom/server.env` | the secrets, mode 0600, owned by root (below); systemd reads it before it drops privileges, so `sideroom` need not |
| `/var/lib/sideroom` | the server's state (`StateDirectory=sideroom` creates it, owned by `sideroom`); the unit's working directory |
| `/var/lib/sideroom/search` | the search indexes (messages, `library/`, `cinema/`). The unit sets `SR_SEARCH__DIR` to it and the server creates the folder at start. The built-in default is the relative `data/search`, which the read-only root cannot create |

1. **Create the service user and copy the binaries and the web build:**

   ```
   useradd --system --no-create-home --shell /usr/sbin/nologin sideroom
   install -d -m 755 /opt/sideroom/bin
   install -m 755 sr-server sr-cli /opt/sideroom/bin/
   install -d -m 755 /opt/sideroom
   tar -xzf sideroom-<tag>-web.tar.gz -C /opt/sideroom   # the release's built apps/web/dist, as /opt/sideroom/web
   test -f /opt/sideroom/web/app/csp.txt
   install -d -m 750 -o root -g sideroom /etc/sideroom
   ```

2. **Write `/etc/sideroom/config.toml`** from section 4.

3. **Write `/etc/sideroom/server.env`** (mode 0600). It is the unit's `EnvironmentFile`, so it holds `SR_CONFIG` and the secrets that are not in `config.toml`:

   ```
   SR_CONFIG=/etc/sideroom/config.toml
   SR_SERVER__SECRET_KEY=<64 hex characters, openssl rand -hex 32>
   SR_DATABASE__URL=postgres://sideroom:<password>@127.0.0.1:5432/sideroom?sslmode=disable
   SR_STORAGE__ACCESS_KEY=<bucket key id>
   SR_STORAGE__SECRET_KEY=<bucket secret>
   SR_SMTP__PASSWORD=<relay password>
   ```

4. **Migrate and bootstrap** with the same environment (steps 3 and 4 above):

   ```
   set -a; . /etc/sideroom/server.env; set +a
   /opt/sideroom/bin/sr-cli migrate
   /opt/sideroom/bin/sr-cli bootstrap --owner-username <name> --owner-email <email>
   /opt/sideroom/bin/sr-cli storage ensure-cors --origin https://chat.example.org
   ```

5. **Install and start the unit:**

   ```
   install -m 644 deploy/systemd/sr-server.service /etc/systemd/system/
   systemctl daemon-reload
   systemctl enable --now sr-server
   curl -fsS http://127.0.0.1:8080/healthz
   ```

   `systemctl stop sr-server` sends SIGTERM and waits up to `TimeoutStopSec=60` for the drain (step 7). Logs: `journalctl -u sr-server`.

6. **Run the preflight** with the same environment: `/opt/sideroom/bin/sr-cli preflight` prints the table (`deploy/RUNBOOK.md`); fix every FAIL row before the first invite ([GO-LIVE.md](GO-LIVE.md)).

On this route the backup units are `sideroom-backup` and `sideroom-restore-drill` with their timers (`sideroom-basebackup` and the `-compose` units are for the Compose route); [BACKUP.md](BACKUP.md) describes them. Put the reverse proxy in front as in step 6. CI runs this route twice: as a systemd system service with the unit as shipped (`deploy/scripts/smoke-systemd.sh system-service`), and as a user service with the sandbox lines dropped (`user-service`). On a real host use the unit as shipped.

## 6. Reverse proxy and client IP

The server takes the client address from the connection, which behind a proxy is the proxy's address. Set `server.trust_forwarded_for = true` only when the proxy sets `X-Forwarded-For` and no client can reach the server directly. The server then uses the last `X-Forwarded-For` entry. Rate limits and login throttles depend on this address. (Q57, Q143)

## 7. Development stack

For local development use the compose stack in `deploy/compose`. Run `just setup` once. It points git at `.githooks` and runs `corepack enable`.

- `just dev` starts Postgres, Garage, Caddy (http://localhost:8088), Mailpit (http://localhost:8025) and coturn, then bootstraps Garage.
- **Bucket names differ.** Compose creates the bucket named by `GARAGE_BUCKET` in `deploy/compose/.env` (the example value is `sideroom-dev`), while the server default is `sideroom`. Set `SR_STORAGE__BUCKET` to the compose value, or change `GARAGE_BUCKET`, so the two match. (Q105)
- **Secret key.** With `server.secret_key` empty, the server generates a random key on every start, so TOTP secrets are lost on restart. For development, set a fixed 64-character key in your shell or in an ignored local file: `SR_SERVER__SECRET_KEY=<64 hex>`. (Q105)
- `just serve` exports only the database URL. Export the Garage access key and secret from `deploy/compose/.env` yourself until `just serve` does it.
- Development values in `deploy/compose/.env.example` (`sideroom_dev`, the Garage keys, the TURN secret) are for local use only.
