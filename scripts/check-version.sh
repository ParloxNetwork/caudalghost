#!/usr/bin/env bash
# Comprueba que todos los sitios que llevan la versión coinciden con la del workspace
# (Cargo.toml → [workspace.package]). Corre en CI: un release a medias se nota antes de
# publicarlo, no semanas después.
#
#   ./scripts/check-version.sh          # comprueba
#
# Al subir de versión: cambia Cargo.toml, los sitios que liste este script y refresca los
# tres Cargo.lock (`cargo metadata --format-version 1 [--manifest-path …] >/dev/null`).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

GUI=crates/caudalghost-gui
primera() { grep -m1 -oP "$1" "$2" || echo "(no encontrada)"; }
# Versión de caudalghost-core en un Cargo.lock.
lock() { awk '/^name = "caudalghost-core"$/ {getline; gsub(/version = |"/, ""); print; exit}' "$1"; }

# Versiones que aparecen en las líneas de instalación del README: tiene que ser una sola.
readme() {
  local v
  v="$(grep -oP 'releases/download/v\K[^/]+|caudalghost(-server)?_\K[0-9.]+(?=-[0-9]+_amd64)' README.md | sort -u | paste -sd' ')" || true
  echo "${v:-(no encontrada)}"
}

VERSION="$(primera '^version = "\K[^"]+' Cargo.toml)"
fail=0
check() {
  if [ "$2" = "$VERSION" ]; then
    echo "OK   $1"
  else
    echo "FAIL $1: dice $2, el workspace es $VERSION"
    fail=1
  fi
}

check "Cargo.lock"                      "$(lock Cargo.lock)"
check "fuzz/Cargo.lock"                 "$(lock fuzz/Cargo.lock)"
check "$GUI/src-tauri/Cargo.lock"       "$(lock $GUI/src-tauri/Cargo.lock)"
check "$GUI/src-tauri/Cargo.toml"       "$(primera '^version = "\K[^"]+' $GUI/src-tauri/Cargo.toml)"
check "$GUI/package.json"               "$(primera '^  "version": "\K[^"]+' $GUI/package.json)"
check "$GUI/package-lock.json"          "$(primera '^  "version": "\K[^"]+' $GUI/package-lock.json)"
check "CHANGELOG.md (primera entrada)"  "$(primera '^## \[\K[^]]+' CHANGELOG.md)"
check "README.md (línea para instalar)" "$(readme)"
check "metainfo (primera novedad)"      "$(primera '<release version="\K[^"]+' dist/metainfo/net.parlox.caudalghost.metainfo.xml)"

exit "$fail"
