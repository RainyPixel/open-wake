#!/bin/sh
set -eu

repository="RainyPixel/open-wake"
export GH_HOST=github.com
version="${OPEN_WAKE_VERSION:-latest}"
bin_dir="${OPEN_WAKE_INSTALL_DIR:-$HOME/.local/bin}"
scope=""

usage() {
    cat <<'EOF'
Install or upgrade open-wake from a signed release. Requires authenticated gh.

Usage: install.sh [--scope project|user] [--version vX.Y.Z] [--bin-dir PATH]

Environment:
  OPEN_WAKE_INSTALL_DIR  Destination directory (default: ~/.local/bin)
  OPEN_WAKE_VERSION      Release tag or latest
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --scope)
            [ "$#" -ge 2 ] || { echo "install.sh: --scope requires a value" >&2; exit 2; }
            scope="$2"
            shift 2
            ;;
        --version)
            [ "$#" -ge 2 ] || { echo "install.sh: --version requires a value" >&2; exit 2; }
            version="$2"
            shift 2
            ;;
        --bin-dir)
            [ "$#" -ge 2 ] || { echo "install.sh: --bin-dir requires a value" >&2; exit 2; }
            bin_dir="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "install.sh: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

case "$scope" in
    ""|project|user) ;;
    *) echo "install.sh: --scope must be project or user" >&2; exit 2 ;;
esac

[ -n "$bin_dir" ] || { echo "install.sh: empty destination directory" >&2; exit 2; }
path_ready=false
# Project hooks resolve the binary by name. Check the future PATH order
# even on first install, when the destination does not yet exist.
remaining="$PATH:"
while [ -n "$remaining" ]; do
    directory="${remaining%%:*}"
    remaining="${remaining#*:}"
    if [ "$directory" = "$bin_dir" ]; then
        path_ready=true
        break
    fi
    candidate="${directory:-.}/open-wake"
    if [ -f "$candidate" ] && [ -x "$candidate" ]; then
        break
    fi
done
if [ "$scope" = "project" ] && [ "$path_ready" = false ]; then
    echo "install.sh: put $bin_dir on PATH before any other open-wake for project setup" >&2
    exit 1
fi

case "$(uname -s)" in
    Linux) os="linux" ;;
    Darwin) os="macos" ;;
    *) echo "install.sh: unsupported operating system: $(uname -s)" >&2; exit 1 ;;
esac

case "$(uname -m)" in
    x86_64|amd64) arch="x86_64" ;;
    arm64|aarch64) arch="aarch64" ;;
    *) echo "install.sh: unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac

case "$os/$arch" in
    linux/x86_64) target="x86_64-unknown-linux-musl" ;;
    linux/aarch64) target="aarch64-unknown-linux-musl" ;;
    macos/x86_64) target="x86_64-apple-darwin" ;;
    macos/aarch64) target="aarch64-apple-darwin" ;;
esac

command -v gh >/dev/null 2>&1 || { echo "install.sh: GitHub CLI (gh) is required" >&2; exit 1; }
command -v tar >/dev/null 2>&1 || { echo "install.sh: tar is required" >&2; exit 1; }

# Resolve the tag once so downloads cannot straddle two different releases.
if [ "$version" = "latest" ]; then
    version="$(gh release view --repo "$repository" --json tagName --jq .tagName)"
fi
if ! printf '%s' "$version" | LC_ALL=C grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$' ||
    [ "$(printf '%s' "$version" | wc -l)" -ne 0 ]; then
    echo "install.sh: --version must be latest or a vX.Y.Z tag" >&2
    exit 2
fi
commit="$(gh api "repos/$repository/commits/$version" --jq .sha)"
[ "${#commit}" -eq 40 ] || { echo "install.sh: cannot resolve $version" >&2; exit 1; }

asset="open-wake-$target.tar.gz"
destination="$bin_dir/open-wake"
[ ! -d "$destination" ] || { echo "install.sh: $destination is a directory" >&2; exit 1; }
mkdir -p "$bin_dir"
# Staging on the destination filesystem makes the final rename atomic.
temporary="$(mktemp -d "$bin_dir/.open-wake.install.XXXXXX")"
trap 'rm -rf "$temporary"' EXIT
trap 'exit 1' HUP INT TERM

gh release download "$version" --repo "$repository" --dir "$temporary" \
    --pattern "$asset" --pattern SHA256SUMS

for artifact in SHA256SUMS "$asset"; do
    gh attestation verify "$temporary/$artifact" --repo "$repository" \
        --signer-workflow "$repository/.github/workflows/release-please.yml" \
        --source-ref refs/heads/main --source-digest "$commit"
done

expected="$(awk -v asset="$asset" '
    {
        name = $2
        sub(/^\*/, "", name)
        if (name == asset) print $1
    }
' "$temporary/SHA256SUMS")"
[ "${#expected}" -eq 64 ] || {
    echo "install.sh: SHA256SUMS has no valid entry for $asset" >&2
    exit 1
}

if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$temporary/$asset" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$temporary/$asset" | awk '{print $1}')"
else
    echo "install.sh: sha256sum or shasum is required" >&2
    exit 1
fi
[ "$actual" = "$expected" ] || {
    echo "install.sh: SHA-256 mismatch for $asset" >&2
    exit 1
}

# Stream only the binary into a regular file in the private staging directory.
pending="$temporary/open-wake"
tar -xOzf "$temporary/$asset" open-wake >"$pending"
chmod 0755 "$pending"
reported="$("$pending" --version)"
[ "$reported" = "open-wake ${version#v}" ] || {
    echo "install.sh: binary does not match $version" >&2
    exit 1
}
if [ -n "$scope" ]; then
    status=0
    report="$("$pending" setup --scope "$scope" --dry-run --json)" || status=$?
    case "$report" in
        *'"retained_modified"'*)
            printf '%s\n' "$report" >&2
            echo "install.sh: existing skill preserved. Review the modified files before upgrading. Binary unchanged." >&2
            exit 1
            ;;
    esac
    [ "$status" -eq 0 ] || exit "$status"
fi

mv -f "$pending" "$destination"
echo "installed $reported to $destination"

if [ -n "$scope" ]; then
    "$destination" setup --scope "$scope"
else
    echo "next: open-wake setup --scope project|user"
fi

if [ "$path_ready" = false ]; then
    echo "warning: put $bin_dir on PATH before any other open-wake" >&2
fi
