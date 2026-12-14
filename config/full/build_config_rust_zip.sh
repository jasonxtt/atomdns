#!/usr/bin/env bash
# Builds config_rust.zip, the fresh-install package of atomdns: everything in config_rust/ plus the
# WebUI unpacked from a release's atomdns-webui.tar.gz into ui/main/ (served at /). When the
# archive bundles the optional glass UI under bundled-ui/lg/, it is split out into ui/lg/ (served
# at /lg/) and bundled-ui/ is removed from ui/main/. Neither UI is kept in config_rust/ itself;
# both come from the atomdns release of the same version.
#   ./build_config_rust_zip.sh <atomdns-webui.tar.gz> [output.zip]
# The default output is config_rust.zip next to this script.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SOURCE_DIR="${ROOT_DIR}/config_rust"
WEBUI="${1:?usage: build_config_rust_zip.sh <atomdns-webui.tar.gz> [output.zip]}"
OUTPUT_ZIP="${2:-${ROOT_DIR}/config_rust.zip}"
OUTPUT_ZIP="$(cd "$(dirname "${OUTPUT_ZIP}")" && pwd)/$(basename "${OUTPUT_ZIP}")"

if [[ -e "${SOURCE_DIR}/ui/main" ]]; then
  echo "config_rust/ui/main must not exist (the WebUI comes from atomdns-webui.tar.gz)" >&2
  exit 1
fi
if [[ -e "${SOURCE_DIR}/ui/lg" ]]; then
  echo "config_rust/ui/lg must not exist (the glass WebUI comes from atomdns-webui.tar.gz)" >&2
  exit 1
fi

# List once: `tar | grep -q` under pipefail fails when grep exits early and tar gets SIGPIPE.
WEBUI_ENTRIES="$(tar -tzf "${WEBUI}")"
for required in index.html ui-manifest.json; do
  if ! grep -qx "${required}" <<<"${WEBUI_ENTRIES}"; then
    echo "${WEBUI} has no top-level ${required}" >&2
    exit 1
  fi
done
UI_VERSION="$(tar -xzOf "${WEBUI}" ui-manifest.json | jq -r '.ui_version')"

stage="$(mktemp -d)"
tmp_zip="$(mktemp "${ROOT_DIR}/.config_rust.XXXXXX.zip")"
trap 'rm -rf "${stage}" "${tmp_zip}"' EXIT
rm -f "${tmp_zip}"

# COPYFILE_DISABLE: no macOS AppleDouble (._*) files.
COPYFILE_DISABLE=1 tar -C "${SOURCE_DIR}" --exclude '.DS_Store' -cf - . | tar -C "${stage}" -xf -
mkdir -p "${stage}/ui/main"
tar -xzf "${WEBUI}" -C "${stage}/ui/main"

UI_LG_VERSION=""
if [[ -d "${stage}/ui/main/bundled-ui/lg" ]]; then
  for required in index.html ui-manifest.json; do
    if [[ ! -f "${stage}/ui/main/bundled-ui/lg/${required}" ]]; then
      echo "${WEBUI} bundled-ui/lg is missing ${required}" >&2
      exit 1
    fi
  done
  UI_LG_VERSION="$(jq -r '.ui_version' "${stage}/ui/main/bundled-ui/lg/ui-manifest.json")"
  if [[ "${UI_LG_VERSION}" != "${UI_VERSION}" ]]; then
    echo "${WEBUI} bundled-ui/lg reports ui_version ${UI_LG_VERSION}, not ${UI_VERSION}" >&2
    exit 1
  fi
  mv "${stage}/ui/main/bundled-ui/lg" "${stage}/ui/lg"
  rm -rf "${stage}/ui/main/bundled-ui"
fi

(
  cd "${stage}"
  zip -X -r -q "${tmp_zip}" . -x '.DS_Store' '*/.DS_Store'
)
mv "${tmp_zip}" "${OUTPUT_ZIP}"
trap 'rm -rf "${stage}"' EXIT

if [[ -n "${UI_LG_VERSION}" ]]; then
  echo "built ${OUTPUT_ZIP} (WebUI ${UI_VERSION}, glass UI ui/lg ${UI_LG_VERSION})"
else
  echo "built ${OUTPUT_ZIP} (WebUI ${UI_VERSION})"
fi
echo "sha256: $(shasum -a 256 "${OUTPUT_ZIP}" | awk '{print $1}')"
