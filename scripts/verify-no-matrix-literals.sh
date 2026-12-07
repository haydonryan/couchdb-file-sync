#!/usr/bin/env bash
set -euo pipefail

# Enforce story #7390's credential hygiene: source, tests, docs, and the
# example config may contain only ${MATRIX_*} placeholders and generic
# example.com values for Matrix homeserver, access token, and room id.

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root"

files=(src tests README.md couchdb-file-sync.yaml.example)
failed=0

report() {
  local description="$1"
  local matches="$2"
  failed=1
  printf 'Matrix credential literal check failed: %s\n%s\n' "$description" "$matches" >&2
}

# Real Matrix access tokens use a server-issued prefix such as syt_/mta_ and a
# long opaque suffix; test fixtures must use a generic value like test-token.
if matches=$(grep -RniE -- '\b(syt|mta)_[A-Za-z0-9_-]{8,}\b' "${files[@]}"); then
  report "real Matrix access-token prefix found" "$matches"
fi

# Homeserver URLs on Matrix-related lines must be generic example hosts (or
# the documented ${MATRIX_HOMESERVER_URL} placeholder).
if matches=$(grep -RniE -- 'https?://[^ ]+' "${files[@]}" \
  | grep -iE -- 'matrix|homeserver' \
  | grep -vE -- 'example\.(com|org)|localhost|127\.0\.0\.1|\$\{MATRIX_HOMESERVER_URL\}'); then
  report "non-generic Matrix homeserver URL found" "$matches"
fi

# Room ids must use a generic example server (or ${MATRIX_ROOM_ID}).
if matches=$(grep -RniE -- '![A-Za-z0-9._/-]+:[A-Za-z0-9.-]+' "${files[@]}" \
  | grep -vE -- 'example\.(com|org)|\$\{MATRIX_ROOM_ID\}'); then
  report "non-generic Matrix room id found" "$matches"
fi

# Quoted access_token assignments must be placeholders or generic test values.
if matches=$(grep -RniE -- "access_token[[:space:]]*[:=][[:space:]]*[\"']" "${files[@]}" \
  | grep -vE -- '\$\{MATRIX_ACCESS_TOKEN\}|test-token|<access-token>'); then
  report "literal Matrix access token found" "$matches"
fi

# Quoted homeserver_url assignments must be placeholders or example hosts.
if matches=$(grep -RniE -- "homeserver_url[[:space:]]*[:=][[:space:]]*[\"']" "${files[@]}" \
  | grep -vE -- '\$\{MATRIX_HOMESERVER_URL\}|example\.(com|org)|localhost'); then
  report "literal Matrix homeserver URL found" "$matches"
fi

# Quoted room_id assignments must be placeholders or example-server room ids.
if matches=$(grep -RniE -- "room_id[[:space:]]*[:=][[:space:]]*[\"']" "${files[@]}" \
  | grep -vE -- '\$\{MATRIX_ROOM_ID\}|example\.(com|org)'); then
  report "literal Matrix room id found" "$matches"
fi

# Matrix username/password assignments must be placeholders, not literals.
if matches=$(grep -RniE -- '(username|password|user_id)[[:space:]]*[:=][[:space:]]*[\"'\'']' "${files[@]}" \
  | grep -iE -- 'matrix|skynet' \
  | grep -vE -- '\$\{MATRIX_[A-Z_]+\}|<[a-z-]+>|example\.(com|org)'); then
  report "literal Matrix username/password found" "$matches"
fi

if [ "$failed" -ne 0 ]; then
  exit 1
fi

printf 'Matrix credential literal check passed: only ${MATRIX_*} placeholders and generic example.com values are present.\n'
