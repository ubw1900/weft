#!/usr/bin/env sh
set -eu

# Install a Weft release or a locally built Linux archive.

main() {
    platform="$(uname -s)"
    arch="$(uname -m)"
    channel="${ZED_CHANNEL:-stable}"
    ZED_VERSION="${ZED_VERSION:-latest}"
    releases=https://github.com/ubw1900/weft/releases
    if [ "$channel" != stable ] && [ -z "${ZED_BUNDLE_PATH:-}" ]; then
        echo 'Only stable Weft releases are available on GitHub.' >&2
        exit 1
    fi
    if [ "$ZED_VERSION" = latest ]; then
        download="$releases/latest/download"
    else
        download="$releases/download/v${ZED_VERSION#v}"
    fi
    # Use TMPDIR if available (for environments with non-standard temp directories)
    if [ -n "${TMPDIR:-}" ] && [ -d "${TMPDIR}" ]; then
        temp="$(mktemp -d "$TMPDIR/zed-XXXXXX")"
    else
        temp="$(mktemp -d "/tmp/zed-XXXXXX")"
    fi

    trap 'rm -rf "$temp"' EXIT

    if [ "$platform" = "Darwin" ]; then
        platform="macos"
    elif [ "$platform" = "Linux" ]; then
        platform="linux"
    else
        echo "Unsupported platform $platform"
        exit 1
    fi

    case "$platform-$arch" in
        macos-arm64* | linux-arm64* | linux-aarch64)
            arch="aarch64"
            ;;
        macos-x86_64 | linux-x86_64)
            arch="x86_64"
            ;;
        *)
            echo "Unsupported platform or architecture"
            exit 1
            ;;
    esac

    if command -v curl >/dev/null 2>&1; then
        curl () {
            command curl -fL "$@"
        }
    elif command -v wget >/dev/null 2>&1; then
        curl () {
            wget -O- "$@"
        }
    else
        echo "Could not find 'curl' or 'wget' in your path"
        exit 1
    fi

    "$platform" "$@"

    if [ "$(command -v weft)" = "$HOME/.local/bin/weft" ]; then
        echo "Weft has been installed. Run with 'weft'"
    else
        echo "To run Weft from your terminal, you must add ~/.local/bin to your PATH"
        echo "Run:"

        case "${SHELL:-}" in
            *zsh)
                echo "   echo 'export PATH=\$HOME/.local/bin:\$PATH' >> ~/.zshrc"
                echo "   source ~/.zshrc"
                ;;
            *fish)
                echo "   fish_add_path -U $HOME/.local/bin"
                ;;
            *)
                echo "   echo 'export PATH=\$HOME/.local/bin:\$PATH' >> ~/.bashrc"
                echo "   source ~/.bashrc"
                ;;
        esac

        echo "To run Weft now, '~/.local/bin/weft'"
    fi
}

linux() {
    if [ -n "${ZED_BUNDLE_PATH:-}" ]; then
        cp "$ZED_BUNDLE_PATH" "$temp/weft-linux-$arch.tar.gz"
    else
        echo "Downloading Weft version: $ZED_VERSION"
        curl "$download/Weft-$arch.tar.gz" > "$temp/weft-linux-$arch.tar.gz"
    fi

    suffix=""
    if [ "$channel" != "stable" ]; then
        suffix="-$channel"
    fi

    appid=""
    case "$channel" in
      stable)
        appid="io.github.jy.Weft"
        ;;
      nightly)
        appid="io.github.jy.Weft-Nightly"
        ;;
      preview)
        appid="io.github.jy.Weft-Preview"
        ;;
      dev)
        appid="io.github.jy.Weft-Dev"
        ;;
      *)
        echo "Unknown release channel: ${channel}" >&2
        exit 1
        ;;
    esac

    tar -xzf "$temp/weft-linux-$arch.tar.gz" -C "$temp" "weft$suffix.app"
    test -x "$temp/weft$suffix.app/libexec/weft-editor"
    test -x "$temp/weft$suffix.app/bin/weft"
    mkdir -p "$HOME/.local"
    if [ -n "${ZED_BUNDLE_PATH:-}" ]; then
        rm -rf "$HOME/.local/weft$suffix.app"
    elif [ -e "$HOME/.local/weft$suffix.app" ] || [ -L "$HOME/.local/weft$suffix.app" ]; then
        echo 'Weft is already installed. Use Weft → 检查更新… or move the existing installation first.' >&2
        exit 1
    fi
    mv "$temp/weft$suffix.app" "$HOME/.local/"

    zed_editor="$HOME/.local/weft$suffix.app/libexec/weft-editor"
    if [ -f "$zed_editor" ] && command -v ldd >/dev/null 2>&1; then
        missing="$(ldd "$zed_editor" 2>/dev/null | sed -n 's/^[[:space:]]*\(.*\) => not found$/\1/p')"
        if [ -n "$missing" ]; then
            echo "Warning: your system is missing libraries that Weft needs:"
            echo "$missing" | sed 's/^/    /'
            echo "Install them with your package manager, or Weft will fail to start."
        fi
    fi

    # Setup ~/.local directories
    mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications"

    ln -sf "$HOME/.local/weft$suffix.app/bin/weft" "$HOME/.local/bin/weft"

    # Copy .desktop file
    desktop_file_path="$HOME/.local/share/applications/${appid}.desktop"
    src_dir="$HOME/.local/weft$suffix.app/share/applications"
    if [ -f "$src_dir/${appid}.desktop" ]; then
        cp "$src_dir/${appid}.desktop" "${desktop_file_path}"
    else
        # Fallback for older tarballs
        cp "$src_dir/zed$suffix.desktop" "${desktop_file_path}"
    fi
    sed -i "s|Icon=weft|Icon=$HOME/.local/weft$suffix.app/share/icons/hicolor/512x512/apps/weft.png|g" "${desktop_file_path}"
    sed -i "s|Exec=weft|Exec=$HOME/.local/weft$suffix.app/bin/weft|g" "${desktop_file_path}"
}

macos() {
    echo "Downloading Weft version: $ZED_VERSION"
    app=Weft.app
    if [ -e "/Applications/$app" ]; then
        echo 'Weft is already installed. Use Weft → 检查更新… or move the existing installation first.' >&2
        exit 1
    fi
    curl "$download/Weft-$arch.dmg" > "$temp/Weft-$arch.dmg"
    hdiutil attach -quiet -readonly -nobrowse "$temp/Weft-$arch.dmg" -mountpoint "$temp/mount"
    trap 'hdiutil detach -quiet "$temp/mount" && rm -rf "$temp"' EXIT
    codesign --verify --deep --strict "$temp/mount/$app"
    codesign --verify -R='identifier "io.github.jy.Weft"' "$temp/mount/$app"
    ditto "$temp/mount/$app" "/Applications/$app"

    mkdir -p "$HOME/.local/bin"
    # Link the binary
    ln -sf "/Applications/$app/Contents/MacOS/cli" "$HOME/.local/bin/weft"
}

main "$@"
