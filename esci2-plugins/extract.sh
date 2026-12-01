#!/usr/bin/env bash
# Extract Epson's proprietary image-processing plugins from YOUR OWN copy of
# the epsonscan2 Linux bundle, for optional use by the esci2-rs tools (esci2-scan, esci2-daemon).
#
# Nothing proprietary lives in this repository or in the container image:
# the files are licensed under the EPSON END USER SOFTWARE LICENSE AGREEMENT
# (no redistribution, use only with Epson hardware). Download the bundle
# yourself from https://support.epson.net/linux/en/epsonscan2.php.
#
# usage: extract.sh [--accept-eula] [--dest DIR | --volume[=NAME]] [--force] INPUT...
#   INPUT  any mix of: an epsonscan2-bundle-*.tar.gz, epsonscan2*.deb/.rpm
#          packages, an unpacked tree, or an installed system (e.g. / when
#          epsonscan2 + its non-free plugin are installed). Files are found
#          by name, not by package layout, so future releases should keep
#          working as long as the plugins themselves keep their names.
#          The core epsonscan2 package/install provides the per-model .dti.
#   --dest default: ${XDG_DATA_HOME:-~/.local/share}/esci2/epson-plugins
#   --volume  write into the Podman volume NAME (default esci2_plugins)
#          instead of a directory, for the esci2-daemon container
#          (mounted read-only at /plugins by esci2-container/esci2-daemon.container).
#          The files are staged and self-tested on the host, then imported.
#   --force   replace existing plugins (with --volume: remove and recreate
#          the volume; stop the container first)
#
# After copying, dtrplugin is run once on a synthetic page as a self-test.
#
# Resulting layout (all paths relocatable unless noted):
#   DEST/bin/       dtrplugin ddeplugin pdfplugin fitplugin + their .so/.prm
#   DEST/models/    <MODEL>/<MODEL>.dti|.imp2 (from the core package)
#   DEST/ocr/lib/   OCR engine libraries
#   DEST/ocr/dic/   OCR dictionaries (the engine hard-codes
#                   /usr/share/epsonscan2-ocr/ocr — bind-mount DEST/ocr there)
#   DEST/ocr/ocr-engine-getrotate
#   DEST/obr/       libbarcoderecognizer.so
#   DEST/COPYING.EPSON, DEST/MANIFEST
set -euo pipefail

die() { echo "extract.sh: $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1; }

dest="${XDG_DATA_HOME:-$HOME/.local/share}/esci2/epson-plugins"
volume="" accept=0 force=0 inputs=()
while (($#)); do
    case "$1" in
        --accept-eula) accept=1 ;;
        --dest) dest="${2:?--dest needs a directory}"; shift ;;
        --force) force=1 ;;
        --volume) volume=esci2_plugins ;;
        --volume=*) volume="${1#--volume=}"; [[ -n "$volume" ]] || die "--volume= needs a name" ;;
        -h|--help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
        -*) die "unknown option $1" ;;
        *) inputs+=("$1") ;;
    esac
    shift
done
((${#inputs[@]})) || die "no input given (try --help)"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# --volume: check the target volume up front, then stage into $work.
if [[ -n "$volume" ]]; then
    need podman || die "--volume needs podman"
    if podman volume exists "$volume"; then
        if ((force)); then
            :
        elif podman volume export "$volume" 2>/dev/null | tar t 2>/dev/null | grep -x '\(\./\)\{0,1\}MANIFEST' >/dev/null; then
            die "volume $volume already holds plugins (use --force to replace)"
        fi
    fi
    dest="$work/volume"
fi

# Unpack one archive (tar.gz bundle, .deb or .rpm) into a directory.
unpack() {
    local f="$1" out="$2"
    mkdir -p "$out"
    case "$f" in
        *.tar.gz|*.tgz) tar xzf "$f" -C "$out" ;;
        *.deb)
            if need bsdtar; then
                (cd "$out" && bsdtar xf "$f" && bsdtar xf data.tar.* && rm -f data.tar.* control.tar.* debian-binary)
            elif need ar; then
                (cd "$out" && ar x "$f" && tar xf data.tar.* && rm -f data.tar.* control.tar.* debian-binary)
            else die "need bsdtar (libarchive) or ar to unpack $f"; fi ;;
        *.rpm)
            if need bsdtar; then bsdtar xf "$f" -C "$out"
            elif need rpm2cpio && need cpio; then (cd "$out" && rpm2cpio "$f" | cpio -idm --quiet)
            else die "need bsdtar or rpm2cpio+cpio to unpack $f"; fi ;;
        *) die "don't know how to unpack $f" ;;
    esac
}

