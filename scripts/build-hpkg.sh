#!/usr/bin/env bash
# Copyright 2026, RenkuOS Contributors.
# SPDX-License-Identifier: MIT
#
# Build a standalone RenkuOS/Haiku .hpkg package for RenkuCalendar & RenkuTasks
# (including Deskbar entries for both Calendar & Tasks and the SpotLight plugin).

set -euo pipefail
umask 022

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="${VERSION:-0.1.0}"
if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(~[A-Za-z0-9.+]+)?$ ]]; then
  echo "Error: invalid VERSION '$VERSION'" >&2
  exit 1
fi

HAIKU_BUILD="${HAIKU_BUILD:-$ROOT_DIR/../haiku-nvmm/generated.x86_64}"
TOOLS_DIR="$HAIKU_BUILD/objects/linux/x86_64/release/tools"
CAL_BINARY="${CAL_BINARY:-$ROOT_DIR/target/x86_64-unknown-haiku/release/renku-calendar}"
TASKS_BINARY="${TASKS_BINARY:-$ROOT_DIR/target/x86_64-unknown-haiku/release/renku-tasks}"
SPOTLIGHT_BINARY="${SPOTLIGHT_BINARY:-$ROOT_DIR/target/x86_64-unknown-haiku/release/renku-calendar-plugin}"
WIDGET_BINARY="${WIDGET_BINARY:-$ROOT_DIR/target/x86_64-unknown-haiku/release/renku-calendar-widget}"
OUT_DIR="${OUT_DIR:-$ROOT_DIR/dist}"
PACKAGE_TOOL="${PACKAGE_TOOL:-}"

if [[ -z "$PACKAGE_TOOL" ]]; then
  if [[ -x "$TOOLS_DIR/package/package" ]]; then
    PACKAGE_TOOL="$TOOLS_DIR/package/package"
  elif command -v package >/dev/null 2>&1; then
    PACKAGE_TOOL="$(command -v package)"
  else
    echo "Error: Haiku 'package' tool not found." >&2
    exit 1
  fi
fi

if [[ -d "$HAIKU_BUILD/objects/linux/lib" ]]; then
  export LD_LIBRARY_PATH="$HAIKU_BUILD/objects/linux/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi

for bin in "$CAL_BINARY" "$TASKS_BINARY" "$SPOTLIGHT_BINARY" "$WIDGET_BINARY"; do
  if [[ ! -f "$bin" || -L "$bin" ]]; then
    echo "Error: required regular binary not found at $bin." >&2
    exit 1
  fi
  if command -v readelf >/dev/null 2>&1; then
    RELOCS="$(readelf -rW "$bin")"
    if grep -Fq "R_X86_64_TPOFF" <<<"$RELOCS"; then
      echo "Error: $bin contains R_X86_64_TPOFF relocations unsupported by Haiku runtime_loader" >&2
      exit 1
    fi
  fi
done

STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

mkdir -p "$STAGE_DIR/apps"
mkdir -p "$STAGE_DIR/bin"
mkdir -p "$STAGE_DIR/add-ons/RenkuSpotLight"
mkdir -p "$STAGE_DIR/add-ons/RenkuShell/ControlCenter"
mkdir -p "$STAGE_DIR/data/licenses"
mkdir -p "$STAGE_DIR/data/deskbar/menu/Applications"
mkdir -p "$STAGE_DIR/data/locale/catalogs/application/x-vnd.RenkuOS-Calendar"
mkdir -p "$OUT_DIR"

cp "$CAL_BINARY" "$STAGE_DIR/apps/Calendar"
chmod 0755 "$STAGE_DIR/apps/Calendar"

cp "$TASKS_BINARY" "$STAGE_DIR/apps/Tasks"
chmod 0755 "$STAGE_DIR/apps/Tasks"

cp "$SPOTLIGHT_BINARY" "$STAGE_DIR/add-ons/RenkuSpotLight/renku-calendar-plugin"
chmod 0755 "$STAGE_DIR/add-ons/RenkuSpotLight/renku-calendar-plugin"

cp "$WIDGET_BINARY" "$STAGE_DIR/add-ons/RenkuShell/ControlCenter/renku-calendar-widget"
chmod 0755 "$STAGE_DIR/add-ons/RenkuShell/ControlCenter/renku-calendar-widget"

RC_TOOL="${RC_TOOL:-$TOOLS_DIR/rc/rc}"; [[ -x "$RC_TOOL" ]] || RC_TOOL="$(command -v rc 2>/dev/null || true)"
XRES_TOOL="${XRES_TOOL:-$TOOLS_DIR/xres}"; [[ -x "$XRES_TOOL" ]] || XRES_TOOL="$(command -v xres 2>/dev/null || true)"
RESATTR_TOOL="${RESATTR_TOOL:-$TOOLS_DIR/resattr/resattr}"; [[ -x "$RESATTR_TOOL" ]] || RESATTR_TOOL="$(command -v resattr 2>/dev/null || true)"
SETTYPE_TOOL="${SETTYPE_TOOL:-$TOOLS_DIR/settype}"; [[ -x "$SETTYPE_TOOL" ]] || SETTYPE_TOOL="$(command -v settype 2>/dev/null || true)"

