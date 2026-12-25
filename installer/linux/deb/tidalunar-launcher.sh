#!/bin/sh
set -eu

USER_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/tidalunar"
SYS_DIR="/usr/lib/tidalunar"
# Lock in the per-user runtime dir, falling back to the (user-owned) data dir,
# never world-writable /tmp.
LOCK="${XDG_RUNTIME_DIR:-$USER_DIR}/tidalunar-launcher.lock"

# Once the app has run on this account its install is kept, since in-app updates move it past
# the package. Until then a package bringing another payload (size and date) replaces it.
# The app writes its mark under ~/.local/share, whatever XDG_DATA_HOME says.
installed() {
    [ -x "$USER_DIR/tidalunar" ] || return 1
    [ ! -e "${HOME:-}/.local/share/tidalunar/.update-mark.json" ] || return 0
    payload=$(stat -c '%s %Y' "$SYS_DIR/payload.tar.zst") || return 0
    [ "$(cat "$USER_DIR/.launcher-payload" 2>/dev/null)" = "$payload" ]
}

# 1. Payload extraction, race-free via flock.
if ! installed; then
    mkdir -p "$USER_DIR"
    (
        flock -x 9
        if ! installed; then
            # The binary takes its name only once the whole tree is on disk. A launch cut
            # anywhere, power loss included, extracts again.
            # Explicit --zstd (don't rely on tar autodetection).
            if ! rm -f "$USER_DIR/tidalunar" \
                || ! stat -c '%s %Y' "$SYS_DIR/payload.tar.zst" >"$USER_DIR/.launcher-payload" \
                || ! tar --zstd --no-same-owner --no-overwrite-dir --no-same-permissions \
                    --transform='s,^\./tidalunar$,./tidalunar.part,' \
                    -xf "$SYS_DIR/payload.tar.zst" -C "$USER_DIR" \
                || ! sync -f "$USER_DIR" \
                || ! mv -f "$USER_DIR/tidalunar.part" "$USER_DIR/tidalunar"; then
                printf '%s\n' "tidalunar: payload extraction failed" >&2
                rm -f "$USER_DIR/tidalunar.part"
                exit 1
            fi
        fi
    ) 9>"$LOCK"
fi

# 2. Sandbox helper protocol-version compat check.
USER_PROTO_FILE="$USER_DIR/SANDBOX_PROTOCOL_REQUIRED"
SYS_PROTO_FILE="$SYS_DIR/SANDBOX_PROTOCOL_VERSION"
USER_PROTO=0
SYS_PROTO=0
if [ -f "$USER_PROTO_FILE" ]; then
    USER_PROTO=$(tr -cd '0-9' < "$USER_PROTO_FILE" 2>/dev/null | head -c 10)
fi
if [ -f "$SYS_PROTO_FILE" ]; then
    SYS_PROTO=$(tr -cd '0-9' < "$SYS_PROTO_FILE" 2>/dev/null | head -c 10)
fi
USER_PROTO=${USER_PROTO:-0}
SYS_PROTO=${SYS_PROTO:-0}

if [ "$USER_PROTO" -gt "$SYS_PROTO" ]; then
    MSG="TidaLunar's bundled sandbox helper is older than the in-app version expects.
Run 'sudo apt upgrade tidalunar' (or download a newer .deb from
{RELEASES_URL}) and try again."
    if hash notify-send 2>/dev/null && [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ]; then
        notify-send -i tidalunar "TidaLunar update needed" "$MSG"
    fi
    printf '%s\n' "$MSG" >&2
    exit 1
fi

# 3. Tell CEF to look for chrome-sandbox at the system path, not in user home.
export CHROME_DEVEL_SANDBOX="/opt/tidalunar/bin/cef/chrome-sandbox"

# 4. Hand off to the actual binary in user home.
exec "$USER_DIR/tidalunar" "$@"
