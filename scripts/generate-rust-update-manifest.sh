#!/usr/bin/env bash
# Writes atomdns-update-manifest.json for a release: the sha256 of every
# atomdns-*.tar.gz in the artifact directory (the program and the WebUI, both required), the configuration schema/package ID the
# program requires (read from the Rust source and checked against the release metadata),
# and the configuration package URL + sha256. The asset names must equal the constants of the
# updater (RELEASE_ASSET, WEBUI_ASSET, MANIFEST_ASSET).
#   scripts/generate-rust-update-manifest.sh vX.Y.Z <artifact-dir> [output]
# RUST_RELEASE_METADATA=<file> uses another metadata file (tests).
# The configuration package is config/incremental/config_rust_up.zip (RUST_CONFIG_PACKAGE=<file>
# checks another file). It must match config.sha256 of the metadata and is published as an asset of
# the same release, so the manifest points at .../releases/download/<tag>/config_rust_up.zip.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
METADATA="${RUST_RELEASE_METADATA:-${ROOT_DIR}/scripts/rust-release-metadata.json}"
SOURCE="${ROOT_DIR}/rust/native-host/src/update/mod.rs"
VERSION="${1:?version tag is required (vX.Y.Z)}"
ARTIFACT_DIR="${2:?artifact directory is required}"
RELEASE_ASSET="atomdns-linux-amd64.tar.gz"
CONFIG_ASSET="config_rust_up.zip"
RELEASE_DOWNLOAD="https://github.com/jasonxtt/atomdns/releases/download"
WEBUI_ASSET="atomdns-webui.tar.gz"
MANIFEST_ASSET="atomdns-update-manifest.json"
OUTPUT="${3:-${ARTIFACT_DIR}/${MANIFEST_ASSET}}"

if ! [[ "${VERSION}" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "version must look like vX.Y.Z, got ${VERSION}" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  hash_file() { sha256sum "$1" | awk '{print $1}'; }
else
  hash_file() { shasum -a 256 "$1" | awk '{print $1}'; }
fi

artifacts='{}'
while IFS= read -r file; do
  name="$(basename "${file}")"
  digest="$(hash_file "${file}")"
  artifacts="$(jq --arg name "${name}" --arg digest "${digest}" '. + {($name): {sha256: $digest}}' <<<"${artifacts}")"
done < <(find "${ARTIFACT_DIR}" -maxdepth 1 -type f -name 'atomdns-*.tar.gz' | LC_ALL=C sort)

if [ "$(jq 'length' <<<"${artifacts}")" -eq 0 ]; then
  echo "no atomdns-*.tar.gz found in ${ARTIFACT_DIR}" >&2
  exit 1
fi
for name in "${RELEASE_ASSET}" "${WEBUI_ASSET}"; do
  if [ "$(jq --arg name "${name}" 'has($name)' <<<"${artifacts}")" != "true" ]; then
    echo "${name} is missing from ${ARTIFACT_DIR}" >&2
    exit 1
  fi
done

code_asset="$(sed -n 's/^pub(crate) const RELEASE_ASSET: &str = "\([^"]*\)";.*/\1/p' "${SOURCE}")"
code_manifest_asset="$(sed -n 's/^pub(crate) const MANIFEST_ASSET: &str = "\([^"]*\)";.*/\1/p' "${SOURCE}")"
code_webui_asset="$(sed -n 's/^pub(crate) const WEBUI_ASSET: &str = "\([^"]*\)";.*/\1/p' "${SOURCE}")"
if [ "${code_asset}" != "${RELEASE_ASSET}" ] || [ "${code_manifest_asset}" != "${MANIFEST_ASSET}" ] \
  || [ "${code_webui_asset}" != "${WEBUI_ASSET}" ]; then
  echo "asset names do not match ${SOURCE}" >&2
  exit 1
fi

code_schema="$(sed -n 's/^pub(crate) const REQUIRED_CONFIG_SCHEMA: u32 = \([0-9][0-9]*\);.*/\1/p' "${SOURCE}")"
code_package_id="$(sed -n 's/^pub(crate) const REQUIRED_CONFIG_PACKAGE_ID: &str = "\([^"]*\)";.*/\1/p' "${SOURCE}")"
metadata_schema="$(jq -r '.required_config_schema' "${METADATA}")"
metadata_package_id="$(jq -r '.config_package_id' "${METADATA}")"
if [ -z "${code_schema}" ] || [ -z "${code_package_id}" ] \
  || [ "${metadata_schema}" != "${code_schema}" ] || [ "${metadata_package_id}" != "${code_package_id}" ]; then
  echo "release metadata does not match ${SOURCE}" >&2
  exit 1
fi

config_sha="$(jq -r '.config.sha256 // empty' "${METADATA}")"
config_url=""
if [ -n "${config_sha}" ]; then
  config_tmp="${RUST_CONFIG_PACKAGE:-${ROOT_DIR}/config/incremental/${CONFIG_ASSET}}"
  config_url="${RELEASE_DOWNLOAD}/${VERSION}/${CONFIG_ASSET}"
  if [ ! -f "${config_tmp}" ]; then
    echo "configuration package ${config_tmp} is missing" >&2
    exit 1
  fi
  if [ "$(hash_file "${config_tmp}")" != "${config_sha}" ]; then
    echo "config package hash does not match release metadata" >&2
    exit 1
  fi
  if [ "$(unzip -p "${config_tmp}" manifest.json | jq -r '.config_schema')" != "${metadata_schema}" ] || \
     [ "$(unzip -p "${config_tmp}" manifest.json | jq -r '.package_id')" != "${metadata_package_id}" ] || \
     [ "$(unzip -p "${config_tmp}" manifest.json | jq -r '.channel')" != "rust" ]; then
    echo "config package manifest does not match release metadata" >&2
    exit 1
  fi
fi

jq \
  --arg version "${VERSION}" \
  --arg config_url "${config_url}" \
  --arg config_sha "${config_sha}" \
  --argjson artifacts "${artifacts}" \
  'if $config_url == "" then del(.config) else .config = {url: $config_url, sha256: $config_sha} end
   | . + {version: $version, artifacts: $artifacts}' \
  "${METADATA}" >"${OUTPUT}"

echo "generated ${OUTPUT}"
