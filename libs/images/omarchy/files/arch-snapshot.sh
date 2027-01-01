#!/bin/sh
# Usage: arch-snapshot.sh PACKAGE...
# Prints the Arch Linux Archive day (YYYY/MM/DD) whose core and extra, together
# with Omarchy's edge repo, can install PACKAGE... (what the Dockerfile
# installs, cua-hyprland-plugin included).
#
# Omarchy's edge repo (pkgs.omarchy.org/edge) has no snapshots, and its
# packages only install next to the Arch packages they were built against. They
# say so in three ways: exact versions (hyprland=0.56.2-4), ranges
# (aquamarine>=0.16.0) and sonames (libhyprgraphics.so=8-64). So each day's
# databases are resolved the way pacman does it: every dependency of every
# package in the closure needs a package or a %PROVIDES% entry that satisfies it.
#
# Days are tried newest first, from the day after the newest Omarchy build in
# the closure to two weeks before the plugin's build. The day after, because
# the archive takes one snapshot a day (around 12:40 UTC): a package built that
# afternoon can need an Arch package that is only in the next day's snapshot.
# Until that snapshot exists no day fits, and this fails and names what is
# missing. Nothing here is rolling: the result is a dated archive snapshot, and
# packages stay signature-checked by pacman.
set -eu
export LC_ALL=C

[ "$#" -gt 0 ] || { echo "usage: arch-snapshot.sh PACKAGE..." >&2; exit 2; }
edge=https://pkgs.omarchy.org/edge/x86_64
archive=https://archive.archlinux.org/repos
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# resolve MODE PACKAGES DESC...: walks the dependency closure of PACKAGES over
# the desc files, given in pacman.conf repository order.
#   missing  prints each dependency nothing satisfies, and what requires it
#   newest   prints the newest %BUILDDATE% in the closure
# One awk pass, no process per package: fast even under qemu-user.
resolve() {
    mode=$1 roots=$2
    shift 2
    awk -v mode="$mode" -v roots="$roots" '
    # alpm_pkg_vercmp: -1, 0 or 1. A missing pkgrel on either side is ignored.
    function vercmp(a, b,    ea, eb, ra, rb, c) {
        ea = eb = "0"; ra = rb = ""
        if (match(a, /^[0-9]+:/)) { ea = substr(a, 1, RLENGTH - 1); a = substr(a, RLENGTH + 1) }
        if (match(b, /^[0-9]+:/)) { eb = substr(b, 1, RLENGTH - 1); b = substr(b, RLENGTH + 1) }
        if (match(a, /-[^-]*$/)) { ra = substr(a, RSTART + 1); a = substr(a, 1, RSTART - 1) }
        if (match(b, /-[^-]*$/)) { rb = substr(b, RSTART + 1); b = substr(b, 1, RSTART - 1) }
        if ((c = segcmp(ea, eb)) != 0) return c
        if ((c = segcmp(a, b)) != 0) return c
        return (ra != "" && rb != "") ? segcmp(ra, rb) : 0
    }
    function segcmp(a, b,    la, lb, num, sa, sb) {
        if (a "" == b "") return 0
        while (a != "" && b != "") {
            match(a, /^[^A-Za-z0-9]*/); la = RLENGTH; a = substr(a, la + 1)
            match(b, /^[^A-Za-z0-9]*/); lb = RLENGTH; b = substr(b, lb + 1)
            if (a == "" || b == "") break
            if (la != lb) return la < lb ? -1 : 1
            num = a ~ /^[0-9]/
            if (num) { match(a, /^[0-9]+/) } else { match(a, /^[A-Za-z]+/) }
            sa = substr(a, 1, RLENGTH); a = substr(a, RLENGTH + 1)
            if (num) { match(b, /^[0-9]+/) } else { match(b, /^[A-Za-z]+/) }
            if (RLENGTH < 1) return num ? 1 : -1
            sb = substr(b, 1, RLENGTH); b = substr(b, RLENGTH + 1)
            if (num) {
                sub(/^0+/, "", sa); sub(/^0+/, "", sb)
                if (length(sa) != length(sb)) return length(sa) < length(sb) ? -1 : 1
            }
            if (sa "" != sb "") return (sa "" < sb "") ? -1 : 1
        }
        if (a == "" && b == "") return 0
        return ((a == "" && b !~ /^[A-Za-z]/) || a ~ /^[A-Za-z]/) ? -1 : 1
    }
    # Splits "name>=1.2" into dn, op and dv ("name" alone: op and dv empty).
    function split_dep(dep) {
        op = dv = ""; dn = dep
        if (match(dep, /[<>=]+/)) {
            dn = substr(dep, 1, RSTART - 1); op = substr(dep, RSTART, RLENGTH); dv = substr(dep, RSTART + RLENGTH)
        }
    }
    # Does version "have" meet op and dv? An unversioned provide ("") only
    # meets an unversioned dependency.
    function meets(have,    c) {
        if (op == "") return 1
        if (have == "") return 0
        c = vercmp(have, dv)
        return (c == 0 && op ~ /=/) || (c < 0 && op ~ /</) || (c > 0 && op ~ />/)
    }
    function pick(p) { if (!(p in picked)) { picked[p] = 1; queue[++tail] = p } }
    # Like pacman: a package already in the transaction, then a package of that
    # name in repository order, then the first one that provides it.
    function find(dep,    i, k, l, p, chosen) {
        split_dep(dep)
        for (chosen = 1; chosen >= 0; chosen--) {
            k = split(named[dn], l, " ")
            for (i = 1; i <= k; i++) if (((l[i] + 0) in picked) == chosen && meets(ver[l[i] + 0])) return l[i] + 0
            k = split(provided[dn], l, " ")
            for (i = 1; i <= k; i++) {
                p = l[i]; sub(/:.*/, "", p)
                if (((p + 0) in picked) == chosen && meets(substr(l[i], length(p) + 2))) return p + 0
            }
        }
        return 0
    }
    /^%[A-Z0-9]+%$/ { field = $0; next }
    $0 == "" { next }
    field == "%NAME%" { n++; name[n] = $0; named[$0] = named[$0] " " n }
    field == "%VERSION%" { ver[n] = $0 }
    field == "%BUILDDATE%" { built[n] = $0 + 0 }
    field == "%DEPENDS%" { deps[n] = deps[n] " " $0 }
    field == "%PROVIDES%" { split_dep($0); provided[dn] = provided[dn] " " n ":" dv }
    END {
        k = split(roots, l, " ")
        for (i = 1; i <= k; i++) {
            if ((p = find(l[i])) != 0) pick(p)
            else if (mode == "missing") print l[i]
        }
        while (head < tail) {
            q = queue[++head]
            if (built[q] > newest) newest = built[q]
            k = split(deps[q], l, " ")
            for (i = 1; i <= k; i++) {
                if ((p = find(l[i])) != 0) pick(p)
                else if (mode == "missing") print l[i] " (required by " name[q] " " ver[q] ")"
            }
        }
        if (mode == "newest") print newest + 0
    }' "$@"
}

