#!/bin/sh
set -eu

REPO="gagahputrabangsa/retrace"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"

detect_os() {
  case "$(uname -s)" in
    Darwin) echo "apple-darwin" ;;
    Linux) echo "unknown-linux-gnu" ;;
    *)
      echo "error: unsupported OS: $(uname -s)" >&2
      exit 1
      ;;
  esac
}

detect_arch() {
  case "$(uname -m)" in
    arm64 | aarch64) echo "aarch64" ;;
    x86_64 | amd64) echo "x86_64" ;;
    *)
      echo "error: unsupported architecture: $(uname -m)" >&2
      exit 1
      ;;
  esac
}

fetch_latest_version() {
  url="https://api.github.com/repos/${REPO}/releases/latest"
  tag="$(curl -fsSL "$url" | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  if [ -z "$tag" ]; then
    echo "error: could not determine latest release tag from ${url}" >&2
    exit 1
  fi
  echo "$tag"
}

verify_sha256() {
  sums_file="$1"
  archive_name="$2"
  archive_path="$3"

  expected="$(grep "  ${archive_name}\$" "$sums_file" | awk '{print $1}' | head -n 1)"
  if [ -z "$expected" ]; then
    echo "error: checksum entry not found for ${archive_name}" >&2
    exit 1
  fi

  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$archive_path" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$archive_path" | awk '{print $1}')"
  else
    echo "error: neither sha256sum nor shasum found to verify download" >&2
    exit 1
  fi

  if [ "$expected" != "$actual" ]; then
    echo "error: SHA-256 mismatch for ${archive_name}" >&2
    echo "  expected: ${expected}" >&2
    echo "  actual:   ${actual}" >&2
    exit 1
  fi
}

main() {
  os="$(detect_os)"
  arch="$(detect_arch)"
  target="${arch}-${os}"

  if [ "$target" = "aarch64-unknown-linux-gnu" ]; then
    echo "error: prebuilt binary for ${target} is not published yet; install with cargo:" >&2
    echo "  cargo install --git https://github.com/${REPO}.git retrace-cli" >&2
    exit 1
  fi

  version="${RETRACE_VERSION:-$(fetch_latest_version)}"
  archive_name="retrace-${version}-${target}.tar.gz"
  base_url="https://github.com/${REPO}/releases/download/${version}"

  tmp_dir="$(mktemp -d)"
  trap 'rm -rf "$tmp_dir"' EXIT

  echo "Downloading ${archive_name}..."
  curl -fsSL "${base_url}/${archive_name}" -o "${tmp_dir}/${archive_name}"
  curl -fsSL "${base_url}/SHA256SUMS.txt" -o "${tmp_dir}/SHA256SUMS.txt"

  echo "Verifying SHA-256 checksum..."
  verify_sha256 "${tmp_dir}/SHA256SUMS.txt" "${archive_name}" "${tmp_dir}/${archive_name}"

  tar -xzf "${tmp_dir}/${archive_name}" -C "${tmp_dir}"
  extract_dir="${tmp_dir}/retrace-${version}-${target}"

  mkdir -p "${INSTALL_DIR}"
  install -m 0755 "${extract_dir}/retrace" "${INSTALL_DIR}/retrace"
  install -m 0755 "${extract_dir}/rtr" "${INSTALL_DIR}/rtr"

  echo "Installed retrace and rtr to ${INSTALL_DIR}"
  case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      echo ""
      echo "Add ${INSTALL_DIR} to your PATH:"
      echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
      ;;
  esac
}

main
