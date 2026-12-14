#!/bin/sh
# Assemble zero-cellular_<ver>-<rev>_arm64.deb per CardputerZero App Store policy:
#   https://cardputer.cc/#/documents/cp0-dev
#
# All installed paths strictly follow Debian Policy 10.1 & CardputerZero Store rules:
#   * /usr/bin/zero-cellular                                 (unprivileged native UI)
#   * /usr/bin/zero-cellular-daemon                          (unprivileged User=pi daemon)
#   * /usr/lib/systemd/system/zero-cellular-daemon.service   (User=pi, non-root service)
#   * /usr/lib/udev/rules.d/99-zero-cellular.rules           (declarative only, no RUN)
#   * /usr/share/zero-cellular/51-ignore-qdc507-uac.conf     (installed per-user at runtime)
#   * /usr/share/zero-cellular/voice-runtime.tar.gz          (QDC507 modem firmware payload)
#   * /usr/share/APPLaunch/applications/zero-cellular.desktop
#   * /usr/share/APPLaunch/share/images/zero-cellular{,_100,_80}.png
#   * /usr/share/doc/zero-cellular/                          (COPYING-GPL-2.0, MODULE-REPORT.md, README.md)

set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
VERSION=${VERSION:-1.0.1}
REVISION=${REVISION:-1}
UI_BIN=${UI_BIN:-$ROOT/target/aarch64-unknown-linux-gnu/release/zero-cellular}
DAEMON_BIN=${DAEMON_BIN:-$ROOT/target/aarch64-unknown-linux-gnu/release/zero-cellular-daemon}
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
    "$STAGE/usr/share/zero-cellular" \
    "$STAGE/usr/share/APPLaunch/applications" \
    "$STAGE/usr/share/APPLaunch/share/images" \
    "$STAGE/usr/share/doc/zero-cellular"

cp "$UI_BIN" "$STAGE/usr/bin/zero-cellular"
cp "$DAEMON_BIN" "$STAGE/usr/bin/zero-cellular-daemon"

cp "$ROOT/packaging/zero-cellular.desktop" "$STAGE/usr/share/APPLaunch/applications/"
cp "$ROOT/assets/images/zero-cellular.png" "$STAGE/usr/share/APPLaunch/share/images/"
[ -f "$ROOT/assets/images/zero-cellular_100.png" ] && cp "$ROOT/assets/images/zero-cellular_100.png" "$STAGE/usr/share/APPLaunch/share/images/"
[ -f "$ROOT/assets/images/zero-cellular_80.png" ] && cp "$ROOT/assets/images/zero-cellular_80.png" "$STAGE/usr/share/APPLaunch/share/images/"

cp "$ROOT/packaging/zero-cellular-daemon.service" "$STAGE/usr/lib/systemd/system/"
cp "$ROOT/packaging/70-zero-cellular.rules" "$STAGE/usr/lib/udev/rules.d/"
cp "$ROOT/packaging/51-ignore-qdc507-uac.conf" "$STAGE/usr/share/zero-cellular/"

# Bundle the QDC507 ARMv7 modem-side voice runtime payload as a read-only archive
# under /usr/share/zero-cellular/ (extracted on demand to /var/lib/zero-cellular/voice-runtime/).
tar -czf "$STAGE/usr/share/zero-cellular/voice-runtime.tar.gz" \
    -C "$VOICE_DIR" \
    qdc507_aprv3.ko \
    qdc507_voice.ko \
    mavo-pcm-bridge.armv7 \
    manifest.json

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
# The state dir is normally created by systemd StateDirectory; create it
# here too so a daemon spawned by the UI (same user pi) can write its DB,
# socket, backups and log even before the service has run once.
install -d -o pi -g dialout -m 0755 /var/lib/zero-cellular 2>/dev/null || true
systemctl daemon-reload || true
systemctl enable zero-cellular-daemon.service || true
systemctl restart zero-cellular-daemon.service || true
udevadm control --reload-rules || true
udevadm trigger --subsystem-match=tty --subsystem-match=usb || true
EOF

cat > "$STAGE/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
    systemctl stop zero-cellular-daemon.service 2>/dev/null || true
    systemctl disable zero-cellular-daemon.service 2>/dev/null || true
fi
EOF

chmod -R a+rX "$STAGE"
find "$STAGE" -type d -exec chmod 755 {} +
chmod 755 "$STAGE/usr/bin/zero-cellular" \
          "$STAGE/usr/bin/zero-cellular-daemon" \
          "$STAGE/DEBIAN/postinst" \
          "$STAGE/DEBIAN/prerm"

mkdir -p "$OUTDIR"
DEB="$OUTDIR/zero-cellular_${VERSION}-${REVISION}_arm64.deb"
if command -v dpkg-deb >/dev/null 2>&1; then
    dpkg-deb --build --root-owner-group "$STAGE" "$DEB"
    echo "Built: $DEB"
    dpkg-deb -I "$DEB"
    dpkg-deb -c "$DEB"
else
    python3 "$ROOT/packaging/make-deb.py" "$STAGE" "$DEB"
fi
