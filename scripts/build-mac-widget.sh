#!/usr/bin/env bash
# Build the macOS desktop widget (mac-widget/) and put it into a built
# Token Counter.app.
#
# The widget is a WidgetKit extension plus a small bridge library the app
# loads to ask for redraws. Neither is part of `tauri build`, so a plain build
# has no widget and works as before; run this after it:
#
#   APPLE_SIGNING_IDENTITY="Apple Development" pnpm tauri build --bundles app
#   APPLE_SIGNING_IDENTITY="Apple Development" scripts/build-mac-widget.sh
#
#   scripts/build-mac-widget.sh [embed] [App.app]   # build, embed, sign
#   scripts/build-mac-widget.sh dmg [App.app]       # the same, then a .dmg next to it
#                                                   # (not notarized: for your own Macs)
#   scripts/build-mac-widget.sh preview [out-dir] [snapshot.json] [range]
#                                                   # draw the layouts into PNGs
#
# The app defaults to src-tauri/target/release/bundle/macos/Token Counter.app.
# Everything is signed with $APPLE_SIGNING_IDENTITY, the identity the app was
# built with (ad hoc without it: fine for trying it out, but macOS treats
# each ad-hoc build as a new app). Needs Xcode 26+ and XcodeGen.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="$ROOT/mac-widget"
BUILD="$SRC/build"
ARCH="${TC_WIDGET_ARCH:-$(uname -m)}"
MIN_OS="26.0"
APPEX="TokenCounterWidget.appex"
DYLIB="libTokenCounterWidgetBridge.dylib"
DEFAULT_APP="$ROOT/src-tauri/target/release/bundle/macos/Token Counter.app"

