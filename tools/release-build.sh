#!/usr/bin/env bash
# Builds ba and ba-daemon in release mode against the lib in BAKU_LIB_DIR, stamped with
# RELEASE_VERSION (BAKU_VERSION), and packs them with the lib as one prefix:
#
#   bin/ba, bin/ba-daemon    executables; they find the lib in ../lib ($ORIGIN/../lib on Linux,
#                            @loader_path/../lib on macOS), wherever the prefix is unpacked
#   lib/                     the lib tree: libbaku, Blender's libraries in lib/lib and
#                            its data dir (5.3/: Python, scripts, Cycles kernels)
#   skills/baku/             the agent skill (.opencode/skills/baku), which the README's setup
#                            has agents copy
#
# into <out>/baku-<version>-<platform>.tar.zst (Linux) or .tar.xz (macOS, whose tar reads no zstd).
# It refuses the package when any executable or library in it searches an absolute directory for
# libraries, when (Linux) one needs a newer glibc or libstdc++ than RHEL 8's (Blender's own floor:
# glibc 2.28), when the skill is missing, or when the packed `ba --version`, run from a copy
# elsewhere, doesn't name the version. The release workflow runs it; it also works locally.
#
# usage: tools/release-build.sh <out>
# Environment: RELEASE_VERSION, PLATFORM (linux-x64 or darwin-arm64), BAKU_LIB_DIR.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
[ $# -eq 1 ] || { echo "usage: $0 <out>" >&2; exit 2; }
out=$1
v=${RELEASE_VERSION:?set RELEASE_VERSION}
platform=${PLATFORM:?set PLATFORM}
lib=${BAKU_LIB_DIR:?set BAKU_LIB_DIR}
die() { echo "release-build: $*" >&2; exit 1; }
case "$platform" in
  linux-x64) [ "$(uname -s)-$(uname -m)" = Linux-x86_64 ] || die "build $platform on Linux x86_64"; ext=tar.zst ;;
  darwin-arm64) [ "$(uname -s)" = Darwin ] || die "build $platform on macOS"; ext=tar.xz ;;
  *) die "unknown platform $platform" ;;
esac
name="baku-$v-$platform"

# The version ba --version and the daemon report: BAKU_VERSION at build time, so the tree stays
# as committed and the commit stamp clean.
cd "$root"
BAKU_VERSION="$v" cargo build --release --locked -p ba-cli -p ba-daemon
target="${CARGO_TARGET_DIR:-$root/target}/release"

# ---- Package ----------------------------------------------------------------------------------
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
pkg="$stage/$name"
mkdir -p "$pkg/bin" "$pkg/lib"
cp "$target/ba" "$target/ba-daemon" "$pkg/bin/"
cp -a "$lib/." "$pkg/lib/"
# What Blender's install puts beside a blender executable this package doesn't have, and the
# header only builds use.
rm -rf "$pkg/lib/include" "$pkg/lib/blender-launcher" "$pkg/lib/blender.desktop" \
  "$pkg/lib/blender.svg" "$pkg/lib/blender-symbolic.svg" "$pkg/lib/blender-system-info.sh" \
  "$pkg/lib/blender-thumbnailer"
cp LICENSE "$pkg/LICENSE"
# The agent skill the README's setup points at (~/.local/share/baku/skills/baku).
mkdir -p "$pkg/skills"
cp -R .opencode/skills/baku "$pkg/skills/baku"

