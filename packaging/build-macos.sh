#!/bin/bash
set -euo pipefail

cd "$(dirname "$0")/.."
export MACOSX_DEPLOYMENT_TARGET=14.0

stage=$(mktemp -d "${TMPDIR:-/tmp}/screentrace-package.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
mkdir -p "$stage/app" "$stage/payload" "$stage/scripts" "$stage/image" dist

cargo +stable packager --release --formats app --out-dir "$stage/app"
mv "$stage/app/ScreenTrace.app" "$stage/payload/"
version=$(/usr/bin/plutil -extract CFBundleShortVersionString raw -o - \
    "$stage/payload/ScreenTrace.app/Contents/Info.plist")

xcrun swiftc -O -target arm64-apple-macosx14.0 packaging/macos/stop-app.swift \
    -o "$stage/scripts/stop-app"
if [[ -n ${MACOS_HELPER_SIGNING_IDENTITY:-} ]]; then
    codesign --force --options runtime --timestamp --sign "$MACOS_HELPER_SIGNING_IDENTITY" \
        "$stage/scripts/stop-app"
fi
install -m 755 packaging/macos/install-hook.sh "$stage/scripts/preinstall"
install -m 755 packaging/macos/install-hook.sh "$stage/scripts/postinstall"

pkgbuild --analyze --root "$stage/payload" "$stage/components.plist"
/usr/bin/plutil -replace 0.BundleIsRelocatable -bool NO "$stage/components.plist"
if [[ $version == 0.0.1 ]]; then
    /usr/bin/plutil -replace 0.BundleIsVersionChecked -bool NO "$stage/components.plist"
    touch "$stage/scripts/version-reset"
fi
package_args=(--root "$stage/payload" --component-plist "$stage/components.plist"
    --scripts "$stage/scripts" --install-location /Applications
    --identifier io.screentrace.desktop.installer --version "$version")
if [[ -n ${MACOS_INSTALLER_SIGNING_IDENTITY:-} ]]; then
    package_args+=(--sign "$MACOS_INSTALLER_SIGNING_IDENTITY")
fi
pkgbuild "${package_args[@]}" "$stage/image/ScreenTrace.pkg"
pkgutil --expand-full "$stage/image/ScreenTrace.pkg" "$stage/verify"
codesign --verify --deep --strict "$stage/verify/Payload/ScreenTrace.app"

hdiutil create -ov -format UDZO -fs HFS+ -volname ScreenTrace \
    -srcfolder "$stage/image" "dist/ScreenTrace_${version}_aarch64.dmg"
