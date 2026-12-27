#!/bin/sh
# Production stack smoke (RDY-OPS-001 and RDY-OPS-002): installs deploy/compose/prod.yml with deploy/install.sh
# on a clean Docker host, waits for it through Caddy's internal CA, and runs the backup, restore and WAL drills
# against the running containers. .github/workflows/prod-smoke.yml calls the stages in order; each one can be run
# by hand on a Linux machine with Docker, Node 22 or newer and (for cli-backups) the PostgreSQL 17 client tools.
#
#   deploy/scripts/prod-smoke.sh install       install.sh --yes against prod.yml for https://$SMOKE_DOMAIN
#   deploy/scripts/prod-smoke.sh wait          Caddy root CA, /healthz through Caddy, headers, readiness probe
#   deploy/scripts/prod-smoke.sh migrate       sr-cli migrate (again: it must be a no-op), the access-log check, a second bootstrap
#                                              (refused) and install.sh --yes again with another SR_IMAGE (D-1046)
#   deploy/scripts/prod-smoke.sh signin        Owner sign-in through Caddy and Admin > System (smoke-admin.mjs)
#   deploy/scripts/prod-smoke.sh backups       backup.sh, basebackup (the systemd command), restore.sh, restore-drill.sh,
#                                              wal-drill.sh and a live WAL segment, then the Admin > System backup time
#   deploy/scripts/prod-smoke.sh cli-backups   sr-cli upgrade --dry-run, backup, restore, restore --force on the host
#   deploy/scripts/prod-smoke.sh preflight     sr-cli preflight --insecure-tls on the host against the running stack;
#                                              every row must pass except the ones the smoke cannot have (below)
#   deploy/scripts/prod-smoke.sh logs          container logs and state, for a failed run
#
# The upgrade drill (RDY-OPS-007, the `upgrade` job of prod-smoke.yml; it does not use the stages above except wait and
# logs). It installs the PREVIOUS release, upgrades to this checkout following deploy/UPGRADE.md, then rolls back:
#
#   deploy/scripts/prod-smoke.sh base-sha          print the commit to use as the previous release (below)
#   deploy/scripts/prod-smoke.sh upgrade-prepare   unpack deploy/ and packages/starter-packs of that commit into $SMOKE_WORK/live
#   deploy/scripts/prod-smoke.sh upgrade-install   install.sh --yes from that copy with the previous image
#   deploy/scripts/prod-smoke.sh upgrade-seed      sr-cli seed, a Cinema title and a marker message through the API
#   deploy/scripts/prod-smoke.sh upgrade-backup    UPGRADE.md step 2 (backup.sh in the postgres container), restore-drill.sh
#   deploy/scripts/prod-smoke.sh upgrade-apply     UPGRADE.md steps 3 to 7: new deploy files, new SR_IMAGE, sr-cli upgrade, restart
#   deploy/scripts/prod-smoke.sh upgrade-verify L  sign in and check the data (L: before, after-upgrade, after-rollback)
#   deploy/scripts/prod-smoke.sh upgrade-rollback  UPGRADE.md "Rolling back": the dump into a fresh database, previous image
#
#   SMOKE_PREV_IMAGE  the previous release image, loaded on this host (upgrade-install, upgrade-rollback)
#   SMOKE_BASE_SHA    the previous release commit (upgrade-prepare, upgrade-rollback); base-sha prints it
#
#   SMOKE_IMAGE     server image already built or loaded on this host (install)
#   SMOKE_WEB_DIR   absolute path of the built web app, apps/web/dist (install)
#   SMOKE_DOMAIN    default smoke.localhost: Caddy issues .localhost names from its own CA, and the name has a dot
#                   as install.sh requires. install adds it to /etc/hosts (sudo) so browsers and curl resolve it.
#   SMOKE_SKIP_HOSTS=1  do not touch /etc/hosts (the name already resolves)
#   SMOKE_WORK      scratch folder for the Owner password, the CA certificate and the host-side dumps
#   SMOKE_CLI_BIN          sr-cli binary for cli-backups (the static one taken out of the image)
set -eu
here=$(cd "$(dirname "$0")" && pwd)
. "$here/lib.sh"

repo=$(cd "$here/../.." && pwd)
domain=${SMOKE_DOMAIN:-smoke.localhost}
work=${SMOKE_WORK:-${RUNNER_TEMP:-/tmp}/sr-prod-smoke}
# The deploy files the stack runs from. Ordinarily this checkout's; the upgrade drill runs from a copy it unpacks
# from the previous release (SMOKE_DEPLOY_DIR, default $work/live/deploy for the upgrade-* stages) and updates in place.
live=$work/live
case ${1:-} in
  upgrade-*) deploy_dir=${SMOKE_DEPLOY_DIR:-$live/deploy} ;;
  *) deploy_dir=${SMOKE_DEPLOY_DIR:-$repo/deploy} ;;
