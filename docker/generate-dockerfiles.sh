#!/usr/bin/env bash
#
# Run docker/generate-dockerfiles.sh to generate every flavor of Dockerfile we support from docker/Dockerfile.template.
# Docker Official Images does not support build arguments in Dockerfiles, so we have to generate a separate file for each
# Postgres version we support. Our normal Dockerfile includes Barman cloud which is specific to our deployment approach
# and thus cannot be included in the official images. Antithesis and benchmarker compile from source using Dockerfile.source.
#
# This script downloads the .debs for the specified version from GitHub Releases in order to compute checksums and embed
# them in the Dockerfiles.
#
# To make a change, update the template, rerun the script with the desired version, and commit the generated Dockerfiles.

set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo "Error: PG_SEARCH_VERSION is required"
  echo "Usage: $0 <pg_search_version> [pg_majors]"
  echo "Example: $0 0.25.3              # generate all supported PG majors"
  echo "Example: $0 0.25.3-rc.1 \"18 19\"  # generate PG 18 and 19 (e.g. beta releases)"
  exit 1
fi

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
all_versions=(15 16 17 18 19)
PG_SEARCH_VERSION="${1}"

# Optionally restrict which PG majors to generate (space-separated), e.g. "18 19" for beta releases that
# only ship PG 18 and 19 Docker images. Defaults to all supported majors.
if [[ -n "${2:-}" ]]; then
  read -r -a versions <<<"${2}"
else
  versions=("${all_versions[@]}")
fi

tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT

fetch_checksum() {
  local pg_version="$1"
  local arch="$2"
  local release_asset_name="postgresql-${pg_version}-pg-search_${PG_SEARCH_VERSION}-1PARADEDB-trixie_${arch}.deb"
  local deb="${tmp_dir}/${release_asset_name}"

  echo "Fetching ${release_asset_name}" >&2
  curl -fsSL -o "$deb" "https://github.com/paradedb/paradedb/releases/download/v${PG_SEARCH_VERSION}/${release_asset_name}" || return 1
  sha256sum "$deb" | awk '{ print $1 }'
}

render() {
  local flavor="$1"
  local pg_version="$2"
  local pg_search_deb_amd64_sha256="$3"
  local pg_search_deb_arm64_sha256="$4"
  local output="${script_dir}/Dockerfile.$flavor-$pg_version"
  local pgvector_version=0.8.6-1.pgdg13+1
  local pg_ivm_version=1.15-2.pgdg13+1
  local postgis_version=3.6.4+dfsg-2.pgdg13+1
  if [[ "$pg_version" == 19 ]]; then
    pgvector_version=0.8.7-2.pgdg13+1
    pg_ivm_version=1.17-1.pgdg13+2
    postgis_version=3.7.0+dfsg-1.pgdg13+2
  fi

  awk \
    -v pg_version="$pg_version" \
    -v pg_search_version="$PG_SEARCH_VERSION" \
    -v pg_search_deb_amd64_sha256="$pg_search_deb_amd64_sha256" \
    -v pg_search_deb_arm64_sha256="$pg_search_deb_arm64_sha256" \
    -v pgvector_version="$pgvector_version" \
    -v pg_ivm_version="$pg_ivm_version" \
    -v postgis_version="$postgis_version" \
    -v flavor="$flavor" '
      BEGIN { include = 1 }
      /^# %%BARMAN_BEGIN%%$/ { include = flavor != "official"; next }
      /^# %%OFFICIAL_BEGIN%%$/ { include = flavor == "official"; next }
      /^# %%(BARMAN|OFFICIAL)_END%%$/ { include = 1; next }
      !include { next }
      {
        gsub(/@@PG_VERSION_MAJOR@@/, pg_version)
        gsub(/@@PG_SEARCH_VERSION@@/, pg_search_version)
        gsub(/@@PG_SEARCH_DEB_AMD64_SHA256@@/, pg_search_deb_amd64_sha256)
        gsub(/@@PG_SEARCH_DEB_ARM64_SHA256@@/, pg_search_deb_arm64_sha256)
        gsub(/@@PGVECTOR_VERSION@@/, pgvector_version)
        gsub(/@@PG_IVM_VERSION@@/, pg_ivm_version)
        gsub(/@@POSTGIS_VERSION@@/, postgis_version)
        print
      }
    ' "${script_dir}/Dockerfile.template" >"$output"
}

for pg_version in "${versions[@]}"; do
  pg_search_deb_amd64_sha256="$(fetch_checksum "$pg_version" amd64)"
  pg_search_deb_arm64_sha256="$(fetch_checksum "$pg_version" arm64)"

  render paradedb "$pg_version" "$pg_search_deb_amd64_sha256" "$pg_search_deb_arm64_sha256"
  render official "$pg_version" "$pg_search_deb_amd64_sha256" "$pg_search_deb_arm64_sha256"
done
