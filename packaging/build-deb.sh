#!/bin/sh
# Assemble zero-cellular_<ver>-<rev>_arm64.deb per CardputerZero App Dev Spec:
#   https://cardputer.cc/#/documents/cp0-dev
#
# Pure-Rust native framebuffer app (no SDL2 dependency).
# Installs:
#   * /usr/bin/zero-cellular                          (unprivileged native /dev/fb0 UI)
#   * /usr/bin/zero-celld                             (QDC507 4G voice/SMS/data daemon)
#   * /usr/lib/systemd/system/zero-celld.service      (background service)
#   * /usr/lib/udev/rules.d/99-zero-cellular.rules    (/dev/cell-at symlink)
#   * /etc/sudoers.d/zero-cellular                    (pi systemctl start/stop zero-celld)
#   * /etc/wireplumber/wireplumber.conf.d/51-ignore-qdc507-uac.conf
#   * /usr/share/APPLaunch/applications/zero-cellular.desktop
#   * /usr/share/APPLaunch/share/images/zero-cellular{,_100,_80}.png
#   * /var/lib/zero-cellular/voice-runtime/           (QDC507 MaVo kernel modules + bridge)
#   * /usr/share/doc/zero-cellular/                   (LICENSE, COPYING-GPL-2.0, README.md)

set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
VERSION=${VERSION:-1.0.0}
REVISION=${REVISION:-1}
UI_BIN=${UI_BIN:-$ROOT/target/aarch64-unknown-linux-gnu/release/zero-cellular}
DAEMON_BIN=${DAEMON_BIN:-$ROOT/target/aarch64-unknown-linux-gnu/release/zero-celld}
VOICE_DIR=${VOICE_DIR:-$ROOT/assets/voice-runtime}
OUTDIR=${OUTDIR:-$ROOT/dist}
STAGE=${STAGE:-/tmp/zero-cellular-deb-stage}

for f in "$UI_BIN" "$DAEMON_BIN" "$ROOT/assets/images/zero-cellular.png" \
         "$VOICE_DIR/qdc507_aprv3.ko" \
         "$VOICE_DIR/qdc507_voice.ko" \
         "$VOICE_DIR/mavo-pcm-bridge.armv7"; do
    [ -e "$f" ] || { echo "missing required input: $f" >&2; exit 1; }
done

rm -rf "$STAGE"
mkdir -p \
    "$STAGE/DEBIAN" \
    "$STAGE/usr/bin" \
    "$STAGE/usr/lib/systemd/system" \
    "$STAGE/usr/lib/udev/rules.d" \
    "$STAGE/etc/sudoers.d" \
    "$STAGE/etc/wireplumber/wireplumber.conf.d" \
    "$STAGE/usr/share/APPLaunch/applications" \
    "$STAGE/usr/share/APPLaunch/share/images" \
    "$STAGE/usr/share/doc/zero-cellular" \
    "$STAGE/var/lib/zero-cellular/voice-runtime"

cp "$UI_BIN" "$STAGE/usr/bin/zero-cellular"
cp "$DAEMON_BIN" "$STAGE/usr/bin/zero-celld"

cp "$ROOT/packaging/zero-cellular.desktop" "$STAGE/usr/share/APPLaunch/applications/"
cp "$ROOT/assets/images/zero-cellular.png" "$STAGE/usr/share/APPLaunch/share/images/"
[ -f "$ROOT/assets/images/zero-cellular_100.png" ] && cp "$ROOT/assets/images/zero-cellular_100.png" "$STAGE/usr/share/APPLaunch/share/images/"
[ -f "$ROOT/assets/images/zero-cellular_80.png" ] && cp "$ROOT/assets/images/zero-cellular_80.png" "$STAGE/usr/share/APPLaunch/share/images/"

cp "$ROOT/packaging/zero-celld.service" "$STAGE/usr/lib/systemd/system/"
cp "$ROOT/packaging/99-zero-cellular.rules" "$STAGE/usr/lib/udev/rules.d/"
cp "$ROOT/packaging/zero-cellular.sudoers" "$STAGE/etc/sudoers.d/zero-cellular"
cp "$ROOT/packaging/51-ignore-qdc507-uac.conf" "$STAGE/etc/wireplumber/wireplumber.conf.d/"