esac
compose_dir=$deploy_dir/compose
env_file=$compose_dir/.env.prod
base_url=https://$domain
ca=$work/caddy-root.crt
pwfile=$work/owner-password
# The operator's two files (D-1046): the server env file prod.yml reads if it exists and the secrets folder it mounts
# read-only. The defaults are under /etc/sideroom, which this script (run as an ordinary user) cannot create, so the
# smoke keeps them in its scratch folder; install.sh creates both there. What this cannot prove: the /etc defaults.
export SR_SERVER_ENV_FILE=${SR_SERVER_ENV_FILE:-$work/server.env}
export SR_SECRETS_DIR=${SR_SECRETS_DIR:-$work/secrets}

dc() { docker compose -f "$compose_dir/prod.yml" --env-file "$env_file" "$@"; }
sr_cli_c() { dc run --rm --no-deps --entrypoint /usr/local/bin/sr-cli sr-server "$@"; }
# Run a shell command inside the postgres container as the postgres user (what the packaged scripts expect).
pg_user() { dc exec -T -u postgres postgres sh -c "$1"; }
# A query against one database of the stack's Postgres, over the local socket; prints the bare value.
q() { dc exec -T postgres psql -X -A -t -v ON_ERROR_STOP=1 -U sideroom -d "$1" -c "$2"; }
curl_ca() { curl --fail --silent --show-error --cacert "$ca" "$@"; }
env_value() { sed -n "s/^$1=//p" "$env_file" | head -n 1 | sed "s/^'//; s/'\$//"; }

sudo_run() {
  if [ "$(id -u)" = "0" ]; then "$@"; else sudo "$@"; fi
}

# GitHub's runners keep their own proxy on 127.0.0.2:443, so a stack that asks for 443 on every address cannot start.
# There, publish Caddy on 127.0.0.1 only, which is where /etc/hosts points $domain. The shipped prod.yml is unchanged.
loopback_ports() {
  [ "${GITHUB_ACTIONS:-}" = "true" ] || return 0
  [ -f "$compose_dir/prod.yml" ] || return 0
  sed -i -E 's#^( *- )"(80:80|443:443|443:443/udp)"#\1"127.0.0.1:\2"#' "$compose_dir/prod.yml"
}

# `install_with <image>`: install.sh --yes from $deploy_dir with that server image.
install_with() {
  image=$1
  : "${SMOKE_WEB_DIR:?set SMOKE_WEB_DIR}"
  need docker
  [ -f "$SMOKE_WEB_DIR/index.html" ] || die "$SMOKE_WEB_DIR has no index.html: build the web app first (pnpm --filter @sideroom/web build)"
  umask 077
  mkdir -p "$work"
  if [ ! -f "$pwfile" ]; then
    need openssl
    openssl rand -hex 16 >"$pwfile"
  fi
  if [ "${SMOKE_SKIP_HOSTS:-0}" != "1" ] && ! grep -q "[[:space:]]$domain\$" /etc/hosts 2>/dev/null; then
    log "adding $domain to /etc/hosts"
    echo "127.0.0.1 $domain" | sudo_run tee -a /etc/hosts >/dev/null
  fi
  loopback_ports
  log "install.sh --yes for https://$domain with image $image"
  SR_DOMAIN=$domain SR_IMAGE=$image SR_WEB_DIR=$SMOKE_WEB_DIR \
    SMTP_HOST=mail.example.org SMTP_PORT=587 SMTP_TLS=starttls \
    SR_OWNER_USERNAME=owner SR_OWNER_EMAIL=owner@example.test SR_OWNER_PASSWORD=$(cat "$pwfile") \
    SR_GARAGE_CAPACITY=1G SR_INGEST_DIR="$work/ingest" SR_PAYMENTS_ELECTRS=no \
    SR_INSTALL_SKIP_PULL=1 SR_INSTALL_PREFLIGHT=warn SR_INSTALL_PREFLIGHT_ARGS=--insecure-tls \
    sh "$deploy_dir/install.sh" --yes
  [ "$(stat -c %a "$env_file")" = "600" ] || die ".env.prod is not mode 0600"
}

stage_install() {
  : "${SMOKE_IMAGE:?set SMOKE_IMAGE}"
  install_with "$SMOKE_IMAGE"
}

fetch_ca() {
  i=0
  while [ "$i" -lt 60 ]; do
    if dc cp caddy:/data/caddy/pki/authorities/local/root.crt "$ca" >/dev/null 2>&1 && [ -s "$ca" ]; then
      return 0
    fi
    i=$((i + 1))
    sleep 2
  done
  die "Caddy never wrote its internal root certificate"
}

