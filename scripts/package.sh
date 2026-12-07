#!/usr/bin/env bash
set -euo pipefail

# Builds release `amulator`, bundles runtime dylibs into `lib/` using `@executable_path/../lib`,
# ad-hoc signs with `entitlements.plist`, verifies `otool -L`, and creates a tarball + `.sha256`.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${REPO_ROOT}"

VERSION="$(awk -F'"' '/^version = / { print $2; exit }' Cargo.toml)"
PKG_NAME="amulator-${VERSION}-macos-x86_64"
STAGE_DIR="${REPO_ROOT}/dist/${PKG_NAME}"
BIN_DIR="${STAGE_DIR}/bin"
LIB_DIR="${STAGE_DIR}/lib"
TARBALL="${REPO_ROOT}/dist/${PKG_NAME}.tar.gz"
SHA_FILE="${TARBALL}.sha256"

echo "==> Building release binaries..."
cargo build --release -p amulator-cli -p amulator-manager
codesign --entitlements "${REPO_ROOT}/entitlements.plist" --force -s - "${REPO_ROOT}/target/release/amulator"

rm -rf "${STAGE_DIR}"
mkdir -p "${BIN_DIR}" "${LIB_DIR}"

cp target/release/amulator "${BIN_DIR}/amulator"
chmod 755 "${BIN_DIR}/amulator"

copy_dylib() {
    local src="$1"
    local name
    name="$(basename "${src}")"
    if [[ ! -f "${src}" ]]; then
        echo "ERROR: missing required dylib: ${src}" >&2
        exit 1
    fi
    cp -L "${src}" "${LIB_DIR}/${name}"
    chmod 755 "${LIB_DIR}/${name}"
}

ANGLE_DIR="${ANGLE_LIB_DIR:-${REPO_ROOT}/target/angle-dist}"
VIRGL_DIR="${VIRGLRENDERER_LIB_DIR:-${REPO_ROOT}/target/virglrenderer-dist/lib}"
HOMEBREW_PREFIX="$(brew --prefix 2>/dev/null || echo /usr/local)"

copy_dylib "${ANGLE_DIR}/libEGL.dylib"
copy_dylib "${ANGLE_DIR}/libGLESv2.dylib"
copy_dylib "${VIRGL_DIR}/libvirglrenderer.1.dylib"
if [[ -f "${VIRGL_DIR}/libepoxy.0.dylib" ]]; then
    copy_dylib "${VIRGL_DIR}/libepoxy.0.dylib"
else
    copy_dylib "${HOMEBREW_PREFIX}/opt/libepoxy/lib/libepoxy.0.dylib"
fi
copy_dylib "${HOMEBREW_PREFIX}/opt/libslirp/lib/libslirp.0.dylib"
copy_dylib "${HOMEBREW_PREFIX}/opt/glib/lib/libglib-2.0.0.dylib"
copy_dylib "${HOMEBREW_PREFIX}/opt/gettext/lib/libintl.8.dylib"
copy_dylib "${HOMEBREW_PREFIX}/opt/pcre2/lib/libpcre2-8.0.dylib"
copy_dylib "${HOMEBREW_PREFIX}/opt/zstd/lib/libzstd.1.dylib"

