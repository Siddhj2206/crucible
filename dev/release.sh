#!/usr/bin/env sh
# Bump Crucible crate versions, update AppStream metainfo.xml, and regenerate CHANGELOG.md.
# Usage: sh dev/release.sh <version>  (e.g. sh dev/release.sh 0.2.0)
set -eu

if [ "$#" -ne 1 ]; then
    echo "usage: sh dev/release.sh <semver>" >&2
    exit 2
fi

VERSION="$1"
VERSION="${VERSION#v}"
DATE="$(date +%Y-%m-%d)"

case "$VERSION" in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *)
        echo "error: version '$VERSION' must look like X.Y.Z" >&2
        exit 2
        ;;
esac

# 1. Bump Cargo crate versions.
for manifest in crates/crucible-core/Cargo.toml crates/crucible/Cargo.toml; do
    sed -i -E "0,/^version = \"[^\"]+\"/s//version = \"${VERSION}\"/" "$manifest"
done

# 2. Prepend AppStream <release> entry if not already present.
METAINFO="packaging/flatpak/io.github.siddhj2206.crucible.metainfo.xml"
if ! grep -q "version=\"${VERSION}\"" "$METAINFO"; then
    python3 - "$METAINFO" "$VERSION" "$DATE" <<'PY'
import sys
path, version, date = sys.argv[1:4]
text = open(path, "r", encoding="utf-8").read()
marker = "  <releases>\n"
entry = (
    f'    <release version="{version}" date="{date}">\n'
    f'      <description>\n'
    f'        <p>Release v{version}. See CHANGELOG.md for details.</p>\n'
    f'      </description>\n'
    f'    </release>\n'
)
assert marker in text, f"missing <releases> in {path}"
open(path, "w", encoding="utf-8").write(text.replace(marker, marker + entry, 1))
PY
fi

# 3. Validate AppStream metadata if appstreamcli is installed.
if command -v appstreamcli >/dev/null 2>&1; then
    appstreamcli validate --no-net "$METAINFO"
fi

# 4. Regenerate CHANGELOG.md if git-cliff is installed.
if command -v git-cliff >/dev/null 2>&1; then
    git-cliff --tag "v${VERSION}" -o CHANGELOG.md
    echo "Updated CHANGELOG.md with git-cliff."
else
    echo "note: git-cliff not installed locally; CI will still generate release notes from cliff.toml."
fi

# 5. Refresh Cargo.lock.
cargo metadata --format-version 1 >/dev/null

echo ""
echo "Prepared release v${VERSION}. Next steps:"
echo "  git diff"
echo "  mise run check"
echo "  git commit -am \"chore: release v${VERSION}\""
echo "  git tag -a \"v${VERSION}\" -m \"v${VERSION}\""
echo "  git push origin main --tags"