stage_wait() {
  log "waiting for sr-server to report healthy (migrations and the search index can take a while on first boot)"
  i=0
  while :; do
    state=$(docker inspect -f '{{.State.Health.Status}}' "$(dc ps -q sr-server)" 2>/dev/null || echo missing)
    [ "$state" = "healthy" ] && break
    i=$((i + 1))
    [ "$i" -lt 90 ] || die "sr-server is $state after 3 minutes"
    sleep 2
  done
  fetch_ca
  log "healthz through Caddy at $base_url"
  i=0
  until curl_ca "$base_url/healthz" >/dev/null 2>&1; do
    i=$((i + 1))
    [ "$i" -lt 60 ] || { curl_ca -v "$base_url/healthz" || true; die "$base_url/healthz never answered"; }
    sleep 2
  done
  log "healthz: $(curl_ca "$base_url/healthz")"

  headers=$(curl_ca -I "$base_url/")
  echo "$headers" | grep -qi '^strict-transport-security:' || die "no HSTS header on /"
  echo "$headers" | grep -qi '^content-security-policy:.*frame-ancestors' || die "no CSP with frame-ancestors on /"
  code=$(curl --silent --output /dev/null --write-out '%{http_code}' --cacert "$ca" "$base_url/internal/metrics")
  [ "$code" = "404" ] || die "/internal/metrics answered $code through Caddy (want 404)"
  # SEC-AUD-031: readiness names each dependency and its error, so it is never served to visitors. (The upgrade
  # drill's previous release may predate the Caddy block; it is checked once its Caddyfile has it.)
  if grep -q 'handle /readyz' "$compose_dir/caddy/Caddyfile.prod"; then
    code=$(curl --silent --output /dev/null --write-out '%{http_code}' --cacert "$ca" "$base_url/readyz")
    [ "$code" = "404" ] || die "/readyz answered $code through Caddy (want 404)"
  fi
  curl_ca "$base_url/" | grep -qi '<div id="root"' || die "the web app shell is not served at /"
  # The container health check: sr-server probes its own /readyz (database and storage).
  dc exec -T sr-server /usr/local/bin/sr-server healthcheck
  log "stack is up behind Caddy"
}

stage_migrate() {
  log "sr-cli migrate (install.sh already ran it once: this one must change nothing)"
  sr_cli_c migrate
  sr_cli_c verify-access-log
  # install.sh created the Owner with bootstrap; a second bootstrap must refuse rather than make a second one.
  out=$(SR_OWNER_PASSWORD=$(cat "$pwfile") dc run --rm --no-deps -e SR_OWNER_PASSWORD --entrypoint /usr/local/bin/sr-cli sr-server \
    bootstrap --owner-username owner --owner-email owner@example.test 2>&1) && second=ok || second=refused
  echo "second bootstrap: $second"
  echo "$out" | tail -n 3
  rerun_install
}

# The installer's rerun path, on the running stack (D-1041, D-1046, SEC-AUD-577): install.sh --yes again with an SR_IMAGE that
# differs from the stored one and without the Owner password. It must warn that the image given now is ignored, leave
# .env.prod as it was, pull nothing, show no Owner password or sign-in link (the Owner exists), and leave the stack healthy
# with the secrets folder mounted read-only. The warning text below is the one in install.sh ("the value given now (...)
# is ignored"); deploy_files.rs keeps the two equal.
rerun_install() {
  stored=$(env_value SR_IMAGE)
  [ -n "$stored" ] || die "no SR_IMAGE in $env_file"
  other=registry.invalid/sideroom/rerun-never-pulled:0
  before=$(cksum <"$env_file")
  log "install.sh --yes again with SR_IMAGE=$other (the stored image is $stored): it must warn and change nothing"
  rerun_rc=0
  rerun_out=$(SR_IMAGE=$other SR_OWNER_USERNAME=owner SR_OWNER_EMAIL=owner@example.test SR_GARAGE_CAPACITY=1G     SR_INSTALL_SKIP_PULL=1 SR_INSTALL_PREFLIGHT=warn SR_INSTALL_PREFLIGHT_ARGS=--insecure-tls     sh "$deploy_dir/install.sh" --yes 2>&1) || rerun_rc=$?
  printf '%s
' "$rerun_out" | tail -n 25
  [ "$rerun_rc" = "0" ] || die "the rerun of install.sh exited $rerun_rc"
  printf '%s
' "$rerun_out" | grep -F "the value given now ($other) is ignored" >/dev/null     || die "the rerun did not warn that the SR_IMAGE given now is ignored"
  [ "$(env_value SR_IMAGE)" = "$stored" ] || die ".env.prod no longer names the first image after the rerun"
  [ "$(cksum <"$env_file")" = "$before" ] || die ".env.prod changed in the rerun"
  if docker image inspect "$other" >/dev/null 2>&1; then die "the rerun pulled or loaded $other"; fi
  # The Owner exists: no password and no one-time link may be shown again (the installer has none to show).
  if printf '%s
' "$rerun_out" | grep -E "Owner password ((generated now|change it after)" >/dev/null; then
    die "the rerun printed an Owner password"
  fi
  if printf '%s
' "$rerun_out" | grep -F "$(cat "$pwfile")" >/dev/null; then die "the rerun printed the Owner password"; fi
  printf '%s
' "$rerun_out" | grep -F "cannot be shown again" >/dev/null     || die "the rerun did not say the first run's sign-in link cannot be shown again"
  state=$(docker inspect -f '{{.State.Health.Status}}' "$(dc ps -q sr-server)" 2>/dev/null || echo missing)
  [ "$state" = "healthy" ] || die "sr-server is $state after the rerun"
  mounts=$(docker inspect -f '{{range .Mounts}}{{.Destination}} rw={{.RW}}{{println}}{{end}}' "$(dc ps -q sr-server)")
  printf '%s
' "$mounts" | grep -Fx "/run/secrets/sideroom rw=false" >/dev/null     || die "sr-server has no read-only /run/secrets/sideroom mount (mounts: $mounts)"
  log "rerun: warned, wrote nothing, pulled nothing, showed no password, sr-server healthy with the secrets folder mounted read-only"
}

