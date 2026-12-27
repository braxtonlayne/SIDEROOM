#!/bin/sh
# Snapshot the file uploads of the Compose stack (D-1062): the garage-meta and garage-data volumes together, with
# the operator's rustic or restic. Run on the host, as root (the volumes belong to it). Garage is stopped for the
# copy and always started again, whether the copy worked or not.
#
#   SR_BACKUP_REPOSITORY   rustic/restic repository; without it nothing is stopped and nothing is copied
#   RUSTIC_PASSWORD_FILE   password file for the repository (restic also reads RESTIC_PASSWORD_FILE itself)
#   SR_COMPOSE_PROJECT     the Compose project name (default sideroom, the `name:` of prod.yml)
set -eu
here=$(cd "$(dirname "$0")" && pwd)
. "$here/lib.sh"

[ -n "${SR_BACKUP_REPOSITORY:-}" ] ||
  die "set SR_BACKUP_REPOSITORY (/etc/sideroom/backup.env) to an off-machine rustic or restic repository first"
if command -v rustic >/dev/null 2>&1; then
  tool=rustic
elif command -v restic >/dev/null 2>&1; then
  tool=restic
else
  die "neither rustic nor restic is installed"
fi
need docker

project=${SR_COMPOSE_PROJECT:-sideroom}
data=$(docker volume inspect -f '{{.Mountpoint}}' "${project}_garage-data") || die "no volume ${project}_garage-data"
meta=$(docker volume inspect -f '{{.Mountpoint}}' "${project}_garage-meta") || die "no volume ${project}_garage-meta"
[ -d "$data" ] && [ -d "$meta" ] || die "cannot read the Garage volumes (run this as root)"

compose_dir=$here/../compose
dc() { docker compose -f "$compose_dir/prod.yml" --env-file "$compose_dir/.env.prod" "$@"; }

start_garage() {
  dc start garage || die "GARAGE IS STILL STOPPED: run 'docker compose start garage' now"
}
trap start_garage EXIT
trap 'exit 1' HUP INT TERM

log "stopping garage: file uploads are unavailable until the copy is done"
dc stop garage
if [ -n "${RUSTIC_PASSWORD_FILE:-}" ]; then
  "$tool" -r "$SR_BACKUP_REPOSITORY" -p "$RUSTIC_PASSWORD_FILE" backup "$data" "$meta" --tag sideroom-objects
else
  "$tool" -r "$SR_BACKUP_REPOSITORY" backup "$data" "$meta" --tag sideroom-objects
fi
# The marker Admin > System reads: its time is the last object snapshot.
dc exec -T -u postgres postgres sh -c 'date -u +%s >/var/backups/sideroom/snapshot.ok' ||
  log "warning: the snapshot is taken, but snapshot.ok could not be written"
log "object snapshot complete"