cp "$VOICE_DIR/qdc507_aprv3.ko" "$STAGE/var/lib/zero-cellular/voice-runtime/"
cp "$VOICE_DIR/qdc507_voice.ko" "$STAGE/var/lib/zero-cellular/voice-runtime/"
cp "$VOICE_DIR/mavo-pcm-bridge.armv7" "$STAGE/var/lib/zero-cellular/voice-runtime/"
[ -f "$ROOT/assets/voice-runtime/manifest.json" ] && cp "$ROOT/assets/voice-runtime/manifest.json" "$STAGE/var/lib/zero-cellular/voice-runtime/"

cp "$ROOT/assets/voice-runtime/COPYING-GPL-2.0" "$STAGE/usr/share/doc/zero-cellular/"
cp "$ROOT/assets/voice-runtime/MODULE-REPORT.md" "$STAGE/usr/share/doc/zero-cellular/"
[ -f "$ROOT/README.md" ] && cp "$ROOT/README.md" "$STAGE/usr/share/doc/zero-cellular/"

cat > "$STAGE/DEBIAN/control" <<EOF
Package: zero-cellular
Version: ${VERSION}-${REVISION}
Section: comm
Priority: optional
Architecture: arm64
Depends: libc6, fonts-dejavu-core
Recommends: libfreetype6, fonts-noto-cjk, network-manager, pipewire-bin, adb
Maintainer: hexbyte42-bot <hexbyte42-bot@users.noreply.github.com>
Description: Standalone 4G LTE Phone, SMS, and Mobile Data app for CardputerZero
 Native framebuffer CardputerZero application for QDC507 4G LTE cellular
 modules. Supports VoLTE voice calls with software RateBridge resampling and
 live volume/mic gain controls, CJK-capable multi-part SMS messaging, live
 LTE signal/band telemetry, usb0 mobile data control, and an AT/setup debug
 console.
EOF

cat > "$STAGE/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
mkdir -p /var/lib/zero-cellular/voice-runtime

if [ -f /etc/systemd/system/zero-celld.service ]; then
    rm -f /etc/systemd/system/zero-celld.service
fi

chmod 440 /etc/sudoers.d/zero-cellular || true
chmod 755 /var/lib/zero-cellular/voice-runtime/mavo-pcm-bridge.armv7 || true
systemctl daemon-reload || true
systemctl enable zero-celld.service || true
systemctl restart zero-celld.service || true
udevadm control --reload-rules || true
udevadm trigger --subsystem-match=tty || true

# Reload WirePlumber for user pi so 51-ignore-qdc507-uac.conf immediately
# releases the QDC507 modem UAC audio interface.
if [ -S /run/user/1000/bus ]; then
    su -s /bin/sh pi -c 'XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus systemctl --user restart wireplumber' 2>/dev/null || true
fi
EOF
chmod 755 "$STAGE/DEBIAN/postinst"

cat > "$STAGE/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
    systemctl stop zero-celld.service 2>/dev/null || true
    systemctl disable zero-celld.service 2>/dev/null || true
fi
EOF
chmod 755 "$STAGE/DEBIAN/prerm"

chmod -R a+rX "$STAGE"
find "$STAGE" -type d -exec chmod 755 {} +
chmod 755 "$STAGE/usr/bin/zero-cellular" "$STAGE/usr/bin/zero-celld" \
          "$STAGE/var/lib/zero-cellular/voice-runtime/mavo-pcm-bridge.armv7" \
          "$STAGE/DEBIAN/postinst" "$STAGE/DEBIAN/prerm"
chmod 440 "$STAGE/etc/sudoers.d/zero-cellular"

mkdir -p "$OUTDIR"
DEB="$OUTDIR/zero-cellular_${VERSION}-${REVISION}_arm64.deb"
dpkg-deb --build --root-owner-group "$STAGE" "$DEB"
echo "Built: $DEB"
dpkg-deb -I "$DEB"
dpkg-deb -c "$DEB"