stage_signin() {
  NODE_EXTRA_CA_CERTS=$ca SMOKE_URL=$base_url SMOKE_OWNER_PASSWORD_FILE=$pwfile \
    node "$here/smoke-admin.mjs" signin
}

stage_backups() {
  need docker
  fetch_ca
  q sideroom "select count(*) from accounts" >/dev/null

  log "1/6 backup.sh inside the postgres container (the pg-backups volume sr-server reads)"
  pg_user 'SR_DATABASE_URL=postgres://sideroom@/sideroom SR_BACKUP_DIR=/var/backups/sideroom SR_BACKUP_DIR_MODE=750 sh /opt/sideroom/scripts/backup.sh'
  dump=$(pg_user 'ls -1 /var/backups/sideroom/db/sideroom-*.dump | sort | tail -n 1' | tr -d '\r')
  [ -n "$dump" ] || die "backup.sh left no dump"
  log "dump: $dump"

  log "2/6 the base backup, with the exact command of deploy/systemd/sideroom-basebackup.service"
  unit_cmd=$(sed -n 's/^ExecStart=.* exec -T -u postgres postgres sh -c "\(.*\)"$/\1/p' "$repo/deploy/systemd/sideroom-basebackup.service")
  [ -n "$unit_cmd" ] || die "could not read the command out of sideroom-basebackup.service"
  pg_user "$unit_cmd"
  dc exec -T postgres sh -c 'ls /var/backups/sideroom/base/base-*/backup.json' >/dev/null || die "no base backup was written"

  log "2b/6 the point-in-time recovery of deploy/BACKUP.md, from that base backup into a scratch volume"
  pitr_volume=sideroom_recovered_smoke
  docker volume rm "$pitr_volume" >/dev/null 2>&1 || true
  base=$(pg_user 'ls -1d /var/backups/sideroom/base/base-* | sort | tail -n 1' | tr -d '\r')
  dc run --rm --no-deps -T --user root -v "$pitr_volume:/recovered" postgres chown postgres:postgres /recovered
  dc run --rm --no-deps -T --user postgres -v "$pitr_volume:/recovered" postgres sh -ec "
    sh /opt/sideroom/scripts/pitr-restore.sh '$base' /recovered/data /var/lib/postgresql/wal-archive
    pg_ctl -D /recovered/data -o '-c listen_addresses= -k /tmp' -w -t 120 start
    psql -X -A -t -v ON_ERROR_STOP=1 -h /tmp -U sideroom -d sideroom -c 'select count(*) from accounts'
    pg_ctl -D /recovered/data -w stop"
  docker volume rm "$pitr_volume" >/dev/null

  log "3/6 restore.sh into a second database"
  q postgres "drop database if exists sideroom_restored"
  q postgres "create database sideroom_restored"
  pg_user "sh /opt/sideroom/scripts/restore.sh '$dump' postgres://sideroom@/sideroom_restored"
  src_tables=$(q sideroom "select count(*) from information_schema.tables where table_schema='public'")
  new_tables=$(q sideroom_restored "select count(*) from information_schema.tables where table_schema='public'")
  src_mig=$(q sideroom "select count(*) from _sqlx_migrations")
  new_mig=$(q sideroom_restored "select count(*) from _sqlx_migrations")
  src_acc=$(q sideroom "select count(*) from accounts")
  new_acc=$(q sideroom_restored "select count(*) from accounts")
  echo "tables $src_tables/$new_tables, migrations $src_mig/$new_mig, accounts $src_acc/$new_acc (live/restored)"
  [ "$src_tables" = "$new_tables" ] && [ "$src_mig" = "$new_mig" ] && [ "$src_acc" = "$new_acc" ] \
    || die "the restored database differs from the live one"
  # Restoring again without SR_RESTORE_FORCE must be refused.
  if pg_user "sh /opt/sideroom/scripts/restore.sh '$dump' postgres://sideroom@/sideroom_restored" >/dev/null 2>&1; then
    die "restore.sh overwrote a non-empty database without SR_RESTORE_FORCE"
  fi
  q postgres "drop database sideroom_restored"

  log "4/6 restore-drill.sh against the newest dump (leaves restore-drill.ok for Admin > System)"
  pg_user 'SR_DATABASE_URL=postgres://sideroom@/sideroom SR_BACKUP_DIR=/var/backups/sideroom sh /opt/sideroom/scripts/restore-drill.sh'

  log "5/6 wal-drill.sh: a scratch cluster in the postgres image, restored to a chosen moment"
  pg_user 'sh /opt/sideroom/scripts/wal-drill.sh'

  log "6/6 the live cluster archives WAL into the wal-archive volume"
  before=$(pg_user 'ls /var/lib/postgresql/wal-archive | wc -l' | tr -d '\r ')
  q sideroom "select pg_switch_wal()" >/dev/null
  i=0
  while :; do
    now=$(pg_user 'ls /var/lib/postgresql/wal-archive | wc -l' | tr -d '\r ')
    [ "$now" -gt "$before" ] && break
    i=$((i + 1))
    [ "$i" -lt 30 ] || die "no WAL segment reached the archive (archive_command is failing: see the postgres log)"
    sleep 2
  done
  echo "wal-archive holds $now segment(s)"

  log "Admin > System shows the backup time"
  NODE_EXTRA_CA_CERTS=$ca SMOKE_URL=$base_url SMOKE_OWNER_PASSWORD_FILE=$pwfile \
    node "$here/smoke-admin.mjs" backup-time --dir /var/backups/sideroom --max-age-min 45 --expect-verify
}

