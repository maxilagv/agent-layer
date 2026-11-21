#!/bin/sh
# Build and install the CLI without requiring root or altering shell startup files.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cargo_bin=${CARGO:-"$HOME/.cargo/bin/cargo"}
destination=${LAYERAGENT_BIN_DIR:-"$HOME/.local/bin"}
cd "$root"
"$cargo_bin" build --release --locked -p layeragent-cli
mkdir -p "$destination"
install -m755 target/release/layeragent "$destination/.layeragent.new"
mv -f "$destination/.layeragent.new" "$destination/layeragent"
"$destination/layeragent" --version
case ":$PATH:" in
  *":$destination:"*) printf 'Ready: run layeragent in a project directory.\n' ;;
  *) printf 'Add %s to PATH, then run layeragent in a project directory.\n' "$destination" ;;
esac
