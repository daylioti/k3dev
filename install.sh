#!/usr/bin/env bash
#
# k3dev installer script
# Usage: curl -fsSL https://raw.githubusercontent.com/daylioti/k3dev/main/install.sh | bash
#

set -euo pipefail

REPO="daylioti/k3dev"
INSTALL_DIR="${K3DEV_INSTALL_DIR:-$HOME/.local/bin}"
BINARY_NAME="k3dev"

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m' # No Color

info() { echo -e "${BLUE}==>${NC} $1"; }
success() { echo -e "${GREEN}==>${NC} $1"; }
warn() { echo -e "${YELLOW}==>${NC} $1"; }
error() { echo -e "${RED}Error:${NC} $1" >&2; exit 1; }

# Detect OS
detect_os() {
    case "$(uname -s)" in
        Linux*) echo "linux" ;;
        Darwin*) echo "macos" ;;
        *) error "Unsupported OS: $(uname -s)" ;;
    esac
}

# Detect architecture
detect_arch() {
    case "$(uname -m)" in
        x86_64|amd64) echo "x86_64" ;;
        aarch64|arm64) echo "aarch64" ;;
        *) error "Unsupported architecture: $(uname -m)" ;;
    esac
}

# Check if musl libc (Linux only)
is_musl() {
    if command -v ldd >/dev/null 2>&1; then
        # Not a pipe: musl's ldd exits 1 here, which pipefail would report
        [[ "$(ldd --version 2>&1)" == *musl* ]] && return 0
    fi
    # Check if /lib/ld-musl exists
    [ -f /lib/ld-musl-*.so.1 ] && return 0
    return 1
}

# The glibc builds include the desktop app and link these libraries, so they
# do not start without them (even for the terminal UI). Headless machines
# usually lack them; the static musl build has the TUI and CLI only.
has_desktop_libs() {
    local lib libs
    if command -v ldconfig >/dev/null 2>&1; then
        libs=$(ldconfig -p 2>/dev/null)
    elif [ -x /sbin/ldconfig ]; then
        libs=$(/sbin/ldconfig -p 2>/dev/null)
    else
        return 0
    fi
    for lib in libxcb.so.1 libxkbcommon.so.0 libxkbcommon-x11.so.0 libfreetype.so.6; do
        grep -q "$lib" <<<"$libs" || return 1
    done
    return 0
}

# A display to open the desktop app on
has_graphical_session() {
    [[ "$(detect_os)" == "macos" ]] || [ -n "${WAYLAND_DISPLAY:-}" ] || [ -n "${DISPLAY:-}" ]
}

# Get latest release version, from where the "latest" page redirects to:
# GitHub's API allows only a few anonymous requests per hour and address
get_latest_version() {
    local latest="https://github.com/${REPO}/releases/latest" url
    url=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$latest") || error "Failed to open ${latest}"
    case "$url" in
        */releases/tag/*) echo "${url##*/}" ;;
        *) error "Failed to get latest version: ${latest} leads to ${url}" ;;
    esac
}

# Download a release asset into $tmp_dir and verify its checksum
download() {
    local version="$1" artifact="$2" download_url checksum_url sha_cmd expected actual

    download_url="https://github.com/${REPO}/releases/download/${version}/${artifact}"

    info "Downloading ${artifact}..."
    if ! curl -fsSL "$download_url" -o "${tmp_dir}/${BINARY_NAME}"; then
        error "Failed to download from ${download_url}"
    fi

    # Verify checksum if available
    checksum_url="${download_url}.sha256"
    if curl -fsSL "$checksum_url" -o "${tmp_dir}/checksum.sha256" 2>/dev/null; then
        info "Verifying checksum..."
        cd "$tmp_dir"
        # Use shasum on macOS, sha256sum on Linux
        if command -v sha256sum >/dev/null 2>&1; then
            sha_cmd="sha256sum"
        elif command -v shasum >/dev/null 2>&1; then
            sha_cmd="shasum -a 256"
        else
            warn "No checksum tool found, skipping verification"
            sha_cmd=""
        fi
        if [ -n "$sha_cmd" ]; then
            expected=$(awk '{print $1}' checksum.sha256)
            actual=$($sha_cmd "${BINARY_NAME}" | awk '{print $1}')
            if [ "$expected" != "$actual" ]; then
                error "Checksum verification failed"
            fi
            success "Checksum verified"
        fi
        cd - >/dev/null
    fi
    chmod +x "${tmp_dir}/${BINARY_NAME}"
}

