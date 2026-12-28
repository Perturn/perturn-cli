#!/bin/sh
# Perturn CLI installer for macOS and Linux.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/Perturn/perturn-cli/main/install.sh | sh
#
# Environment overrides:
#   PERTURN_VERSION      Release version to install (e.g. "0.2.0" or "v0.2.0"; default: latest)
#   PERTURN_INSTALL_DIR  Destination directory for the `perturn` binary (default: "$HOME/.local/bin")

set -eu

REPO="Perturn/perturn-cli"
API_LATEST_URL="https://api.github.com/repos/${REPO}/releases/latest"
TMP_DIR=""

say() {
    printf '%s\n' "$*"
}

err() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

cleanup() {
    if [ -n "${TMP_DIR}" ] && [ -d "${TMP_DIR}" ]; then
        rm -rf "${TMP_DIR}"
    fi
}

trap cleanup EXIT INT TERM HUP

need_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        err "required command '$1' not found in PATH"
    fi
}

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"

    case "${os}" in
        Darwin)
            case "${arch}" in
                arm64 | aarch64) printf '%s' "aarch64-apple-darwin" ;;
                x86_64 | amd64) printf '%s' "x86_64-apple-darwin" ;;
                *) err "unsupported macOS architecture: ${arch}" ;;
            esac
            ;;
        Linux)
            case "${arch}" in
                x86_64 | amd64) printf '%s' "x86_64-unknown-linux-gnu" ;;
                aarch64 | arm64) printf '%s' "aarch64-unknown-linux-gnu" ;;
                *) err "unsupported Linux architecture: ${arch}" ;;
            esac
            ;;
        *)
            err "unsupported operating system: ${os} (use install.ps1 on Windows)"
            ;;
    esac
}

download_file() {
    url="$1"
    dest="$2"
    curl -fsSL \
        --proto '=https' \
        --tlsv1.2 \
        -H "User-Agent: perturn-installer" \
        -o "${dest}" \
        "${url}"
}

resolve_tag() {
    if [ -n "${PERTURN_VERSION:-}" ]; then
        raw="${PERTURN_VERSION}"
        case "${raw}" in
            v* | V*) raw="${raw#?}" ;;
        esac
        case "${raw}" in
            "" | *"/"* | *".."* | *" "*)
                err "invalid PERTURN_VERSION: ${PERTURN_VERSION}"
                ;;
        esac
        printf 'v%s' "${raw}"
        return
    fi

    json="$(curl -fsSL \
        --proto '=https' \
        --tlsv1.2 \
        -H "User-Agent: perturn-installer" \
        -H "Accept: application/vnd.github+json" \
        "${API_LATEST_URL}")" || err "failed to query latest release from ${API_LATEST_URL}"

    tag="$(printf '%s\n' "${json}" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
    if [ -z "${tag}" ]; then
        err "could not determine latest release tag from GitHub API response"
    fi
    printf '%s' "${tag}"
}

compute_sha256() {
    file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "${file}" | awk '{print $1}' | tr 'A-F' 'a-f'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "${file}" | awk '{print $1}' | tr 'A-F' 'a-f'
    else
        err "neither 'sha256sum' nor 'shasum' is available; refusing to install unverified binary"
    fi
}

lookup_expected_sha256() {
    manifest="$1"
    archive="$2"

    awk -v target="${archive}" '
        /^[[:space:]]*$/ || /^[[:space:]]*#/ { next }
        {
            hash = $1
            path = $2
            sub(/^\*/, "", path)
            n = split(path, parts, "/")
            leaf = parts[n]
            if (path == target || leaf == target) {
                print tolower(hash)
                exit 0
            }
        }
    ' "${manifest}"
}

main() {
    need_cmd curl
    need_cmd tar
    need_cmd awk
    need_cmd mktemp

    triple="$(detect_target)"
    archive="perturn-${triple}.tar.gz"
    tag="$(resolve_tag)"
    install_dir="${PERTURN_INSTALL_DIR:-${HOME}/.local/bin}"

    base_url="https://github.com/${REPO}/releases/download/${tag}"
    archive_url="${base_url}/${archive}"
    checksums_url="${base_url}/SHA256SUMS.txt"

    TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/perturn-install.XXXXXX")"
    chmod 700 "${TMP_DIR}"

    archive_path="${TMP_DIR}/${archive}"
    checksums_path="${TMP_DIR}/SHA256SUMS.txt"
    extract_dir="${TMP_DIR}/extract"
    mkdir -p "${extract_dir}"

    say "Downloading perturn ${tag} (${triple})..."
    download_file "${checksums_url}" "${checksums_path}" || err "failed to download ${checksums_url}"
    download_file "${archive_url}" "${archive_path}" || err "failed to download ${archive_url}"

    expected_sha="$(lookup_expected_sha256 "${checksums_path}" "${archive}")"
    if [ -z "${expected_sha}" ] || [ "${#expected_sha}" -ne 64 ]; then
        err "valid SHA-256 entry for ${archive} not found in SHA256SUMS.txt"
    fi

    actual_sha="$(compute_sha256 "${archive_path}")"
    if [ "${actual_sha}" != "${expected_sha}" ]; then
        err "SHA-256 checksum mismatch for ${archive}: expected ${expected_sha}, got ${actual_sha}"
    fi
    say "Verified SHA-256 checksum (${actual_sha})."

    tar -xzf "${archive_path}" -C "${extract_dir}"

    extracted_bin=""
    if [ -f "${extract_dir}/perturn" ]; then
        extracted_bin="${extract_dir}/perturn"
    else
        for candidate in "${extract_dir}"/*/perturn; do
            if [ -f "${candidate}" ]; then
                extracted_bin="${candidate}"
                break
            fi
        done
    fi

    if [ -z "${extracted_bin}" ] || [ ! -s "${extracted_bin}" ]; then
        err "extracted archive did not contain a non-empty 'perturn' binary"
    fi

    mkdir -p "${install_dir}"
    staged_bin="${install_dir}/.perturn.tmp.$$"
    cp "${extracted_bin}" "${staged_bin}"
    chmod 0755 "${staged_bin}"
    mv -f "${staged_bin}" "${install_dir}/perturn"

    say "Installed perturn ${tag} to ${install_dir}/perturn"

    case ":${PATH:-}:" in
        *":${install_dir}:"*) ;;
        *)
            say ""
            say "NOTE: ${install_dir} is not in your PATH."
            say "Add the following line to your shell profile (~/.bashrc, ~/.zshrc, etc.):"
            say "  export PATH=\"${install_dir}:\$PATH\""
            ;;
    esac
}

main "$@"
