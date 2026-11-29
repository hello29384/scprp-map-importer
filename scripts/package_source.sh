#!/usr/bin/env bash
#
# Build the release assets that do not need a compiler, so a release can be cut
# on a machine where GitHub Actions is unavailable. Mirrors the
# `package-desktop-source` step in .github/workflows/release.yml: the same file
# list, the same archive names, the same exclusions.
#
#   scripts/package_source.sh v0.1.3 [output-dir]
#
# Produces, per tag:
#   scprp-map-importer-local-app-<tag>.tar.gz
#   scprp-map-importer-local-app-<tag>.zip
#   checksums.txt        (or appends to an existing one in output-dir)
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tag="${1:-}"
out="${2:-$repo/dist}"

if [ -z "$tag" ]; then
    echo "usage: $0 <tag> [output-dir]" >&2
    exit 64
fi

# Refuse to package a tree that does not match the tag being published: the
# archive exists so people can read exactly what runs.
head="$(git -C "$repo" rev-list -n1 "$tag" 2>/dev/null)" || {
    echo "error: tag '$tag' not found in $repo" >&2
    exit 1
}
work="$(git -C "$repo" rev-parse HEAD)"
if [ "$head" != "$work" ]; then
    echo "error: $tag is $head but HEAD is $work; check out the tag first" >&2
    exit 1
fi
if [ -n "$(git -C "$repo" status --porcelain)" ]; then
    echo "error: working tree is dirty; the archive must match the tag" >&2
    exit 1
fi

mkdir -p "$out"
pkg="$(mktemp -d)"
trap 'rm -rf "$pkg"' EXIT

cp "$repo"/{local_app.py,LOCAL_APP.md,TRUST.md,PRIVACY.md,SECURITY.md,LICENSE,README.md} "$pkg/"
cp "$repo"/{run-local-app.sh,run-local-app.bat,requirements-local-app.txt,requirements-local-app-dev.txt} "$pkg/"
cp -r "$repo/tests" "$pkg/tests"
cp -r "$repo/docs" "$pkg/docs"
cp -r "$repo/.github" "$pkg/.github"
find "$pkg" -name '__pycache__' -type d -prune -exec rm -rf {} +
find "$pkg" -name '*.pyc' -delete

tar -czf "$out/scprp-map-importer-local-app-$tag.tar.gz" -C "$pkg" .
(cd "$pkg" && zip -qr "$out/scprp-map-importer-local-app-$tag.zip" .)

(cd "$out" && sha256sum scprp-map-importer-local-app-"$tag".* >>checksums.txt)
echo "packaged $tag into $out"