# The host-side sr-cli (the static one taken out of the image) with the stack's configuration, reaching Postgres
# and Garage by their container addresses. `cli <database> <args>`.
host_cli_setup() {
  : "${SMOKE_CLI_BIN:?set SMOKE_CLI_BIN to the sr-cli binary}"
  need docker
  pgip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$(dc ps -q postgres)")
  garageip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$(dc ps -q garage)")
  [ -n "$pgip" ] && [ -n "$garageip" ] || die "could not find the postgres and garage container addresses"
  pgpw=$(env_value POSTGRES_PASSWORD)
  [ -n "$pgpw" ] || die "no POSTGRES_PASSWORD in $env_file"
}
cli() {
  db=$1
  shift
  env "SR_DATABASE__URL=postgres://sideroom:$pgpw@$pgip:5432/$db?sslmode=disable" \
    "SR_SERVER__PUBLIC_URL=$base_url" "SR_SERVER__SECRET_KEY=$(env_value SR_SECRET_KEY)" \
    "SR_STORAGE__ENDPOINT=http://$garageip:3900" SR_STORAGE__REGION=garage \
    "SR_STORAGE__BUCKET=$(env_value GARAGE_BUCKET)" "SR_STORAGE__ACCESS_KEY=$(env_value GARAGE_ACCESS_KEY)" \
    "SR_STORAGE__SECRET_KEY=$(env_value GARAGE_SECRET_KEY)" \
    "SR_SMTP__HOST=$(env_value SMTP_HOST)" "SR_SMTP__PORT=$(env_value SMTP_PORT)" \
    "SR_SMTP__TLS=$(env_value SMTP_TLS)" "SR_SMTP__FROM=SIDE ROOM <no-reply@example.test>" \
    "$SMOKE_CLI_BIN" "$@"
}

# RDY-OPS-004 in the smoke: sr-cli preflight from the host, where smoke.localhost resolves to Caddy (the one-off
# container install.sh runs it in cannot resolve that name, so its public URL row fails there). --insecure-tls
# accepts Caddy's internal CA. Every row must pass, except the ones this stack cannot pass by construction (row ids
# are stable, D-356):
#   public-url  must be WARN: the certificate was not verified (--insecure-tls never yields PASS, D-357); the
#               headers are still checked, so a missing HSTS or CSP is a FAIL and fails the stage
#   smtp        the smoke has no mail relay (SMTP_HOST=mail.example.org is a placeholder): any status
#   esplora     payments are off on the smoke stack, so the row is PASS ("payments are off") and the private-address
#               rule (D-358) never applies; it must stay PASS
#   turn        prod.yml runs no coturn: WARN ("no TURN configured") is expected; a FAIL is not
#   disk        the host-side run sees the runner's disk, not the containers' volumes, so data paths such as
#               data/search read as unreadable (WARN); a FAIL (a full disk) still fails the stage
# Anything else that is not PASS fails the stage. The command's exit code is not used (the smtp row fails it).
stage_preflight() {
  need node
  host_cli_setup
  log "sr-cli preflight --insecure-tls (table)"
  cli sideroom preflight --insecure-tls || true
  log "sr-cli preflight --insecure-tls --json (checked)"
  json=$work/preflight.json
  cli sideroom preflight --insecure-tls --json >"$json" || true
  node -e '
    const r = JSON.parse(require("fs").readFileSync(process.argv[1], "utf8"));
    const allowed = { "public-url": ["warn"], smtp: ["pass", "warn", "fail"], turn: ["pass", "warn"], disk: ["pass", "warn"], web: ["pass", "warn"] };
    const bad = r.checks.filter((c) => !(allowed[c.id] ?? ["pass"]).includes(c.status));
    for (const c of r.checks) console.log(`${c.status.padEnd(4)}  ${c.id.padEnd(12)}  ${c.detail}`);
    for (const id of ["database", "migrations", "storage", "public-url", "vapid", "secrets"]) {
      if (!r.checks.some((c) => c.id === id)) bad.push({ id, status: "missing", detail: "row not in the report" });
    }
    if (bad.length) {
      console.error("preflight rows that must pass on the smoke stack:");
      for (const c of bad) console.error(`  ${c.id}: ${c.status}: ${c.detail}`);
      process.exit(1);
    }
    console.log(`preflight: ${r.passed} passed, ${r.warned} warned, ${r.failed} failed (only the allowed rows)`);
  ' "$json"
}

