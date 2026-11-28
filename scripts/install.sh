#!/usr/bin/env bash
# Build the workspace binaries and install the agent as a systemd user service.
# The server and CLI are installed the same way; the system unit in packaging/
# is for a dedicated host (create a screen-spy user, /etc/screen-spy/server.toml).
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
prefix=${PREFIX:-$HOME/.local}
config_dir=${XDG_CONFIG_HOME:-$HOME/.config}

cargo build --release --manifest-path "$root/Cargo.toml"

install -Dm755 "$root/target/release/screen-spy-agent" "$prefix/bin/screen-spy-agent"
install -Dm755 "$root/target/release/screen-spy-server" "$prefix/bin/screen-spy-server"
install -Dm755 "$root/target/release/screen-spy" "$prefix/bin/screen-spy"
install -Dm644 "$root/packaging/screen-spy-agent.service" \
  "$config_dir/systemd/user/screen-spy-agent.service"

if systemctl --user daemon-reload 2>/dev/null; then
  echo "agent unit installed; enable it with:"
  echo "  systemctl --user enable --now screen-spy-agent"
fi

echo
echo "Next:"
echo "  1. $prefix/bin/screen-spy-server --init-config"
echo "  2. copy the token into ~/.config/screen-spy/agent.toml (created by agent --init-config)"
echo "  3. point server_url at the server host and edit capture width/fps if needed"
echo "  4. open http://<server>:8787/?token=<token>"
