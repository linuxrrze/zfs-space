#!/usr/bin/env bash
# Build an APT repository (dists/ + pool/) from a directory of .deb files.
#
#   packaging/build-apt-repo.sh <dir-with-debs> <output-dir>
#
# Environment:
#   GPG_KEY_ID      key to sign Release with (required unless UNSIGNED=1)
#   GPG_PASSPHRASE  passphrase of that key, if it has one
#   UNSIGNED=1      skip signing (local testing only)
#   SUITE           default: stable
#   COMPONENT       default: main
#   ARCHS           default: "amd64 arm64"
#   REPO_URL        URL the repository is served from (used in index.html)
set -euo pipefail

debs=${1:?usage: $0 <dir-with-debs> <output-dir>}
out=${2:?usage: $0 <dir-with-debs> <output-dir>}
suite=${SUITE:-stable}
comp=${COMPONENT:-main}
read -r -a archs <<<"${ARCHS:-amd64 arm64}"
repo_url=${REPO_URL:-https://linuxrrze.github.io/zfs-space}

if [[ -z "${GPG_KEY_ID:-}" && "${UNSIGNED:-}" != 1 ]]; then
    echo "GPG_KEY_ID is not set (set UNSIGNED=1 for an unsigned test repository)" >&2
    exit 1
fi

rm -rf "$out"
mkdir -p "$out/pool/$comp"
find "$debs" -name '*.deb' -exec cp -t "$out/pool/$comp/" {} +
if ! compgen -G "$out/pool/$comp/*.deb" >/dev/null; then
    echo "no .deb files found in $debs" >&2
    exit 1
fi

cd "$out"
for arch in "${archs[@]}"; do
    dir="dists/$suite/$comp/binary-$arch"
    mkdir -p "$dir"
    dpkg-scanpackages --multiversion --arch "$arch" "pool/$comp" >"$dir/Packages" 2>/dev/null
    gzip -9nkf "$dir/Packages"
    printf 'Archive: %s\nComponent: %s\nArchitecture: %s\n' "$suite" "$comp" "$arch" >"$dir/Release"
done

cd "dists/$suite"
files=$(find "$comp" -type f | sort)
checksums() { # <title> <command>
    echo "$1:"
    for f in $files; do
        printf ' %s %16d %s\n' "$($2 "$f" | cut -d' ' -f1)" "$(stat -c %s "$f")" "$f"
    done
}
{
    echo "Origin: zspace"
    echo "Label: zspace"
    echo "Suite: $suite"
    echo "Codename: $suite"
    echo "Date: $(LC_ALL=C date -Ru)"
    echo "Architectures: ${archs[*]}"
    echo "Components: $comp"
    echo "Description: zspace - ZFS space explorer and manager"
    checksums MD5Sum md5sum
    checksums SHA256 sha256sum
} >Release

if [[ -n "${GPG_KEY_ID:-}" ]]; then
    gpg_args=(--batch --yes --local-user "$GPG_KEY_ID")
    if [[ -n "${GPG_PASSPHRASE:-}" ]]; then
        gpg_args+=(--pinentry-mode loopback --passphrase-fd 3)
        exec 3<<<"$GPG_PASSPHRASE"
    fi
    gpg "${gpg_args[@]}" --clearsign -o InRelease Release
    [[ -n "${GPG_PASSPHRASE:-}" ]] && exec 3<<<"$GPG_PASSPHRASE"
    gpg "${gpg_args[@]}" --armor --detach-sign -o Release.gpg Release
    cd ../..
    gpg --export "$GPG_KEY_ID" >zspace-archive-keyring.gpg
    gpg --armor --export "$GPG_KEY_ID" >zspace-archive-keyring.asc
else
    cd ../..
fi

cat >index.html <<EOF
<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>zspace APT repository</title>
<style>body{font-family:system-ui,sans-serif;max-width:52rem;margin:2rem auto;padding:0 1rem;line-height:1.5}
pre{background:#f4f4f4;padding:1rem;overflow-x:auto}@media(prefers-color-scheme:dark){body{background:#111;color:#ddd}pre{background:#222}}</style>
</head><body>
<h1>zspace APT repository</h1>
<p>ZFS space explorer and manager (CLI, terminal UI, desktop GUI).
Source: <a href="https://github.com/linuxrrze/zfs-space">github.com/linuxrrze/zfs-space</a></p>
<pre>sudo curl -fsSLo /usr/share/keyrings/zspace-archive-keyring.gpg \\
    $repo_url/zspace-archive-keyring.gpg
echo "deb [signed-by=/usr/share/keyrings/zspace-archive-keyring.gpg] $repo_url $suite $comp" \\
    | sudo tee /etc/apt/sources.list.d/zspace.list
sudo apt update
sudo apt install zspace        # CLI + terminal UI
sudo apt install zspace-gui    # ... plus the desktop GUI</pre>
<h2>Packages</h2>
<ul>
$(cd "pool/$comp" && for f in *.deb; do echo "<li><a href=\"pool/$comp/$f\">$f</a></li>"; done)
</ul>
</body></html>
EOF

echo "APT repository written to $(pwd)"