stage_cli_backups() {
  need pg_dump
  need pg_restore
  host_cli_setup
  dir=$work/srcli-backups
  rm -rf "$dir"

  log "1/4 sr-cli upgrade --dry-run on the live database"
  cli sideroom upgrade --dry-run --backup-dir "$dir"

  log "2/4 sr-cli backup"
  cli sideroom backup --dir "$dir"
  dump=$(ls -1 "$dir"/db/sideroom-*.dump | sort | tail -n 1)
  [ -f "$dump.json" ] || die "sr-cli backup wrote no manifest"
  grep -q '"sha256"' "$dump.json" || die "the manifest has no checksum"

  log "3/4 sr-cli restore into an empty database, then again without --force (refused), then with --force"
  q postgres "drop database if exists sideroom_srcli"
  q postgres "create database sideroom_srcli"
  cli sideroom_srcli restore "$dump"
  if cli sideroom_srcli restore "$dump" >/dev/null 2>&1; then
    die "sr-cli restore overwrote a non-empty database without --force"
  fi
  cli sideroom_srcli restore "$dump" --force
  src_tables=$(q sideroom "select count(*) from information_schema.tables where table_schema='public'")
  new_tables=$(q sideroom_srcli "select count(*) from information_schema.tables where table_schema='public'")
  src_acc=$(q sideroom "select count(*) from accounts")
  new_acc=$(q sideroom_srcli "select count(*) from accounts")
  echo "tables $src_tables/$new_tables, accounts $src_acc/$new_acc (live/restored)"
  [ "$src_tables" = "$new_tables" ] && [ "$src_acc" = "$new_acc" ] || die "the sr-cli restore differs from the live database"

  log "4/4 sr-cli upgrade --dry-run on the restored copy, and a tampered dump is refused"
  cli sideroom_srcli upgrade --dry-run --backup-dir "$dir"
  cp "$dump" "$dir/tampered.dump"
  cp "$dump.json" "$dir/tampered.dump.json"
  echo tamper >>"$dir/tampered.dump"
  if cli sideroom_srcli restore "$dir/tampered.dump" --force >/dev/null 2>&1; then
    die "sr-cli restore accepted a dump that does not match its manifest"
  fi
  q postgres "drop database sideroom_srcli"
  log "sr-cli backup, restore, restore --force and upgrade --dry-run all work"
}

# --- the upgrade drill (RDY-OPS-007) ------------------------------------------------------------------------------
# Which commit is "the previous release"? The merge base of the change with its target branch (GITHUB_BASE_REF for a
# pull request, else main), so a branch is judged against what it forked from. A change that has no merge base, or
# sits on the target itself (a push to main, the weekly run), is compared with the commit before it. A pull request
# run checks out the merge commit; its second parent is the branch head.
stage_base_sha() {
  need git
  cd "$repo"
  target=${GITHUB_BASE_REF:-main}
  head=HEAD
  if [ "${GITHUB_EVENT_NAME:-}" = "pull_request" ] && git rev-parse -q --verify HEAD^2 >/dev/null; then
    head=HEAD^2
  fi
  head_sha=$(git rev-parse "$head")
  base=
  if git rev-parse -q --verify "origin/$target" >/dev/null; then
    base=$(git merge-base "origin/$target" "$head" 2>/dev/null || true)
  fi
  if [ -z "$base" ] || [ "$base" = "$head_sha" ]; then
    base=$(git rev-parse -q --verify "$head_sha^1" || true)
    [ -n "$base" ] || die "no previous commit to upgrade from (is the checkout shallow? use fetch-depth: 0)"
    echo "no merge base with origin/$target apart from the commit itself: comparing with the commit before it" >&2
  fi
  echo "$base"
}