descs() { bsdtar -xOf "$1" '*/desc'; } # every desc file in a repo database

curl -fsSL --retry 5 --retry-all-errors --retry-delay 2 -o "$work/omarchy.db" "$edge/omarchy.db"
descs "$work/omarchy.db" >"$work/omarchy"
plugin=$(awk '/^%NAME%$/{getline; n=$0} /^%BUILDDATE%$/{getline; if (n == "cua-hyprland-plugin") {print; exit}}' "$work/omarchy")
[ -n "$plugin" ] || { echo "cua-hyprland-plugin is not in $edge" >&2; exit 1; }
newest=$(resolve newest "$*" "$work/omarchy")
[ "$newest" -ge "$plugin" ] || newest=$plugin

at=$((newest + 86400))
while [ "$at" -ge "$((plugin - 14 * 86400))" ]; do
    date=$(date -u -d "@$at" +%Y/%m/%d)
    at=$((at - 86400))
    ok=1
    for repo in core extra; do
        if ! curl -fsSL --retry 3 -o "$work/$repo.db" "$archive/$date/$repo/os/x86_64/$repo.db" 2>"$work/err"; then
            echo "$date: no $repo snapshot: $(cat "$work/err")" >&2
            ok=0
            break
        fi
        descs "$work/$repo.db" >"$work/$repo"
    done
    [ "$ok" = 1 ] || continue
    missing=$(resolve missing "$*" "$work/omarchy" "$work/core" "$work/extra")
    if [ -z "$missing" ]; then
        echo "$date"
        exit 0
    fi
    echo "$date: unsatisfied: $(echo "$missing" | sort -u | tr '\n' ';')" >&2
done
echo "no Arch archive day satisfies Omarchy edge as it is now (reasons per day above)." >&2
echo "If a missing dependency entered Arch after the last snapshot, the next daily one (around 12:40 UTC) has it." >&2
exit 1
