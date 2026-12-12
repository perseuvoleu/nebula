#!/usr/bin/env bash
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
env_file=${INFISICAL_ENV_FILE:-$HOME/.config/infisical/infisical.env}

"$here/check-binds.sh" --env-file "$env_file" "$here/docker-compose.yml"
exec docker compose --env-file "$env_file" -f "$here/docker-compose.yml" up -d "$@"