upgrade_state() { echo "$work/upgrade-$1"; }

# `set_image <image>`: UPGRADE.md step 4 on Compose, the SR_IMAGE line of .env.prod.
set_image() {
  grep -q '^SR_IMAGE=' "$env_file" || die "no SR_IMAGE line in $env_file"
  sed -i "s|^SR_IMAGE=.*|SR_IMAGE=$1|" "$env_file"
  grep -qx "SR_IMAGE=$1" "$env_file" || die "could not set SR_IMAGE in $env_file"
}

# `unpack_release <commit>`: the deploy files of a commit over the live copy. Tracked files are overwritten; the files
# an installation generates (.env.prod, garage.prod.toml) are not in the commit and stay.
unpack_release() {
  need git
  need tar
  mkdir -p "$live"
  git -C "$repo" archive "$1" deploy packages/starter-packs | tar -x -C "$live"
  loopback_ports
}

stage_upgrade_prepare() {
  : "${SMOKE_BASE_SHA:?set SMOKE_BASE_SHA (prod-smoke.sh base-sha prints it)}"
  rm -rf "$live"
  unpack_release "$SMOKE_BASE_SHA"
  [ -f "$deploy_dir/install.sh" ] || die "$SMOKE_BASE_SHA has no deploy/install.sh"
  log "the previous release, $SMOKE_BASE_SHA, is unpacked in $live"
}

stage_upgrade_install() {
  : "${SMOKE_PREV_IMAGE:?set SMOKE_PREV_IMAGE}"
  [ -f "$deploy_dir/install.sh" ] || die "no $deploy_dir/install.sh: run upgrade-prepare first"
  log "installing the PREVIOUS release with image $SMOKE_PREV_IMAGE"
  install_with "$SMOKE_PREV_IMAGE"
}

# Client environment for the node scripts.
node_env() {
  fetch_ca
  NODE_EXTRA_CA_CERTS=$ca SMOKE_URL=$base_url SMOKE_OWNER_PASSWORD_FILE=$pwfile SMOKE_WORK=$work "$@"
}

stage_upgrade_seed() {
  need node
  log "sr-cli seed (the ordinary seed, not --scale) on the previous release"
  out=$(sr_cli_c seed 2>&1) || { echo "$out"; die "sr-cli seed failed"; }
  echo "$out"
  echo "$out" | grep -q 'created dev guild' || die "the seed made no dev guild"
  echo "$out" | grep -q 'library sample series' || die "the seed made no Library samples (the sentence above says why)"
  log "a Cinema title, a marker message and the Library figures through the API"
  node_env node "$here/upgrade-check.mjs" seed
}

stage_upgrade_backup() {
  need node
  log "UPGRADE.md step 2: backup.sh in the postgres container"
  # The command is read out of UPGRADE.md so the page and the drill cannot drift apart.
  cmd=$(sed -n "s/^[[:space:]]*\$dc exec -T -u postgres postgres sh -c '\(.*\)'[[:space:]]*\$/\1/p" "$repo/deploy/UPGRADE.md" | head -n 1)
  [ -n "$cmd" ] || die "deploy/UPGRADE.md has no backup command of the form: \$dc exec -T -u postgres postgres sh -c '...'"
  pg_user "$cmd"
  dump=$(pg_user 'ls -1 /var/backups/sideroom/db/sideroom-*.dump | sort | tail -n 1' | tr -d '\r')
  [ -n "$dump" ] || die "backup.sh left no dump"
  pg_user "test -f '$dump.json'" || die "backup.sh left no manifest for $dump"
  echo "$dump" >"$(upgrade_state dump)"
  q sideroom "select count(*) from _sqlx_migrations" >"$(upgrade_state migrations)"
  log "dump $dump taken at $(cat "$(upgrade_state migrations)") migrations"
  log "UPGRADE.md step 2: restore-drill.sh still passes"
  pg_user 'SR_DATABASE_URL=postgres://sideroom@/sideroom SR_BACKUP_DIR=/var/backups/sideroom sh /opt/sideroom/scripts/restore-drill.sh'
}