# Search roots: archives are unpacked into $work, directories are searched in place.
roots=() plugin_ver="" core_ver=""
pkgver() { # epsonscan2-non-free-plugin_1.0.0.7-1_amd64.deb → 1.0.0.7-1
    sed -E 's/^epsonscan2(-non-free-plugin)?[-_]([0-9][0-9.]*-[0-9]+).*/\2/' <<<"$1"
}
add_pkg() {
    local b; b=$(basename "$1")
    case "$b" in
        epsonscan2-non-free-plugin*) plugin_ver=$(pkgver "$b") ;;
        epsonscan2[-_]*) core_ver=$(pkgver "$b") ;;
        *) echo "skipping $b (not an epsonscan2 package)" >&2; return ;;
    esac
    echo "unpacking $b"
    unpack "$1" "$work/root"
    roots+=("$work/root")
}
for i in "${inputs[@]}"; do
    [[ -e "$i" ]] || die "$i: not found"
    i=$(realpath "$i")
    if [[ -d "$i" ]]; then
        echo "searching $i"
        roots+=("$i")
    else
        case "$i" in
            *.tar.gz|*.tgz)
                d="$work/bundle-$(basename "$i")"; unpack "$i" "$d"
                while IFS= read -r p; do add_pkg "$p"; done < <(find "$d" -type f \( -name '*.deb' -o -name '*.rpm' \) | sort) ;;
            *) add_pkg "$i" ;;
        esac
    fi
