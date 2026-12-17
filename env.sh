# Source before running cargo locally: `source ./env.sh`
if [ -d /opt/homebrew/opt/rustup/bin ]; then
  export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
fi
# Sandboxed sessions cannot write ~/.cargo: use a project-local CARGO_HOME when present.
_ts_root="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" && pwd)"
if [ -d "$_ts_root/.cargo-home" ]; then export CARGO_HOME="$_ts_root/.cargo-home"; fi
unset _ts_root