embed_app() {
  local app_path="$1" rdef="$2" sig="$3"
  if [[ -x "$RC_TOOL" && -x "$XRES_TOOL" && -x "$RESATTR_TOOL" && -x "$SETTYPE_TOOL" ]]; then
    local rsrc_tmp="$STAGE_DIR/$(basename "$app_path").rsrc"
    "$RC_TOOL" -o "$rsrc_tmp" "$rdef"
    "$XRES_TOOL" -o "$app_path" "$rsrc_tmp"
    "$RESATTR_TOOL" -O -o "$app_path" "$rsrc_tmp"
    "$SETTYPE_TOOL" -t application/x-vnd.Be-elfexecutable "$app_path"
    rm -f "$rsrc_tmp"
  else
    python3 "$ROOT_DIR/scripts/embed-rdef.py" --require-bfs-attrs "$app_path" "$rdef"
  fi
  python3 "$ROOT_DIR/scripts/embed-rdef.py" --verify "$app_path" "$sig" "$rdef"
}

embed_app "$STAGE_DIR/apps/Calendar" "$ROOT_DIR/packaging/RenkuCalendar.rdef" "application/x-vnd.RenkuOS-Calendar"
embed_app "$STAGE_DIR/apps/Tasks" "$ROOT_DIR/packaging/RenkuTasks.rdef" "application/x-vnd.RenkuOS-Tasks"

ln -sf "../apps/Calendar" "$STAGE_DIR/bin/renku-calendar"
ln -sf "../apps/Tasks" "$STAGE_DIR/bin/renku-tasks"
ln -sf "../../../../apps/Calendar" "$STAGE_DIR/data/deskbar/menu/Applications/Calendar"
ln -sf "../../../../apps/Tasks" "$STAGE_DIR/data/deskbar/menu/Applications/Tasks"
cp "$ROOT_DIR/LICENSE" "$STAGE_DIR/data/licenses/MIT"
cp "$ROOT_DIR"/data/catalogs/*.catkeys \
  "$STAGE_DIR/data/locale/catalogs/application/x-vnd.RenkuOS-Calendar/"
sed "s/@VERSION@/$VERSION/g" "$ROOT_DIR/packaging/PackageInfo.in" > "$STAGE_DIR/.PackageInfo"

HPKG_PATH="$OUT_DIR/renku_calendar-${VERSION}-1-x86_64.hpkg"
rm -f "$HPKG_PATH"
"$PACKAGE_TOOL" create -C "$STAGE_DIR" "$HPKG_PATH"

PKG_ATTRS="$("$PACKAGE_TOOL" list -a "$HPKG_PATH")"
for req_attr in "<BEOS:ICON" "<BEOS:APP_SIG" "<BEOS:TYPE"; do
  ATTR_COUNT="$(grep -Fc "$req_attr" <<<"$PKG_ATTRS" || true)"
  if [[ "$ATTR_COUNT" -lt 2 ]]; then
    echo "Error: $HPKG_PATH must carry '$req_attr' on BOTH apps/Calendar and apps/Tasks (found $ATTR_COUNT)!" >&2
    exit 1
  fi
done

PKG_PATHS="$("$PACKAGE_TOOL" list -p "$HPKG_PATH")"
for required in \
  "apps/Calendar" \
  "apps/Tasks" \
  "bin/renku-calendar" \
  "bin/renku-tasks" \
  "add-ons/RenkuSpotLight/renku-calendar-plugin" \
  "add-ons/RenkuShell/ControlCenter/renku-calendar-widget" \
  "data/deskbar/menu/Applications/Calendar" \
  "data/deskbar/menu/Applications/Tasks" \
  "data/licenses/MIT" \
  "data/locale/catalogs/application/x-vnd.RenkuOS-Calendar/en.catkeys" \
  "data/locale/catalogs/application/x-vnd.RenkuOS-Calendar/fr.catkeys" \
  "data/locale/catalogs/application/x-vnd.RenkuOS-Calendar/de.catkeys" \
  "data/locale/catalogs/application/x-vnd.RenkuOS-Calendar/es.catkeys" \
  "data/locale/catalogs/application/x-vnd.RenkuOS-Calendar/ja.catkeys"; do
  if ! grep -Fxq "$required" <<<"$PKG_PATHS"; then
    echo "Error: $HPKG_PATH is missing required entry '$required'!" >&2
    exit 1
  fi
done

echo "[OK] Built package: $HPKG_PATH"
