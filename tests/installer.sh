#!/bin/sh
# Exercise real archive, checksum, launch and rename operations without a network.
set -eu

installer="$(dirname "$0")/../install.sh"
root="$(mktemp -d "${TMPDIR:-/tmp}/open-wake-test.XXXXXX")"
trap 'rm -rf "$root"' EXIT
export HOME="$root" PATH="$root/tools:$PATH"
export OPEN_WAKE_INSTALL_DIR="$root/bin with spaces" OPEN_WAKE_VERSION=latest
mkdir "$root/tools"
binary="$OPEN_WAKE_INSTALL_DIR/open-wake"

cat >"$root/tools/gh" <<'MOCK'
#!/bin/sh
set -eu
repository=RainyPixel/open-wake
commit=0123456789012345678901234567890123456789
case "$1 $2" in
    "release view")
        [ "$*" = "release view --repo $repository --json tagName --jq .tagName" ]
        [ "$CASE" != offline ] || exit 1
        [ "$CASE" != pinned ] || exit 1
        echo v1.2.3
        ;;
    "api repos/$repository/commits/v1.2.3")
        echo "$commit"
        ;;
    "release download")
        [ "$3" = v1.2.3 ]
        [ "$5" = "$repository" ]
        dir="$7"
        asset="$9"
        [ "$asset" = "open-wake-$TARGET.tar.gz" ]
        [ "${11}" = SHA256SUMS ]
        cd "$dir"
        cp "$HOME/fixture" open-wake
        tar -czf "$asset" open-wake
        rm open-wake
        shasum -a 256 "$asset" > SHA256SUMS
        case "$CASE" in
            corrupt) echo damaged >> "$asset" ;;
            interrupted) kill -TERM "$PPID" ;;
        esac
        ;;
    "attestation verify")
        file="${3##*/}"
        [ -f "$3" ]
        shift 3
        [ "$*" = "--repo $repository --signer-workflow $repository/.github/workflows/release-please.yml --source-ref refs/heads/main --source-digest $commit" ]
        case "$file" in
            SHA256SUMS)
                [ "$CASE" != untrusted_manifest ] || exit 1
                touch "$HOME/manifest_verified"
                ;;
            "open-wake-$TARGET.tar.gz")
                test -f "$HOME/manifest_verified"
                [ "$CASE" != unsigned ] || exit 1
                touch "$HOME/verified"
                ;;
            *) exit 1 ;;
        esac
        ;;
    *) exit 1 ;;
esac
MOCK
cat >"$root/tools/uname" <<'MOCK'
#!/bin/sh
case "$1" in
    -s) echo "$OS" ;;
    -m) echo "$ARCH" ;;
    *) exit 1 ;;
esac
MOCK
chmod +x "$root/tools/gh" "$root/tools/uname"

cat >"$root/fixture" <<'BINARY'
#!/bin/sh
set -eu
touch "$HOME/executed"
test -f "$HOME/verified"
case "$1" in
    --version)
        if [ "$CASE" = mismatch ]; then
            echo open-wake 1.2.4
        else
            echo open-wake 1.2.3
        fi
        ;;
    setup)
        [ "$2" = "--scope" ]
        if [ "$CASE" = project ]; then
            [ "$3" = project ]
        else
            [ "$3" = user ]
        fi
        if [ "$#" -eq 5 ]; then
            [ "$0" != "$OPEN_WAKE_INSTALL_DIR/open-wake" ]
            [ "$4 $5" = "--dry-run --json" ]
            case "$CASE" in
                modified)
                    echo '{"changes":[{"action":"retained_modified","path":"SKILL.md"}]}'
                    exit 1
                    ;;
                invalid) exit 1 ;;
            esac
            touch "$HOME/preview"
            echo '{"changes":[]}'
        else
            [ "$0" = "$OPEN_WAKE_INSTALL_DIR/open-wake" ]
            test -f "$HOME/preview"
            touch "$HOME/setup"
        fi
        ;;
    *) exit 1 ;;
esac
BINARY

export CASE OS ARCH TARGET
while read -r OS ARCH TARGET; do
    CASE=latest
    sh "$installer" --scope user
    test -f "$root/setup"
    test -x "$binary"
    cmp "$root/fixture" "$binary"
    rm "$root/setup" "$root/verified" "$root/executed" "$root/preview" "$root/manifest_verified"
done <<'MATRIX'
Linux x86_64 x86_64-unknown-linux-musl
Linux aarch64 aarch64-unknown-linux-musl
Darwin x86_64 x86_64-apple-darwin
Darwin arm64 aarch64-apple-darwin
MATRIX

export OS=Linux ARCH=x86_64 TARGET=x86_64-unknown-linux-musl
echo original >"$binary"
for CASE in offline corrupt unsigned untrusted_manifest interrupted mismatch modified invalid; do
    if sh "$installer" --scope user 2>"$root/error"; then
        echo "unexpected successful install in case $CASE" >&2
        exit 1
    fi
    test "$(cat "$binary")" = original
    test ! -f "$root/setup"
    test -z "$(find "$OPEN_WAKE_INSTALL_DIR" -name '.open-wake.install.*')"
    case "$CASE" in
        modified|invalid|mismatch)
            test -f "$root/executed"
            rm "$root/executed"
            ;;
        *) test ! -f "$root/executed" ;;
    esac
    rm -f "$root/verified" "$root/manifest_verified"
    if [ "$CASE" = modified ]; then
        grep -q 'existing skill preserved' "$root/error"
    fi
done

CASE=project
cp "$root/fixture" "$root/tools/open-wake"
chmod +x "$root/tools/open-wake"
if PATH="$root/tools:$OPEN_WAKE_INSTALL_DIR:$PATH" sh "$installer" --scope project 2>"$root/error"; then
    echo "unexpected successful project setup with shadowed binary" >&2
    exit 1
fi
grep -q 'before any other open-wake' "$root/error"
test "$(cat "$binary")" = original
test ! -f "$root/executed"
PATH="$OPEN_WAKE_INSTALL_DIR:$PATH" sh "$installer" --scope project
test -f "$root/setup"
rm "$root/setup" "$root/verified" "$root/executed" "$root/preview" "$root/manifest_verified"

CASE=pinned
sh "$installer" --version v1.2.3
cmp "$root/fixture" "$binary"
test ! -f "$root/setup"
echo "Installer tests passed."
