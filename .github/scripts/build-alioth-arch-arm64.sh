#!/usr/bin/env bash
set -euo pipefail

export LC_ALL=C

echo "==> Configuring Arch Linux ARM pacman environment"
sed -i 's/^CheckSpace/#CheckSpace/' /etc/pacman.conf || true
sed -i 's/^#DisableSandbox/DisableSandbox/' /etc/pacman.conf || true
grep -qx 'DisableSandbox' /etc/pacman.conf || sed -i '/^\[options\]/a DisableSandbox' /etc/pacman.conf
cat > /etc/pacman.d/mirrorlist <<'EOF'
Server = http://fl.us.mirror.archlinuxarm.org/$arch/$repo
Server = http://va.us.mirror.archlinuxarm.org/$arch/$repo
Server = http://mirror.archlinuxarm.org/$arch/$repo
EOF

rm -rf /etc/pacman.d/gnupg
pacman-key --init
pacman-key --populate archlinuxarm

pacman -Sy --noconfirm --needed archlinuxarm-keyring
pacman -Syu --noconfirm --needed \
  base-devel git curl jq zstd rsync rustup pkgconf binutils file \
  wayland libinput seatd mesa libxkbcommon systemd-libs libdrm \
  fontconfig freetype2 harfbuzz glib2 glibc

# Reuse UID 1000 so cached files match GitHub runner UID 1000.
if getent passwd 1000 >/dev/null 2>&1; then
  BUILD_USER="$(getent passwd 1000 | cut -d: -f1)"
else
  BUILD_USER="builder"
  useradd -m -u 1000 -G wheel "$BUILD_USER"
fi
BUILD_HOME="$(getent passwd "$BUILD_USER" | cut -d: -f6)"

git config --system --add safe.directory '*'
chown -R 1000:1000 /src /cache /work /out

RUST_CHANNEL="$(sed -n 's/^channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' /src/rust-toolchain.toml | head -n1)"
[[ -n "$RUST_CHANNEL" ]] || {
  echo "Failed to parse Rust channel from /src/rust-toolchain.toml" >&2
  exit 1
}
echo "==> Rust toolchain channel: $RUST_CHANNEL (profile: ${RUST_PROFILE:-development})"

run_as_builder() {
  su -s /bin/bash "$BUILD_USER" -c "$1"
}

run_as_builder "
set -euo pipefail
export HOME='$BUILD_HOME'
export RUSTUP_HOME=/cache/rustup
export CARGO_HOME=/cache/cargo
export PUB_CACHE=/cache/pub
export PATH=\"/cache/cargo/bin:\$PATH\"

rustup toolchain install '$RUST_CHANNEL' --profile minimal --no-self-update
rustup default '$RUST_CHANNEL'
rustc --version
cargo --version
"

echo "==> Extracting official 0.6.14 base payload and plugin build kit"
rm -rf /work/payload /work/kit-stage /work/flutter-release /work/pkgbuild
mkdir -p /work/payload /work/kit-stage /work/flutter-release

bsdtar --exclude='.PKGINFO' --exclude='.MTREE' --exclude='.BUILDINFO' --exclude='.INSTALL' \
  -xpf /pkgs/denial.pkg.tar.zst -C /work/payload
bsdtar --exclude='.PKGINFO' --exclude='.MTREE' --exclude='.BUILDINFO' \
  -xpf /pkgs/plugin-manager.pkg.tar.zst -C /work/kit-stage \
  usr/lib/denial/dart-sdk usr/lib/denial/plugin-build-kit
bsdtar --exclude='.PKGINFO' --exclude='.MTREE' --exclude='.BUILDINFO' \
  -xpf /pkgs/flutter-engine.pkg.tar.zst -C /work/kit-stage \
  usr/lib/denial/flutter/lib/libflutter_engine.so usr/lib/denial/flutter/data/icudtl.dat

KIT_ROOT="/work/kit-stage/usr/lib/denial/plugin-build-kit"
ln -sfn /work/kit-stage/usr/lib/denial/dart-sdk "$KIT_ROOT/flutter/bin/cache/dart-sdk"
ln -sfn /work/kit-stage/usr/lib/denial/dart-sdk \
  "$KIT_ROOT/engine/out/denial_linux_arm64_release/dart-sdk"
mkdir -p "$KIT_ROOT/engine/out/denial_linux_arm64_release/gen/dart-pkg"
ln -sfn "$KIT_ROOT/flutter/bin/cache/pkg/sky_engine" \
  "$KIT_ROOT/engine/out/denial_linux_arm64_release/gen/dart-pkg/sky_engine"
ln -sfn /work/kit-stage/usr/lib/denial/flutter/lib/libflutter_engine.so \
  "$KIT_ROOT/engine/out/denial_linux_arm64_release/libflutter_engine.so"

chown -R 1000:1000 /work

JOBS="$(nproc)"
if (( JOBS > 8 )); then
  JOBS=8
fi