# ---- Gates ------------------------------------------------------------------------------------
bad=""
[ -s "$pkg/skills/baku/SKILL.md" ] || bad="$bad\nno skills/baku/SKILL.md"
# Links stay inside the package (a repeated local install can leave absolute self-links).
while IFS= read -r link; do
  case "$(readlink "$link")" in /* | *..*) bad="$bad
${link#"$pkg/"} links to $(readlink "$link")" ;; esac
done < <(find "$pkg" -type l)
if [ "$platform" = linux-x64 ]; then
  newest() { tr ' ' '\n' | { grep -o "^$1[0-9.]*[0-9]" || true; } | sed "s/^$1//" | sort -uV | tail -1; }
  newer() { [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | tail -1)" != "$2" ]; }
  elves=0
  while IFS= read -r file; do
    readelf -h "$file" > /dev/null 2>&1 || continue
    elves=$((elves + 1))
    rel=${file#"$pkg/"}
    # Every search path must be relative to the file itself.
    paths="$(readelf -d "$file" | sed -n 's/.*(\(RUNPATH\|RPATH\)).*\[\(.*\)\]/\2/p' | tr ':' '\n')"
    while IFS= read -r p; do
      case "$p" in "" | '$ORIGIN' | '$ORIGIN/'*) ;; *) bad="$bad\n$rel searches $p" ;; esac
    done <<< "$paths"
    symbols="$({ objdump -T "$file" 2>/dev/null || true; } | awk '{ for (i = 1; i <= NF; i++) if ($i ~ /^\(?GLIBC/) print $i }' | tr -d '()' | tr '\n' ' ')"
    glibc="$(newest GLIBC_ <<< "$symbols")"
    glibcxx="$(newest GLIBCXX_ <<< "$symbols")"
    if [ -n "$glibc" ] && newer "$glibc" 2.28; then bad="$bad\n$rel needs GLIBC_$glibc (floor 2.28)"; fi
    if [ -n "$glibcxx" ] && newer "$glibcxx" 3.4.25; then bad="$bad\n$rel needs GLIBCXX_$glibcxx (floor 3.4.25)"; fi
  done < <(find "$pkg" -type f)
  echo "Checked $elves ELF files: search paths relative, glibc 2.28 and libstdc++ 3.4.25 at most."
  # Cycles on NVIDIA and AMD GPUs needs the official kernels (build-blender.sh installs them).
  kernels="$pkg/lib/5.3/scripts/addons_core/cycles/lib"
  for pattern in 'kernel_sm_*.cubin.zst' 'kernel_compute_*.ptx.zst' 'kernel_optix*.ptx.zst' 'kernel_gfx*.fatbin.zst'; do
    compgen -G "$kernels/$pattern" > /dev/null || bad="$bad
no Cycles kernels $pattern in lib/5.3/scripts/addons_core/cycles/lib"
  done
  echo "Cycles kernels: $(find "$kernels" -name 'kernel_*' -type f | wc -l) files."
  readelf -d "$pkg/bin/ba-daemon" | grep -E 'RUNPATH|RPATH|NEEDED.*blender' || true
else
  machos=0
  while IFS= read -r file; do
    case "$(file -b "$file")" in *Mach-O*) ;; *) continue ;; esac
    machos=$((machos + 1))
    rel=${file#"$pkg/"}
    while IFS= read -r p; do
      case "$p" in "" | @loader_path | @loader_path/* | @executable_path | @executable_path/*) ;; *) bad="$bad\n$rel searches $p" ;; esac
    done < <(otool -l "$file" | awk '/cmd LC_RPATH/ { r = 1 } r && /path / { print $2; r = 0 }')
    # Libraries come from the system or from the package itself.
    while IFS= read -r dep; do
      case "$dep" in /usr/lib/* | /System/* | @rpath/* | @loader_path/* | @executable_path/*) ;; *) bad="$bad\n$rel links $dep" ;; esac
    done < <(otool -L "$file" | tail -n +2 | awk '{ print $1 }')
  done < <(find "$pkg" -type f)
  echo "Checked $machos Mach-O files: search paths relative, links only the system and the package."
  otool -l "$pkg/bin/ba-daemon" | grep -A2 LC_RPATH || true
fi
[ -z "$bad" ] || die "the package isn't relocatable or portable:$(printf '%b' "$bad" | head -40)"

# The packed ba, run from a copy at another path.
moved="$stage/moved"
mkdir "$moved"
cp -a "$pkg" "$moved/"
reported="$("$moved/$name/bin/ba" --version)"
echo "$reported"
case "$reported" in "ba $v "*) ;; *) die "ba --version says '$reported', not ba $v" ;; esac

# ---- Archive ----------------------------------------------------------------------------------
mkdir -p "$out"
if [ "$ext" = tar.zst ]; then
  tar -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner -cf - "$name" |
    zstd -19 -T0 -q -o "$out/$name.$ext"
else
  COPYFILE_DISABLE=1 tar -C "$stage" --uid 0 --gid 0 --options xz:compression-level=9,xz:threads=0 -cJf "$out/$name.$ext" "$name"
fi
echo "$out/$name.$ext: $(du -h "$out/$name.$ext" | cut -f1) ($(du -sh "$pkg" | cut -f1) unpacked)"