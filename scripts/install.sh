#!/usr/bin/env bash
# Build the current source and install `tier` to ~/.local/bin (or $PREFIX/bin).
# Safe to re-run for updates: if the login service is installed it is refreshed and restarted,
# so launchd never keeps running an old build. Never touches configuration or archives.
set -euo pipefail
cd "$(dirname "$0")/.."
PREFIX=${PREFIX:-$HOME/.local}
DEST="$PREFIX/bin/tier"

command -v cargo >/dev/null 2>&1 || [ -f ./env.sh ] || { echo "error: Rust (cargo) not found. Install it: brew install rustup && rustup-init" >&2; exit 1; }
[ -f ./env.sh ] && source ./env.sh

echo "==> building release binary"
cargo build --release --locked
NEW=target/release/tier
want=$("$NEW" --version)

mkdir -p "$PREFIX/bin"
# Atomic replace: copy beside the destination, then rename over it (a running daemon keeps its old inode).
cp "$NEW" "$DEST.new.$$"
chmod 0755 "$DEST.new.$$"
mv -f "$DEST.new.$$" "$DEST"

got=$("$DEST" --version)
[ "$got" = "$want" ] || { echo "error: installed binary reports '$got', expected '$want'" >&2; exit 1; }
echo "==> installed $DEST ($got)"

case ":$PATH:" in
  *":$PREFIX/bin:"*) ;;
  *) echo "note: $PREFIX/bin is not on your PATH; add this to ~/.zshrc:  export PATH=\"$PREFIX/bin:\$PATH\"" ;;
esac
first=$(command -v tier || true)
if [ -n "$first" ] && [ "$first" != "$DEST" ]; then
  echo "warning: \`tier\` on PATH resolves to $first, not $DEST"
fi

if [ -f "$HOME/Library/LaunchAgents/dev.tierstore.daemon.plist" ]; then
  echo "==> refreshing the login service to run $DEST"
  "$DEST" service install --exe "$DEST"
fi
echo "==> done. Next: tier setup"