echo "==> Building Rust binaries (deniald, denialctl, denial-portal) with jobs=$JOBS"
run_as_builder "
set -euo pipefail
export HOME='$BUILD_HOME'
export RUSTUP_HOME=/cache/rustup
export CARGO_HOME=/cache/cargo
export CARGO_TARGET_DIR=/cache/rust-target
export PATH=\"/cache/cargo/bin:\$PATH\"
export DENIAL_BUILD_VERSION='0.6.14-alioth.${RUN_NUMBER}'

if [[ '${RUST_PROFILE:-development}' == 'development' ]]; then
  export CARGO_PROFILE_RELEASE_LTO=false
  export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=8
  export CARGO_PROFILE_RELEASE_INCREMENTAL=true
fi

cargo build \
  --manifest-path /src/compositor/Cargo.toml \
  --locked \
  --release \
  --jobs '$JOBS' \
  --features flutter \
  --bin deniald \
  --bin denialctl

cargo build \
  --manifest-path /src/compositor/Cargo.toml \
  --locked \
  --release \
  --jobs '$JOBS' \
  -p denial-portal
"

echo "==> Building Flutter dart_shell AOT bundle (libapp.so + flutter_assets)"
run_as_builder "
set -euo pipefail
export HOME='$BUILD_HOME'
export PUB_CACHE=/cache/pub
FLUTTER='$KIT_ROOT/flutter/bin/flutter'

cd /src/dart_shell
\"\$FLUTTER\" pub get
\"\$FLUTTER\" assemble \
  --suppress-analytics \
  --resource-pool-size='$JOBS' \
  --output=/work/flutter-release \
  -dTargetFile=lib/main.dart \
  -dBuildMode=release \
  -dTargetPlatform=linux-arm64 \
  -dDartObfuscation=false \
  -dTrackWidgetCreation=true \
  -dTreeShakeIcons=true \
  release_bundle_linux-arm64_assets
"

echo "==> Overlaying freshly built artifacts onto base payload"
install -Dm755 /cache/rust-target/release/deniald /work/payload/usr/bin/deniald
install -Dm755 /cache/rust-target/release/denialctl /work/payload/usr/bin/denialctl
install -Dm755 /cache/rust-target/release/denial-portal /work/payload/usr/bin/denial-portal
install -Dm755 /work/flutter-release/lib/libapp.so /work/payload/usr/lib/denial/flutter/lib/libapp.so
rm -rf /work/payload/usr/lib/denial/flutter/data/flutter_assets
cp -a /work/flutter-release/flutter_assets /work/payload/usr/lib/denial/flutter/data/flutter_assets
chmod -R u=rwX,go=rX /work/payload/usr/lib/denial/flutter/data/flutter_assets

echo "==> Verifying ELF architecture and shared libraries before packaging"
readelf -h /work/payload/usr/bin/deniald | grep -E "Machine:\s+AArch64"
readelf -h /work/payload/usr/lib/denial/flutter/lib/libapp.so | grep -E "Machine:\s+AArch64"
ldd /work/payload/usr/bin/deniald
if ldd /work/payload/usr/bin/deniald | grep -q "not found"; then
  echo "ERROR: deniald has missing shared libraries!" >&2
  exit 1
fi
test -f /work/payload/usr/lib/denial/flutter/data/flutter_assets/AssetManifest.bin

echo "==> Packaging Arch Linux ARM .pkg.tar.zst via PKGBUILD"
mkdir -p /work/pkgbuild
cp -a /src/packaging /work/pkgbuild/packaging
chown -R 1000:1000 /work/pkgbuild /work/payload /out

run_as_builder "
set -euo pipefail
export HOME='$BUILD_HOME'
cd /work/pkgbuild/packaging/arch
DENIAL_PACKAGE_PAYLOAD_ROOT=/work/payload \
DENIAL_PACKAGE_VERSION=0.6.14 \
DENIAL_PACKAGE_RELEASE='1.${RUN_NUMBER}' \
PKGEXT='.pkg.tar.zst' \
PKGDEST=/out \
  makepkg -d -f --skippgpcheck --noconfirm
"

echo "==> Verifying output package contents"
PKG_FILE="$(ls -1 /out/denial-0.6.14-1.${RUN_NUMBER}-aarch64.pkg.tar.zst)"
echo "Built package: $PKG_FILE"
PKGINFO="$(tar --zstd -xOf "$PKG_FILE" .PKGINFO)"
PKGFILES="$(tar --zstd -tf "$PKG_FILE")"
grep -E "^(pkgname|pkgver|arch|depend = denial-flutter-engine)" <<< "$PKGINFO"
grep -qx "depend = denial-flutter-engine-abi=3.47.5.denial3" <<< "$PKGINFO"
grep -qx "usr/lib/denial/flutter/data/flutter_assets/AssetManifest.bin" <<< "$PKGFILES"
grep -qx "usr/bin/deniald" <<< "$PKGFILES"
grep -qx "usr/lib/denial/flutter/lib/libapp.so" <<< "$PKGFILES"

(
  cd /out
  sha256sum -- *.pkg.tar.zst > SHA256SUMS
  cat SHA256SUMS
)