rewrite_deps() {
    local target="$1"
    while IFS= read -r dep; do
        [[ -z "${dep}" ]] && continue
        case "${dep}" in
            /System/*|/usr/lib/*|@executable_path/*|@rpath/*|@loader_path/*) continue ;;
        esac
        local base
        base="$(basename "${dep}")"
        if [[ -f "${LIB_DIR}/${base}" ]]; then
            install_name_tool -change "${dep}" "@executable_path/../lib/${base}" "${target}"
        else
            echo "ERROR: unbundled non-system dependency '${dep}' in ${target}" >&2
            exit 1
        fi
    done < <(otool -L "${target}" | tail -n +2 | awk '{print $1}')
}

echo "==> Rewriting install names to @executable_path/../lib..."
for dylib in "${LIB_DIR}"/*.dylib; do
    base="$(basename "${dylib}")"
    cur_id="$(otool -D "${dylib}" | tail -n 1)"
    if [[ "${cur_id}" != @rpath/* && "${cur_id}" != @executable_path/* ]]; then
        install_name_tool -id "@executable_path/../lib/${base}" "${dylib}"
    fi
    rewrite_deps "${dylib}"
    codesign --force -s - "${dylib}"
done

# Remove build-time absolute rpaths from binary and ensure @executable_path/../lib is present.
while IFS= read -r rpath; do
    [[ -z "${rpath}" ]] && continue
    if [[ "${rpath}" != "@executable_path/../lib" ]]; then
        install_name_tool -delete_rpath "${rpath}" "${BIN_DIR}/amulator"
    fi
done < <(otool -l "${BIN_DIR}/amulator" | awk '/cmd LC_RPATH/{f=1} f && /path /{print $2; f=0}')

if ! otool -l "${BIN_DIR}/amulator" | grep -q "@executable_path/../lib"; then
    install_name_tool -add_rpath "@executable_path/../lib" "${BIN_DIR}/amulator"
fi

rewrite_deps "${BIN_DIR}/amulator"
codesign --entitlements "${REPO_ROOT}/entitlements.plist" --force -s - "${BIN_DIR}/amulator"

echo "==> Verifying otool -L..."
for item in "${BIN_DIR}/amulator" "${LIB_DIR}"/*.dylib; do
    if otool -L "${item}" | tail -n +2 | grep -E "(/usr/local|/opt/homebrew|/Users/|target/)"; then
        echo "ERROR: forbidden absolute path in ${item}" >&2
        exit 1
    fi
done

for doc in README.md LICENSE LICENSE-MIT LICENSE-APACHE THIRD_PARTY.md CHECKSUMS.sha256; do
    if [[ -f "${REPO_ROOT}/${doc}" ]]; then
        cp "${REPO_ROOT}/${doc}" "${STAGE_DIR}/${doc}"
    fi
done

mkdir -p "${REPO_ROOT}/dist"
tar -C "${REPO_ROOT}/dist" -czf "${TARBALL}" "${PKG_NAME}"
(cd "${REPO_ROOT}/dist" && shasum -a 256 "$(basename "${TARBALL}")" > "$(basename "${SHA_FILE}")")

echo "==> Creating Amulator.app and DMG..."
DMG_STAGE="${REPO_ROOT}/dist/dmg-stage"
APP_DIR="${DMG_STAGE}/Amulator.app"
APP_MACOS="${APP_DIR}/Contents/MacOS"
APP_LIB="${APP_DIR}/Contents/lib"
APP_RES="${APP_DIR}/Contents/Resources"
DMG="${REPO_ROOT}/dist/Amulator-${VERSION}-macos-x86_64.dmg"
DMG_SHA="${DMG}.sha256"

rm -rf "${DMG_STAGE}" "${DMG}"
mkdir -p "${APP_MACOS}" "${APP_LIB}" "${APP_RES}"

cp "${BIN_DIR}/amulator" "${APP_MACOS}/amulator"
cp "${LIB_DIR}"/*.dylib "${APP_LIB}/"
cp target/release/amulator-manager "${APP_MACOS}/amulator-manager"
chmod 755 "${APP_MACOS}/amulator" "${APP_MACOS}/amulator-manager"

while IFS= read -r rpath; do
    [[ -z "${rpath}" ]] && continue
    if [[ "${rpath}" != "@executable_path/../lib" ]]; then
        install_name_tool -delete_rpath "${rpath}" "${APP_MACOS}/amulator-manager"
    fi
done < <(otool -l "${APP_MACOS}/amulator-manager" | awk '/cmd LC_RPATH/{f=1} f && /path /{print $2; f=0}')
if ! otool -l "${APP_MACOS}/amulator-manager" | grep -q "@executable_path/../lib"; then
    install_name_tool -add_rpath "@executable_path/../lib" "${APP_MACOS}/amulator-manager"
fi
rewrite_deps "${APP_MACOS}/amulator-manager"

for doc in README.md LICENSE LICENSE-MIT LICENSE-APACHE THIRD_PARTY.md CHECKSUMS.sha256; do
    if [[ -f "${REPO_ROOT}/${doc}" ]]; then
        cp "${REPO_ROOT}/${doc}" "${APP_RES}/${doc}"
    fi
done
if [[ -f "${REPO_ROOT}/assets/icons/AppIcon.icns" ]]; then
    cp "${REPO_ROOT}/assets/icons/AppIcon.icns" "${APP_RES}/AppIcon.icns"
fi

cat > "${APP_DIR}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>amulator-manager</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>dev.amulator.Amulator</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Amulator</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
EOF

codesign --entitlements "${REPO_ROOT}/entitlements.plist" --force -s - "${APP_MACOS}/amulator"
codesign --force -s - "${APP_MACOS}/amulator-manager"
codesign --force -s - "${APP_DIR}"
codesign -d --entitlements :- "${APP_MACOS}/amulator" 2>&1 | grep -q "com.apple.security.hypervisor" || {
    echo "ERROR: com.apple.security.hypervisor entitlement missing on ${APP_MACOS}/amulator" >&2
    exit 1
}

ln -s /Applications "${DMG_STAGE}/Applications"
hdiutil create -volname "Amulator ${VERSION}" -srcfolder "${DMG_STAGE}" -ov -format UDZO "${DMG}"
(cd "${REPO_ROOT}/dist" && shasum -a 256 "$(basename "${DMG}")" > "$(basename "${DMG_SHA}")")

echo "==> Created ${TARBALL} and ${DMG}"
cat "${SHA_FILE}" "${DMG_SHA}"