# Download and install
install() {
    local os arch variant artifact version

    os=$(detect_os)
    arch=$(detect_arch)

    # Determine variant (musl or gnu, Linux only)
    variant=""
    if [[ "$os" == "linux" ]] && is_musl; then
        variant="-musl"
        info "Detected musl libc"
    elif [[ "$os" == "linux" ]] && ! has_desktop_libs; then
        variant="-musl"
        warn "Desktop app libraries not found: installing the static build (terminal UI only)."
        warn "For the desktop app, install them (Debian/Ubuntu: libxkbcommon-x11-0 libfreetype6) and re-run."
    fi

    artifact="${BINARY_NAME}-${os}-${arch}${variant}"

    info "Detecting latest version..."
    version=$(get_latest_version)
    info "Latest version: ${version}"

    # Next to its destination: /tmp may not allow running what is in it
    mkdir -p "$INSTALL_DIR"
    tmp_dir=$(mktemp -d "${INSTALL_DIR}/.k3dev.XXXXXX")
    trap 'rm -rf "$tmp_dir"' EXIT

    download "$version" "$artifact"

    # The glibc build doesn't start on a system with an older glibc than the
    # one it was built against
    if [[ "$os" == "linux" && -z "$variant" ]] && ! "${tmp_dir}/${BINARY_NAME}" --version >/dev/null 2>&1; then
        variant="-musl"
        warn "The build with the desktop app doesn't run on this system: installing the static build (terminal UI only)."
        download "$version" "${artifact}${variant}"
    fi

    # Install binary
    info "Installing to ${INSTALL_DIR}/${BINARY_NAME}..."
    mv "${tmp_dir}/${BINARY_NAME}" "${INSTALL_DIR}/${BINARY_NAME}"

    success "k3dev ${version} installed successfully!"

    # Check if install dir is in PATH
    if [[ ":$PATH:" != *":${INSTALL_DIR}:"* ]]; then
        warn "Add ${INSTALL_DIR} to your PATH:"
        echo ""
        echo "  export PATH=\"\$PATH:${INSTALL_DIR}\""
        echo ""
        echo "  # Add to ~/.bashrc or ~/.zshrc to make permanent"
    fi

    echo ""
    if [ -z "$variant" ] && has_graphical_session && [ -z "${K3DEV_NO_LAUNCHER:-}" ]; then
        info "Adding k3dev to the application launcher..."
        "${INSTALL_DIR}/${BINARY_NAME}" desktop --install || warn "Could not add the launcher entry"
        echo ""
    fi
    if [ -z "$variant" ]; then
        info "Run 'k3dev' in a terminal for the TUI, or 'k3dev desktop' for the desktop app"
    else
        info "Run 'k3dev' in a terminal for the TUI"
    fi
    info "Run 'k3dev --help' for the headless commands"
}

# Main
main() {
    echo ""
    echo "  k3dev installer"
    echo "  ==============="
    echo ""

    # Check requirements
    if ! command -v curl >/dev/null 2>&1; then
        error "curl is required but not installed"
    fi

    install

    # Post-install checks
    local os
    os=$(detect_os)
    echo ""
    if ! command -v docker >/dev/null 2>&1; then
        warn "Docker is not installed. k3dev requires Docker to run."
        if [[ "$os" == "macos" ]]; then
            echo "  Install Docker Desktop: https://www.docker.com/products/docker-desktop/"
        fi
    elif ! docker info >/dev/null 2>&1; then
        warn "Docker is not running or not accessible."
        if [[ "$os" == "macos" ]]; then
            echo "  Start Docker Desktop from Applications."
        fi
    fi
}

main "$@"
