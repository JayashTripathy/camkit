#!/bin/sh
# Installs camkit on macOS or Linux, without Rust:
#
#   curl -fsSL https://camkit-docs.vercel.app/install.sh | sh
#
# CAMKIT_VERSION=v0.0.3      installs that version instead of the latest.
# CAMKIT_INSTALL_DIR=/path   installs there instead of ~/.local/bin.

set -eu

fail() {
  echo "camkit: $1" >&2
  exit 1
}

# In a function, so that a download cut short runs nothing.
main() {
  releases="https://github.com/JayashTripathy/camkit/releases"
  version="${CAMKIT_VERSION:-latest}"
  dir="${CAMKIT_INSTALL_DIR:-$HOME/.local/bin}"

  case "$(uname -s)" in
    Darwin) os="apple-darwin" ;;
    Linux) os="unknown-linux-musl" ;;
    *) fail "no ready-made build for $(uname -s). See $releases" ;;
  esac
  case "$(uname -m)" in
    arm64 | aarch64) arch="aarch64" ;;
    x86_64 | amd64) arch="x86_64" ;;
    *) fail "no ready-made build for $(uname -m). With Rust: cargo install camkit" ;;
  esac

  if [ "$version" = latest ]; then
    from="$releases/latest/download"
  else
    from="$releases/download/v${version#v}"
  fi
  file="camkit-$arch-$os.tar.gz"

  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT

  echo "Downloading $file"
  curl -fsSL "$from/$file" -o "$tmp/$file" || fail "cannot download $from/$file"
  curl -fsSL "$from/$file.sha256" -o "$tmp/$file.sha256" || fail "cannot download $from/$file.sha256"

  want="$(cut -d ' ' -f 1 "$tmp/$file.sha256")"
  if command -v sha256sum >/dev/null 2>&1; then
    got="$(sha256sum "$tmp/$file" | cut -d ' ' -f 1)"
  else
    got="$(shasum -a 256 "$tmp/$file" | cut -d ' ' -f 1)"
  fi
  [ -n "$got" ] && [ "$want" = "$got" ] || fail "the checksum of $file is wrong; nothing was installed"

  tar -xzf "$tmp/$file" -C "$tmp"
  mkdir -p "$dir"
  # Moved into place, so that a camkit that is running is not written over.
  cp "$tmp/camkit" "$dir/.camkit.new"
  chmod 755 "$dir/.camkit.new"
  mv -f "$dir/.camkit.new" "$dir/camkit"

  echo "Installed $("$dir/camkit" --version) to $dir/camkit"
  case ":$PATH:" in
    *":$dir:"*) ;;
    *)
      echo "$dir is not in your PATH. Add this line to your shell's startup file:"
      echo "  export PATH=\"$dir:\$PATH\""
      ;;
  esac
}

main
