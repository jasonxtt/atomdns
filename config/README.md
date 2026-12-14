# config

Configuration packages of atomdns. They are attached to every GitHub Release; nothing here is
downloaded from the repository itself. Up to v0.7.1 this directory lived in a separate repository
(`jasonxtt/file`, `atomdns/config/`).

| Path | Content |
| --- | --- |
| `full/config_rust/` | The full configuration tree, source of both packages. |
| `full/build_config_rust_zip.sh` | `build_config_rust_zip.sh <atomdns-webui.tar.gz> [output.zip]` builds the fresh-install package `config_rust.zip`: the tree plus `ui/main/` (and `ui/lg/`, split from `bundled-ui/lg/`) unpacked from the release's WebUI package. The release workflow runs it; the zip is not committed. |
| `incremental/config_rust_up.zip` | Incremental package that the online update applies when the program requires a newer configuration schema. Committed, because its sha256 is pinned in `scripts/rust-release-metadata.json`. |
| `incremental/build_config_rust_up.sh` | Rebuilds `config_rust_up.zip` from `full/config_rust/`. Run it only for a configuration schema bump. |

Every release carries `config_rust_up.zip` as an asset, and its update manifest points at it:
`https://github.com/jasonxtt/atomdns/releases/download/<tag>/config_rust_up.zip`. The updater checks
only the sha256 in the manifest. See `docs/rust/release.md` for the release steps.
