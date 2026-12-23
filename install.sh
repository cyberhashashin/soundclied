#!/bin/sh
# Install scl (soundclied): SoundCloud in your terminal, on macOS or Linux.
#
#   curl -fsSL https://raw.githubusercontent.com/cyberhashashin/soundclied/main/install.sh | sh
#
# Downloads the latest release for this computer, checks it against the
# release's SHA256SUMS, puts `scl` in ~/.local/bin and offers to install mpv,
# which plays the audio. Run it again to update.
#
#   SCL_INSTALL_DIR      install somewhere else than ~/.local/bin
#   SCL_NO_MODIFY_PATH   set to 1 to leave your shell's startup file alone
set -eu

REPO="cyberhashashin/soundclied"
BASE="${SCL_DOWNLOAD_BASE:-https://github.com/$REPO/releases/latest/download}"
DIR="${SCL_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "$*"; }
fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}
has() { command -v "$1" >/dev/null 2>&1; }

# Ask on the terminal, even when this script arrives through a pipe. Enter
# means yes; with no terminal to ask on, the answer is no.
ask() {
    (exec </dev/tty) 2>/dev/null || return 1
    printf '%s [Y/n] ' "$1" >/dev/tty
    read -r answer </dev/tty || return 1
    case "$answer" in
        [Nn]*) return 1 ;;
        *) return 0 ;;
    esac
}

# ---------------------------------------------------------------- download

os=$(uname -s)
arch=$(uname -m)
case "$os" in
    Darwin) asset=scl-macos-universal ;;
    Linux)
        case "$arch" in
            x86_64 | amd64) asset=scl-linux-amd64 ;;
            aarch64 | arm64) asset=scl-linux-arm64 ;;
            *) fail "there is no ready-made scl for Linux on $arch yet. You can build it yourself: https://github.com/$REPO#from-source" ;;
        esac
        ;;
    *) fail "this installer is for macOS and Linux. On Windows, download scl from https://github.com/$REPO/releases" ;;
esac

if has curl; then
    fetch() { curl -fsSL -o "$2" "$1"; }
elif has wget; then
    fetch() { wget -q -O "$2" "$1"; }
else
    fail "this installer needs curl or wget"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' INT TERM

say "Downloading $asset..."
fetch "$BASE/$asset.tar.gz" "$tmp/$asset.tar.gz" ||
    fail "could not download $BASE/$asset.tar.gz"
fetch "$BASE/SHA256SUMS" "$tmp/SHA256SUMS" ||
    fail "could not download the release's checksums"

expected=$(awk -v file="$asset.tar.gz" '$2 == file || $2 == "*" file { print $1 }' "$tmp/SHA256SUMS")
if has sha256sum; then
    actual=$(sha256sum "$tmp/$asset.tar.gz" | awk '{ print $1 }')
elif has shasum; then
    actual=$(shasum -a 256 "$tmp/$asset.tar.gz" | awk '{ print $1 }')
else
    fail "this installer needs sha256sum or shasum to check the download"
fi
[ -n "$expected" ] || fail "the release has no checksum for $asset.tar.gz"
[ "$expected" = "$actual" ] || fail "the download is corrupted (checksum mismatch). Please try again."

# ----------------------------------------------------------------- install

mkdir -p "$tmp/unpacked" "$DIR"
tar -xzf "$tmp/$asset.tar.gz" -C "$tmp/unpacked"
[ -f "$tmp/unpacked/scl" ] || fail "the download has no scl in it"
for bin in scl scl-fairplay; do
    [ -f "$tmp/unpacked/$bin" ] || continue
    # Copy then rename, so a running scl keeps working while it's replaced.
    cp "$tmp/unpacked/$bin" "$DIR/.$bin.new"
    chmod 755 "$DIR/.$bin.new"
    mv -f "$DIR/.$bin.new" "$DIR/$bin"
done
version=$("$DIR/scl" --version 2>/dev/null) ||
    fail "scl was installed to $DIR but does not run on this system. You can build it yourself instead: https://github.com/$REPO#from-source"