stage_upgrade_apply() {
  : "${SMOKE_IMAGE:?set SMOKE_IMAGE (the image of this checkout)}"
  need docker
  log "UPGRADE.md step 3: the new release's deploy files over the installed ones"
  unpack_release HEAD
  # New keys in .env.prod.example are added with their example value; one that needs a secret is the operator's job.
  for key in $(sed -n 's/^\([A-Z][A-Z0-9_]*\)=.*/\1/p' "$compose_dir/.env.prod.example"); do
    if grep -q "^$key=" "$env_file"; then continue; fi
    line=$(grep "^$key=" "$compose_dir/.env.prod.example" | head -n 1)
    case $line in
      *CHANGE_ME*) die "the release adds the .env.prod key $key, which needs a value only the operator can make" ;;
    esac
    log "the release adds the .env.prod key $key: taking the example's $line"
    printf '%s\n' "$line" >>"$env_file"
  done
  log "UPGRADE.md step 4: SR_IMAGE -> $SMOKE_IMAGE (the image is already loaded on this host: nothing to pull)"
  set_image "$SMOKE_IMAGE"
  log "UPGRADE.md step 5: the web build is the same directory (SR_WEB_DIR), nothing to unpack"
  log "UPGRADE.md step 6: sr-cli upgrade --dry-run, then sr-cli upgrade --no-backup, with the new image; the old server is stopped first (wave 116 release)"
  sr_cli_c upgrade --dry-run
  dc stop sr-server
  sr_cli_c upgrade --no-backup
  log "$(q sideroom "select count(*) from _sqlx_migrations") migrations applied (was $(cat "$(upgrade_state migrations)") at the backup)"
  log "UPGRADE.md step 7: restart sr-server on the new image"
  dc up -d --force-recreate sr-server
  # UPGRADE.md step 5 and the D-385 release note (step 2): Caddy reads the release's Caddyfile only when it is
  # recreated. Without this the previous file's try_files fallback keeps serving index.html for every path, so the
  # gate never sees /board and /register is the landing shell.
  log "UPGRADE.md step 5: recreate Caddy so it reads the release's Caddyfile"
  dc up -d --no-deps --force-recreate caddy
}

# `upgrade-verify <before|after-upgrade|after-rollback>`: Owner sign-in through Caddy and Admin > System, then the
# data checks of upgrade-check.mjs. The label picks the extras (see that script).
stage_upgrade_verify() {
  need node
  label=${1:-}
  case $label in
    before) flags= ;;
    after-upgrade) flags=--write-marker ;;
    after-rollback) flags=--expect-marker-gone ;;
    *) die "usage: prod-smoke.sh upgrade-verify before|after-upgrade|after-rollback" ;;
  esac
  log "verify ($label): sign in through Caddy"
  node_env node "$here/smoke-admin.mjs" signin
  log "verify ($label): the data through the API"
  # shellcheck disable=SC2086 # at most one flag
  node_env node "$here/upgrade-check.mjs" verify $flags
}

stage_upgrade_rollback() {
  : "${SMOKE_PREV_IMAGE:?set SMOKE_PREV_IMAGE}"
  : "${SMOKE_BASE_SHA:?set SMOKE_BASE_SHA}"
  need docker
  dump=$(cat "$(upgrade_state dump)") || die "no dump recorded: run upgrade-backup first"
  log "UPGRADE.md \"Rolling back\": stop sr-server, put the pre-upgrade dump into a fresh database"
  dc stop sr-server
  q postgres "drop database sideroom with (force)"
  q postgres "create database sideroom"
  pg_user "sh /opt/sideroom/scripts/restore.sh '$dump' postgres://sideroom@/sideroom"
  got=$(q sideroom "select count(*) from _sqlx_migrations")
  want=$(cat "$(upgrade_state migrations)")
  [ "$got" = "$want" ] || die "the restored database has $got migrations, the backup had $want"
  log "restored: $got migrations, as at the backup"
  log "the previous deploy files and the previous image back, then start"
  unpack_release "$SMOKE_BASE_SHA"
  set_image "$SMOKE_PREV_IMAGE"
  dc up -d sr-server
  # The index still holds what was written after the dump.
  sr_cli_c reindex
  # The previous Caddyfile goes with the previous server (it is read only when Caddy is recreated).
  dc up -d --no-deps --force-recreate caddy
}

stage_logs() {
  # What holds the web ports, for when Caddy could not start.
  sudo -n ss -Htanp "( sport = :80 or sport = :443 )" || true
  dc ps -a || true
  dc logs --no-color --tail 80 || true
}

stage=${1:-}
case $stage in
  install) stage_install ;;
  wait) stage_wait ;;
  migrate) stage_migrate ;;
  signin) stage_signin ;;
  backups) stage_backups ;;
  cli-backups) stage_cli_backups ;;
  preflight) stage_preflight ;;
  logs) stage_logs ;;
  base-sha) stage_base_sha ;;
  upgrade-prepare) stage_upgrade_prepare ;;
  upgrade-install) stage_upgrade_install ;;
  upgrade-seed) stage_upgrade_seed ;;
  upgrade-backup) stage_upgrade_backup ;;
  upgrade-apply) stage_upgrade_apply ;;
  upgrade-verify) stage_upgrade_verify "${2:-}" ;;
  upgrade-rollback) stage_upgrade_rollback ;;
  *) die "usage: prod-smoke.sh install|wait|migrate|signin|backups|cli-backups|preflight|logs|base-sha|upgrade-prepare|upgrade-install|upgrade-seed|upgrade-backup|upgrade-apply|upgrade-verify|upgrade-rollback" ;;
esac
