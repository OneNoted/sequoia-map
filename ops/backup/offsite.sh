#!/usr/bin/env bash
set -euo pipefail

: "${SEQUOIA_COMPOSE_EXEC:?set the remote Compose command}"
: "${RESTIC_REPOSITORY:?set the dedicated map repository}"

if [[ ${1:-} == stream ]]; then
    read -r -a compose <<< "$SEQUOIA_COMPOSE_EXEC"
    exec "${compose[@]}" exec -T postgres-backup sh -s <<'SCRIPT'
set -eu
latest=$(ls -1t /backups/scheduled/sequoia_*.sql.gz | head -n 1)
test -n "$latest"
age=$(( $(date -u +%s) - $(stat -c %Y "$latest") ))
test "$age" -lt "$(( (BACKUP_INTERVAL_HOURS + 1) * 3600 ))"
gzip -dc "$latest"
SCRIPT
fi

restic backup --tag sequoia-map --stdin-filename sequoia.sql --stdin-from-command -- bash "$0" stream
restic forget --tag sequoia-map --keep-daily 7 --keep-weekly 4 --prune
