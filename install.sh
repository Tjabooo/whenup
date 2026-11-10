#!/bin/sh
# Build whenup and install it as ~/.local/bin/whenup (replacing an old link to the Python script),
# then point the systemd timer at it. Re-run after `git pull` to update.
#   WHENUP_BINARY=/path/to/whenup ./install.sh   install a binary built elsewhere
set -eu
here=$(cd "$(dirname "$0")" && pwd)
if [ -n "${WHENUP_BINARY:-}" ]; then
  built=$WHENUP_BINARY
else
  command -v cargo >/dev/null || { echo "cargo not found: install Rust (Arch: pacman -S rust) or pass WHENUP_BINARY=" >&2; exit 1; }
  nice -n 19 cargo build --release --locked -j "${WHENUP_JOBS:-4}" --manifest-path "$here/Cargo.toml"
  built="$here/target/release/whenup"
fi
"$built" --version >/dev/null
dest="$HOME/.local/share/whenup/bin"
mkdir -p "$dest" "$HOME/.local/bin"
install -m 755 "$built" "$dest/.whenup.new"
mv -f "$dest/.whenup.new" "$dest/whenup"
ln -sfn "$dest/whenup" "$HOME/.local/bin/whenup"
if [ -e "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/whenup.timer" ]; then
  "$dest/whenup" install-timer >/dev/null   # rewrites ExecStart to the binary
fi
echo "installed $HOME/.local/bin/whenup -> $dest/whenup ($("$dest/whenup" --version))"
