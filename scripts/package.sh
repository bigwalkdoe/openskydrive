#!/bin/bash
# Builds the release download: a universal OpenEye.app (Apple silicon and Intel) in
# dist/OpenEye.zip, with its SHA-256 beside it.
#
# Signing: $OSD_SIGN_IDENTITY (a Developer ID Application identity for a public release),
# else an ad hoc signature.
# Notarisation: done when $OSD_NOTARY_PROFILE names a notarytool keychain profile (in the
# keychain $OSD_NOTARY_KEYCHAIN, when that is set); it needs a Developer ID signature. Without it the app only opens after the install script, or after
# the person allows it in System Settings.
#
# Usage: scripts/package.sh
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
dist="$root/dist"
app="$root/target/OpenEye.app"
archive="$dist/OpenEye.zip"

targets=(aarch64-apple-darwin x86_64-apple-darwin)
binaries=()
for target in "${targets[@]}"; do
    cargo build --manifest-path "$root/Cargo.toml" --release --locked -p openeye --target "$target"
    binaries+=("$root/target/$target/release/openeye")
done
universal="$root/target/openeye-universal"
lipo -create -output "$universal" "${binaries[@]}"

OSD_SIGN_IDENTITY="${OSD_SIGN_IDENTITY:--}" OSD_BINARY="$universal" "$root/scripts/bundle.sh" release >/dev/null
codesign --verify --strict "$app"

rm -rf "$dist"
mkdir -p "$dist"
# ditto keeps the signature and the bundle's attributes intact inside the archive.
ditto -c -k --keepParent "$app" "$archive"

if [ -n "${OSD_NOTARY_PROFILE:-}" ]; then
    notary=(--keychain-profile "$OSD_NOTARY_PROFILE")
    if [ -n "${OSD_NOTARY_KEYCHAIN:-}" ]; then
        notary+=(--keychain "$OSD_NOTARY_KEYCHAIN")
    fi
    xcrun notarytool submit "$archive" "${notary[@]}" --wait
    xcrun stapler staple "$app"
    # The archive must hold the stapled app.
    rm "$archive"
    ditto -c -k --keepParent "$app" "$archive"
fi

(cd "$dist" && shasum -a 256 OpenEye.zip > OpenEye.zip.sha256)
echo "$archive"