die() { echo "build-mac-widget: $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "$1 not found${2:+ ($2)}"; }

plist() { /usr/libexec/PlistBuddy -c "Print :$2" "$1"; }

build_preview() {
  need swiftc "install Xcode"
  mkdir -p "$BUILD"
  swiftc -O -swift-version 6 -target "$ARCH-apple-macos$MIN_OS" -parse-as-library \
    -o "$BUILD/widget-preview" \
    "$SRC/Sources/MacWidgetView.swift" "$ROOT"/ios-app/Sources/Shared/*.swift "$SRC/Preview/Preview.swift"
  "$BUILD/widget-preview" "${1:-$BUILD/preview}" "${2:-}" "${3:-today}"
}

# Builds the unsigned extension and the bridge library into $BUILD.
build_parts() { # build_parts <version> <build number>
  need xcodegen "brew install xcodegen"
  need xcodebuild "install Xcode"
  mkdir -p "$BUILD"
  (cd "$SRC" && xcodegen generate --quiet)
  xcodebuild -project "$SRC/TokenCounterWidget.xcodeproj" -scheme TokenCounterWidget \
    -configuration Release -derivedDataPath "$BUILD/dd" \
    CODE_SIGNING_ALLOWED=NO ARCHS="$ARCH" ONLY_ACTIVE_ARCH=NO \
    MARKETING_VERSION="$1" CURRENT_PROJECT_VERSION="$2" \
    -quiet build
  [[ -d "$BUILD/dd/Build/Products/Release/$APPEX" ]] || die "xcodebuild produced no $APPEX"
  swiftc -O -swift-version 6 -target "$ARCH-apple-macos$MIN_OS" \
    -emit-library -module-name TokenCounterWidgetBridge \
    -Xlinker -install_name -Xlinker "@rpath/$DYLIB" \
    -o "$BUILD/$DYLIB" "$SRC/Bridge/WidgetBridge.swift"
}

embed() { # embed <App.app>
  local app="$1" info="$1/Contents/Info.plist"
  [[ -f "$info" ]] || die "no app at \"$app\" (build it first: pnpm tauri build --bundles app)"
  local id version number
  id="$(plist "$info" CFBundleIdentifier)"
  version="$(plist "$info" CFBundleShortVersionString)"
  number="$(plist "$info" CFBundleVersion 2>/dev/null || echo 1)"

  build_parts "$version" "$number"

  # The extension's id must sit under the app's, or the system ignores it.
  local widget_id
  widget_id="$(plist "$BUILD/dd/Build/Products/Release/$APPEX/Contents/Info.plist" CFBundleIdentifier)"
  [[ "$widget_id" == "$id".* ]] || die "widget id $widget_id is not under the app's id $id"

  mkdir -p "$app/Contents/PlugIns" "$app/Contents/Frameworks"
  rm -rf "$app/Contents/PlugIns/$APPEX"
  ditto "$BUILD/dd/Build/Products/Release/$APPEX" "$app/Contents/PlugIns/$APPEX"
  cp -f "$BUILD/$DYLIB" "$app/Contents/Frameworks/$DYLIB"

  # Inside out: library, extension (with its sandbox), then the app again,
  # whose seal covers both. The app keeps the entitlements it had.
  local identity="${APPLE_SIGNING_IDENTITY:--}" runtime=(--options runtime)
  if [[ "$identity" == "-" ]]; then
    # Never turn an app signed with a certificate into an ad-hoc one: macOS
    # would treat it as a new app and ask for its permissions again.
    local team
    team="$(codesign -dv "$app" 2>&1 | sed -n 's/^TeamIdentifier=//p')"
    [[ -z "$team" || "$team" == "not set" ]] ||
      die "this app is signed with a certificate; set APPLE_SIGNING_IDENTITY to the identity it was built with"
    echo "build-mac-widget: APPLE_SIGNING_IDENTITY is not set, signing ad hoc" >&2
    # The hardened runtime refuses to load an ad-hoc library.
    runtime=()
  fi
  local ent="$BUILD/app.entitlements" app_ent=()
  codesign -d --entitlements - --xml "$app" 2>/dev/null >"$ent" || true
  [[ -s "$ent" ]] && app_ent=(--entitlements "$ent")

  codesign --force --sign "$identity" ${runtime[@]+"${runtime[@]}"} "$app/Contents/Frameworks/$DYLIB"
  codesign --force --sign "$identity" ${runtime[@]+"${runtime[@]}"} \
    --entitlements "$SRC/Widget.entitlements" "$app/Contents/PlugIns/$APPEX"
  codesign --force --sign "$identity" ${runtime[@]+"${runtime[@]}"} \
    ${app_ent[@]+"${app_ent[@]}"} "$app"
  codesign --verify --deep --strict "$app"
  echo "Widget embedded in $app"
}

make_dmg() { # make_dmg <App.app>
  local app="$1" stage dmg
  local name version
  name="$(basename "$app" .app)"
  version="$(plist "$app/Contents/Info.plist" CFBundleShortVersionString)"
  dmg="$(dirname "$app")/${name}_${version}_${ARCH/arm64/aarch64}.dmg"
  stage="$(mktemp -d)"
  ditto "$app" "$stage/$name.app"
  ln -s /Applications "$stage/Applications"
  local ok=0
  hdiutil create -quiet -ov -fs HFS+ -format UDZO -volname "$name" -srcfolder "$stage" "$dmg" || ok=$?
  rm -r "$stage"
  [[ "$ok" == 0 ]] || die "hdiutil could not make $dmg"
  echo "$dmg"
}

case "${1:-embed}" in
  preview) shift; build_preview "$@" ;;
  dmg) app="${2:-$DEFAULT_APP}"; app="${app%/}"; embed "$app"; make_dmg "$app" ;;
  embed) app="${2:-$DEFAULT_APP}"; embed "${app%/}" ;;
  -h|--help|help) sed -n '2,21p' "$0" | sed 's/^# \{0,1\}//' ;;
  *.app|*.app/) embed "${1%/}" ;;
  *) die "unknown command \"$1\" (embed, dmg, preview)" ;;
esac