say "Installed $version to $DIR/scl"

# --------------------------------------------------------------------- mpv

install_mpv_with_brew() {
    say "Installing mpv with Homebrew..."
    "$1" install mpv || say "Homebrew could not install mpv. Try again later with: brew install mpv"
}

find_brew() {
    if has brew; then
        command -v brew
    else
        for brew in /opt/homebrew/bin/brew /usr/local/bin/brew; do
            if [ -x "$brew" ]; then
                say "$brew"
                return
            fi
        done
    fi
}

if has mpv || { [ "$os" = Darwin ] && [ -x /Applications/mpv.app/Contents/MacOS/mpv ]; }; then
    :
elif [ "$os" = Darwin ]; then
    say ""
    say "scl plays audio with mpv, which isn't installed yet."
    brew=$(find_brew)
    if [ -n "$brew" ]; then
        if ask "Install mpv with Homebrew now?"; then
            install_mpv_with_brew "$brew"
        else
            say "Install it later with: brew install mpv"
        fi
    elif ask "Install Homebrew (the Mac's package manager) and then mpv? It asks for your Mac password."; then
        /bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)" </dev/tty ||
            fail "Homebrew did not install. See https://brew.sh, then run: brew install mpv"
        brew=$(find_brew)
        [ -n "$brew" ] || fail "Homebrew did not install. See https://brew.sh, then run: brew install mpv"
        install_mpv_with_brew "$brew"
    else
        say "Get it later: install Homebrew from https://brew.sh, then run: brew install mpv"
    fi
else
    if has apt-get; then
        command="apt-get update && apt-get install -y mpv"
    elif has dnf; then
        command="dnf install -y mpv"
    elif has pacman; then
        command="pacman -S --needed --noconfirm mpv"
    elif has zypper; then
        command="zypper install -y mpv"
    elif has apk; then
        command="apk add mpv"
    else
        command=""
    fi
    sudo=""
    if [ "$(id -u)" -ne 0 ] && has sudo; then
        sudo="sudo"
    fi
    shown="${sudo:+$sudo }sh -c \"$command\""
    say ""
    say "scl plays audio with mpv, which isn't installed yet."
    if [ -z "$command" ]; then
        say "Install mpv with your system's package manager."
    elif ask "Install it now with: $shown?"; then
        $sudo sh -c "$command" </dev/tty || say "mpv did not install. Try again with: $shown"
    else
        say "Install it later with: $shown"
    fi
fi

# -------------------------------------------------------------------- PATH

case ":$PATH:" in
    *":$DIR:"*) on_path=1 ;;
    *) on_path=0 ;;
esac

if [ "$on_path" = 0 ] && [ "${SCL_NO_MODIFY_PATH:-0}" != 1 ]; then
    case "$(basename "${SHELL:-sh}")" in
        zsh)
            rc="${ZDOTDIR:-$HOME}/.zshrc"
            line="export PATH=\"$DIR:\$PATH\""
            ;;
        bash)
            if [ "$os" = Darwin ]; then rc="$HOME/.bash_profile"; else rc="$HOME/.bashrc"; fi
            line="export PATH=\"$DIR:\$PATH\""
            ;;
        fish)
            rc="$HOME/.config/fish/conf.d/soundclied.fish"
            line="fish_add_path \"$DIR\""
            ;;
        *)
            rc="$HOME/.profile"
            line="export PATH=\"$DIR:\$PATH\""
            ;;
    esac
    if ! grep -qsF "$line" "$rc"; then
        mkdir -p "$(dirname "$rc")"
        printf '\n# Added by the soundclied installer\n%s\n' "$line" >>"$rc"
        say ""
        say "Added $DIR to your PATH in $rc"
    fi
fi

say ""
if [ "$on_path" = 1 ]; then
    say "All set! Type scl to start."
elif [ "${SCL_NO_MODIFY_PATH:-0}" = 1 ]; then
    say "All set! $DIR isn't on your PATH, so start it with: $DIR/scl"
else
    say "All set! Open a new terminal window and type scl to start."
fi