done
((${#roots[@]})) || die "nothing to search"

# Locate the pieces by name, whatever the layout (/usr/lib, /usr/lib/<triplet>,
# lib64, an AUR install, an unpacked tree …). Installed systems are searched
# shallowly and without pseudo/user filesystems.
first() (
    set +o pipefail # head closes the pipe early
    find "${roots[@]}" -maxdepth 8 \( -path '*/proc' -o -path '*/sys' -o -path '*/dev' -o -path '*/run' \
        -o -path '*/home' -o -path '*/tmp' -o -path '*/var' -o -path '*/snap' \) -prune -o "$@" -print 2>/dev/null | head -n1
)
dtr=$(first -type f -name dtrplugin)
[[ -n "$dtr" ]] || die "dtrplugin not found (need the epsonscan2-non-free-plugin package or install)"
nfe=$(dirname "$dtr")
[[ -f "$nfe/libesdtr.so" ]] || die "libesdtr.so not next to $dtr"
ocrlib=$(first -type f -name 'libocr-ocrsys.so*'); ocrlib=${ocrlib:+$(dirname "$ocrlib")}
ocrdic=$(first -type f -name '*.ptn' -path '*epsonscan2-ocr*'); ocrdic=${ocrdic:+$(dirname "$(dirname "$ocrdic")")}
getrot=$(first -type f -name 'ocr-engine-getrotate')
obr=$(first -type f -name 'libbarcoderecognizer.so')
models=$(first -type f -name '*.dti' -path '*/Models/*'); models=${models:+$(dirname "$(dirname "$models")")}
license=$(first -type f -name 'COPYING.EPSON')
# Versions: package names, else the installed doc directory names.
[[ -n "$plugin_ver" ]] || plugin_ver=$(first -type d -name 'epsonscan2-non-free-plugin-[0-9]*' | sed -E 's/.*plugin-//')
[[ -n "$core_ver" ]] || core_ver=$(first -type d -path '*/doc/*' -name 'epsonscan2-[0-9]*' | sed -E 's/.*epsonscan2-//')

# Licence: the user must agree to Epson's terms before we copy anything.
if ((!accept)); then
    echo
    echo "These files are licensed under the EPSON END USER SOFTWARE LICENSE AGREEMENT:"
    echo "  - use only with your Epson scanner, no redistribution"
    echo "  - full text: ${license:-COPYING.EPSON in the plugin package} (copied to $dest)"
    if [[ -t 0 ]]; then
        read -r -p "Do you accept the Epson licence agreement? [y/N] " a
        [[ "$a" == [yY]* ]] || die "licence not accepted; nothing extracted"
    else
        die "re-run with --accept-eula to accept Epson's licence agreement"
    fi
fi

# Architecture sanity check: plugins are executed natively.
machine=$(LC_ALL=C readelf -h "$nfe/dtrplugin" 2>/dev/null | awk -F: '/Machine/{gsub(/^ +/,"",$2); print $2}')
case "$(uname -m):$machine" in
    x86_64:*X86-64*|i?86:*80386*|aarch64:*AArch64*|armv7l:*ARM*) ;;
    *) echo "warning: plugins are '$machine' but this host is $(uname -m); they will not run here" >&2 ;;
esac

if [[ -e "$dest" ]]; then
    ((force)) || [[ ! -f "$dest/MANIFEST" ]] || die "$dest already holds plugins (use --force to replace)"
    rm -rf "$dest"
fi
mkdir -p "$dest"/{bin,ocr/lib,obr,models}

# Every image plugin + its libraries/parameter files; not the network/USB helpers.
shopt -s nullglob
for f in "$nfe"/*plugin "$nfe"/*.so "$nfe"/*.so.* "$nfe"/*.prm; do cp -a "$f" "$dest/bin/"; done
shopt -u nullglob
[[ -n "$ocrlib" ]] && cp -a "$ocrlib"/. "$dest/ocr/lib/"
[[ -n "$ocrdic" ]] && cp -a "$ocrdic"/. "$dest/ocr/"
[[ -n "$getrot" ]] && cp -a "$getrot" "$dest/ocr/"
[[ -n "$obr" ]] && cp -a "$obr" "$dest/obr/"
if [[ -n "$models" ]]; then
    for m in "$models"/*/; do
        n=$(basename "$m")
        shopt -s nullglob; f=("$m"*.dti "$m"*.imp2); shopt -u nullglob
        ((${#f[@]})) || continue
        mkdir -p "$dest/models/$n"; cp -a "${f[@]}" "$dest/models/$n/"
        # index.tsv: "ES0180<TAB>DS-80W|…" from the model's ESProductName list
        names=$(cat "$m"ALL/*.json 2>/dev/null | tr -d '\n\t\r' \
            | sed -n 's/.*"ESProductName": *{ *"array_str": *\[\([^]]*\)\].*/\1/p' \
            | tr -d '"' | sed 's/ *, */|/g; s/^ *//; s/ *$//' || true)
        [[ -n "$names" ]] && printf '%s\t%s\n' "$n" "$names" >> "$dest/models/index.tsv"
    done
else
    echo "note: core epsonscan2 package not given; no per-model .dti files (needed by dtrplugin)" >&2
fi
[[ -n "$license" ]] && cp -a "$license" "$dest/"

{
    echo "# esci2 epson-plugins, extracted $(date -u +%FT%TZ)"
    echo "plugin_version=${plugin_ver:-unknown}"
    echo "core_version=${core_ver:-unknown}"
    echo "arch=$machine"
    echo "ocr_dictionaries=$([[ -n "$ocrdic" ]] && echo "ocr/ (engine expects /usr/share/epsonscan2-ocr/ocr)" || echo none)"
    echo "# sha256"
    (cd "$dest" && find . -type f ! -name MANIFEST ! -path './models/*' ! -path './ocr/dic/*' -printf '%P\n' | sort | xargs sha256sum)
} > "$dest/MANIFEST"

# Self-test: a plain white 850x1100 page must come back as blank (10) or not
# blank (11) — anything else means the plugin interface changed or won't run.
selftest="untested (no model files)"
dti=$(find "$dest/models" -name '*.dti' 2>/dev/null | sort | sed -n 1p)
[[ -f "$dest/models/ES0180/ES0180.dti" ]] && dti="$dest/models/ES0180/ES0180.dti"
if [[ -n "$dti" ]]; then
    page="$work/selftest.raw"
    head -c $((850 * 1100)) /dev/zero | tr '\0' '\377' > "$page"
    id=$(basename "$dti" .dti); id=$((16#${id#ES}))
    set +e
    "$dest/bin/dtrplugin" "$id" "$dti" 1 0 0 0 0 0 "$page" 850 1100 1 8 100 none 10 "$dest/bin/libesdtr.so" </dev/null >/dev/null 2>&1
    rc=$?
    set -e
    case $rc in
        10|11) selftest="ok (blank-page check answered $rc)" ;;
        *) selftest="FAILED (exit $rc): the plugin interface may have changed, or the binaries can't run here" ;;
    esac
fi
echo "selftest=$selftest" >> "$dest/MANIFEST"

where=$dest
if [[ -n "$volume" ]]; then
    [[ $selftest == ok* || $selftest == untested* ]] || die "self-test $selftest; volume $volume left unchanged"
    if podman volume exists "$volume"; then
        podman volume rm "$volume" >/dev/null \
            || die "can't replace volume $volume (in use? systemctl --user stop esci2-daemon)"
    fi
    podman volume create "$volume" >/dev/null
    tar -C "$dest" --owner=0 --group=0 -cf - . | podman volume import "$volume" -
    where="podman volume $volume (mount it read-only at /plugins)"
fi

echo
echo "plugins ${plugin_ver:-(unknown version)} extracted to $where"
printf '  %-10s %s\n' bin "$(ls "$dest/bin" | tr '\n' ' ')"
printf '  %-10s %s model files\n' models "$(find "$dest/models" -type f | wc -l)"
printf '  %-10s %s\n' ocr "$([[ -n "$getrot" ]] && echo yes || echo no)" obr "$([[ -n "$obr" ]] && echo yes || echo no)"
printf '  %-10s %s\n' selftest "$selftest"
[[ $selftest == ok* || $selftest == untested* ]] || exit 1
