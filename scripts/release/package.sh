#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"
dist_dir="${LUMACLIP_DIST_DIR:-$repo_root/dist}"
version="${LUMACLIP_VERSION:-$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$repo_root/crates/gpui-shell/Cargo.toml" | head -n 1)}"
os_name="${LUMACLIP_OS:-$(uname -s | tr '[:upper:]' '[:lower:]')}"
arch_name="${LUMACLIP_ARCH:-$(uname -m)}"
stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-package.XXXXXX")"

cleanup() {
  rm -rf "$stage_dir"
}
trap cleanup EXIT

cd "$repo_root"
cargo build --release --workspace --all-features --locked

binary_paths=()
while IFS= read -r path; do
  binary_paths+=("$path")
done < <(
  find "$target_dir/release" -maxdepth 1 -type f \
    \( -name 'lumaclip-native' -o -name 'lumaclip-native.exe' \) \
    ! -name '*.d' ! -name '*.rlib' ! -name '*.rmeta' -print | sort
)

if ((${#binary_paths[@]} == 0)); then
  echo "没有找到 LumaClip 可执行文件；请先提供 lumaclip-native binary target。" >&2
  exit 2
fi

mkdir -p "$stage_dir/bin" "$stage_dir/docs"
for binary in "${binary_paths[@]}"; do
  cp "$binary" "$stage_dir/bin/"
done
cp "$repo_root/README.md" "$repo_root/LICENSE-MIT" "$repo_root/LICENSE-APACHE" "$stage_dir/"
cp "$repo_root/docs/release.md" "$repo_root/docs/platform-capabilities.md" "$stage_dir/docs/"
if [[ "$os_name" == "linux" ]]; then
  mkdir -p "$stage_dir/share/applications"
  cp "$repo_root/packaging/linux/org.lumaclip.LumaClip.desktop" "$stage_dir/share/applications/"
fi

mkdir -p "$dist_dir"
archive="$dist_dir/lumaclip-${version}-${os_name}-${arch_name}.tar.gz"
tar -C "$stage_dir" -czf "$archive" .
if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$archive" > "$archive.sha256"
else
  shasum -a 256 "$archive" > "$archive.sha256"
fi
echo "$archive"
