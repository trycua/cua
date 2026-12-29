# syntax=docker/dockerfile:1.7
# omarchy: Omarchy (edge channel) on Arch Linux, with Omarchy's own
# cua-driver packages and cua-spacesd, for the Cua SDK, CLI and Spaces.
#
# What Omarchy edge ships for computer use (pkgs.omarchy.org/edge):
#   cua-driver-bin        /usr/bin/cua-driver (Cua Driver, repackaged by
#                         Omarchy; `update --apply` defers to pacman)
#   cua-hyprland-plugin   /usr/lib/cua/hyprland/cua-hyprland-plugin.so, the
#                         compositor plugin behind OS-level input: two agent
#                         seats (Cua-Agent, Cua-Agent-2) inside Hyprland,
#                         reached over $XDG_RUNTIME_DIR/hypr/<sig>/cua-input-v3*.sock
# Neither package enables itself. files/cua.lua turns them on the way
# omacom/omarchy#11342 ("Add Cua to Install > AI") does: the plugin is loaded
# at Hyprland start with plugin:cua:enabled, and CUA_DRIVER_RS_ENABLE_WAYLAND=1
# is in the session environment.
#
# This file builds the guest tree only. Hyprland needs a DRM/GBM device, which
# docker and gVisor do not provide, so there is no container variant: the tree
# is turned into a VM disk by omarchy/vm.Dockerfile + common/disk-builder
# (`cua image build libs/images/omarchy`), published as <repo>:<tag>-disk.
#
# Build context: libs/images. amd64 only (Omarchy and its packages are x86_64).
#   CUA_SPACESD_SOURCE local|release|none, as in libs/images/linux. A release
#                      other than the default needs its CUA_SPACESD_SHA256.
#   OMARCHY_PACKAGES   desktop (default: the Omarchy desktop without the
#                      heavyweight apps) | full (omarchy-base.packages).
ARG ARCH_BASE=archlinux:base-20260920.0.596911@sha256:f3691b4dde62ba4c4b6f0ae2c1fbf28e8c0c8c4b9a35c7e06dc1f70e21aa29f6
FROM ${ARCH_BASE} AS rootfs

ARG TARGETARCH
ARG CUA_SPACESD_SOURCE=local
ARG CUA_SPACESD_VERSION=0.1.0
ARG CUA_SPACESD_SHA256=
# The default release and the sha256 of its x86_64 archive (SHA256SUMS of
# cua-spacesd-v0.1.0, whose Sigstore signature was checked).
ARG CUA_SPACESD_DEFAULT_VERSION=0.1.0
ARG CUA_SPACESD_DEFAULT_SHA256_AMD64=d149f36cbc8a453794700d4ba4377eacfe2e9275cdced63719de3a7818dfb820
ARG CUA_SPACESD_RELEASE_URL=https://github.com/trycua/cua/releases/download/cua-spacesd-v{version}/cua-spacesd-linux-{arch}.tar.gz
ARG OMARCHY_PACKAGES=desktop
ARG OMARCHY_KEYRING=omarchy-keyring-20251027-1-any.pkg.tar.zst
ARG OMARCHY_KEYRING_SHA256=9f45936fb1e0a13c6a7b5b15bcd27673465f8c51a8f68b8e1a6d46d586db588a
# ARCH_SNAPSHOT_DATE pins core, extra and multilib to an Arch Linux Archive
# day snapshot, https://archive.archlinux.org/repos/<date>/, for the build.
# cua-hyprland-plugin (Omarchy edge) pins the exact versions it was linked
# against (glibc, hyprland, aquamarine, libgcc, ...), and Arch moves past them:
# glibc went from 2.44+r24 to r50 on 2026-09-27, then the plugin was rebuilt
# against r50 on 2026-09-29. A fixed date broke both times. Omarchy's other
# builds are tied to Arch the same way, by soname: hyprland 0.57.2-32 needs
# libhyprgraphics.so=8-64, which Arch only shipped that same day, 2026-12-28.
# `auto` (the default) resolves the day from the packages this file installs
# (files/arch-snapshot.sh): the newest archive day that satisfies every
# dependency in their closure. A YYYY/MM/DD date pins that day; empty builds from
# mirror.omarchy.org. The Omarchy edge repo has no snapshots and is not
# pinned. The finished guest keeps Omarchy's own edge mirrorlist either way.
ARG ARCH_SNAPSHOT_DATE=auto
# Installed together with files/packages.desktop, and what `auto` resolves for.
ARG OMARCHY_EDGE_PACKAGES="omarchy-dev omarchy-settings-dev cua-driver-bin cua-hyprland-plugin"
# Package downloads. archive.archlinux.org is the only host that keeps old
# package versions (there is no public mirror of it we can rely on), and it is
# sometimes slow enough that pacman's built-in downloader gives up ("Operation
# too slow. Less than 1 bytes/sec transferred the last 10 seconds", a limit it
# hard-codes). Two measures, neither of which changes what is installed:
#   1. pacman downloads through curl (files/pacman-build-xfer.conf): resumable,
#      with a real stall timeout instead of 10 s.
#   2. /var/cache/pacman/pkg is a BuildKit cache mount (id omarchy-pacman-pkg),
#      seeded in CI from a GitHub Actions cache keyed by week
#      (scripts/images/omarchy-pkgcache.sh), so each package version is fetched
#      from the archive once, not once per run. pacman still checks every
#      cached file against the dated snapshot database and its signature.
ENV LANG=C.UTF-8 LC_ALL=C.UTF-8 TZ=Etc/UTC

RUN [ "$TARGETARCH" = amd64 ] || { echo "Omarchy is x86_64 only (got $TARGETARCH)" >&2; exit 1; }

# The Omarchy edge channel, exactly as `omarchy-channel-set edge` configures
# it (omarchy-settings: default/pacman/pacman-edge.conf + mirrorlist-edge),
# plus DisableSandbox/no CheckSpace for building under docker and qemu-user.
# The build-time mirrorlist is the ARCH_SNAPSHOT_DATE archive when set.
COPY omarchy/files/pacman-edge.conf /etc/pacman.conf
COPY omarchy/files/pacman-build-xfer.conf /tmp/pacman-build-xfer.conf
COPY omarchy/files/arch-snapshot.sh /tmp/arch-snapshot.sh
COPY omarchy/files/packages.desktop /tmp/packages.desktop
RUN --mount=type=cache,id=omarchy-pacman-pkg,target=/var/cache/pacman/pkg,sharing=locked \
    sed -i -e '/^DownloadUser = alpm$/d' -e '/^\[options\]/a Include = /tmp/pacman-build-xfer.conf' /etc/pacman.conf \
 && echo 'Server = https://mirror.omarchy.org/$repo/os/$arch' >/etc/pacman.d/mirrorlist.omarchy \
 && if [ "$ARCH_SNAPSHOT_DATE" = auto ]; then \
      ARCH_SNAPSHOT_DATE=$(sh /tmp/arch-snapshot.sh $OMARCHY_EDGE_PACKAGES $(grep -v '^#' /tmp/packages.desktop)) || exit 1; \
      echo "Arch archive day for Omarchy edge: $ARCH_SNAPSHOT_DATE"; fi \
 && rm -f /tmp/arch-snapshot.sh \
 && if [ -n "$ARCH_SNAPSHOT_DATE" ]; then \
      echo "Server = https://archive.archlinux.org/repos/$ARCH_SNAPSHOT_DATE/\$repo/os/\$arch" >/etc/pacman.d/mirrorlist; \
    else cp /etc/pacman.d/mirrorlist.omarchy /etc/pacman.d/mirrorlist; fi \
 && pacman-key --init \
 && pacman-key --populate archlinux \
 && pacman -Sy --noconfirm archlinux-keyring \
 && curl -fsSL --retry 5 --retry-all-errors --retry-delay 2 -o "/tmp/$OMARCHY_KEYRING" "https://pkgs.omarchy.org/edge/x86_64/$OMARCHY_KEYRING" \
 && curl -fsSL --retry 5 --retry-all-errors --retry-delay 2 -o "/tmp/$OMARCHY_KEYRING.sig" "https://pkgs.omarchy.org/edge/x86_64/$OMARCHY_KEYRING.sig" \
 && echo "$OMARCHY_KEYRING_SHA256  /tmp/$OMARCHY_KEYRING" | sha256sum -c - \
 && install -d /usr/share/pacman/keyrings \
 && for f in omarchy.gpg omarchy-trusted omarchy-revoked; do \
      bsdtar -xOf "/tmp/$OMARCHY_KEYRING" "usr/share/pacman/keyrings/$f" >"/usr/share/pacman/keyrings/$f"; done \
 && pacman-key --populate omarchy \
 && pacman-key --verify "/tmp/$OMARCHY_KEYRING.sig" "/tmp/$OMARCHY_KEYRING" \
 && rm /usr/share/pacman/keyrings/omarchy* \
 && pacman -U --noconfirm "/tmp/$OMARCHY_KEYRING" \
 && rm -f /tmp/omarchy-keyring*

# Omarchy edge (omarchy-dev + omarchy-settings-dev, what the edge channel
# installs) with its cua-driver packages, and the desktop set. qemu-user builds
# (amd64 on an arm64 host) occasionally fail a download or a hook; retry.
RUN --mount=type=cache,id=omarchy-pacman-pkg,target=/var/cache/pacman/pkg,sharing=locked \
    set -eu; \
    pacman -Syu --noconfirm; \
    pkgs="$OMARCHY_EDGE_PACKAGES $(grep -v '^#' /tmp/packages.desktop | xargs)"; \
    for attempt in 1 2 3; do pacman -S --noconfirm --needed $pkgs && break; \
      [ "$attempt" = 3 ] && exit 1; echo "pacman attempt $attempt failed; retrying" >&2; sleep 5; done; \
    if [ "$OMARCHY_PACKAGES" = full ]; then \
      pacman -S --noconfirm --needed $(sed 's/#.*//' /usr/share/omarchy/install/omarchy-base.packages | xargs); fi; \
    want="$(pacman -Qi cua-hyprland-plugin | awk -F': ' '/^Depends On/{print $2}' | tr -s ' ' '\n' | sed -n 's/^hyprland=//p')"; \
    have="$(pacman -Q hyprland | cut -d' ' -f2)"; \
    if [ -n "$want" ] && [ "$want" != "$have" ]; then \
      echo "ERROR: cua-hyprland-plugin pins hyprland=$want but hyprland $have is installed; the plugin must be rebuilt for the Hyprland build Omarchy ships." >&2; exit 1; fi; \
    pacman -Q omarchy-dev omarchy-settings-dev cua-driver-bin cua-hyprland-plugin hyprland; \
    test -x /usr/bin/cua-driver; test -f /usr/lib/cua/hyprland/cua-hyprland-plugin.so; \
    rm -f /tmp/packages.desktop; \
    sed -i -e '\#^Include = /tmp/pacman-build-xfer.conf#d' -e '/^ParallelDownloads = 5$/a DownloadUser = alpm' /etc/pacman.conf; rm -f /tmp/pacman-build-xfer.conf; \
    install -d /etc/cua-image; \
    cp /etc/pacman.d/mirrorlist /etc/cua-image/pacman-mirrorlist.build; \
    mv /etc/pacman.d/mirrorlist.omarchy /etc/pacman.d/mirrorlist

# CUA-1948: the compromised eMudhra intermediates. Arch's ca-certificates-mozilla
# 3.131.1-1 drops the roots they chain to; an older archive snapshot may not have
# it yet, so block them explicitly (a no-op once they are gone).
COPY omarchy/files/distrust-emudhra.sh /tmp/distrust-emudhra.sh
RUN sh /tmp/distrust-emudhra.sh && rm -f /tmp/distrust-emudhra.sh

# Stopgap (CUA-3107) until cua-hyprland-plugin is qualified for Hyprland 0.57:
# the plugin pins hyprland=0.56.2-4, but the Omarchy edge config (omarchy-dev,
# which has no old versions to pin) moved to 0.57 on 2026-11-01 and sets
# misc.bell_sound, a key 0.56 does not have. Hyprland 0.56 then rejects the
# whole hl.config block in looknfeel.lua (focus_on_activate, dwindle,
# cursor, ...) and shows a config-error bar over the desktop, and the doctor's
# grid fixture never shows in a screenshot. Drop only that key, and only while
# the installed Hyprland is older than 0.57.
RUN set -eu; \
    hv="$(pacman -Q hyprland | cut -d' ' -f2)"; \
    if [ "$(vercmp "$hv" 0.57.0)" -lt 0 ]; then \
      grep -rl 'bell_sound' /usr/share/omarchy/default/hypr | xargs -r sed -i '/^[[:space:]]*bell_sound[[:space:]]*=/d'; \
      if grep -rn 'bell_sound' /usr/share/omarchy/default/hypr; then echo "ERROR: misc.bell_sound is still set for Hyprland $hv" >&2; exit 1; fi; \
    fi

# The desktop user (uid 1000, like every libs/images desktop), seeded from
# Omarchy's /etc/skel and its unattended setup: the default theme applied
# headless, first-run and finalize marked done (they are interactive), and the
# screen kept awake. files/cua.lua is included last from hyprland.lua.
COPY omarchy/files/cua.lua /usr/share/cua/omarchy/cua.lua
COPY omarchy/files/uwsm-env /tmp/uwsm-env
RUN set -eu; \
    useradd -m -u 1000 -s /bin/bash -G wheel,video,input,audio cua; \
    install -d -o cua -g cua -m 0755 /volume; \
    passwd -l cua >/dev/null; \
    echo 'cua ALL=(ALL) NOPASSWD:ALL' >/etc/sudoers.d/90-cua; chmod 0440 /etc/sudoers.d/90-cua; \
    cp -a /etc/skel/. /home/cua/; \
    H=/home/cua; \
    install -d "$H/.config/uwsm" "$H/.local/state/omarchy/done" "$H/.local/state/omarchy/indicators" "$H/.cache/cua-driver"; \
    install -m 0644 /tmp/uwsm-env "$H/.config/uwsm/env"; rm /tmp/uwsm-env; \
    touch "$H/.local/state/omarchy/done/first-run-user" "$H/.local/state/omarchy/done/finalize-user" \
          "$H/.local/state/omarchy/indicators/stay-awake"; \
    printf '\n-- Cua sandbox wiring (libs/images/omarchy).\ndofile("/usr/share/cua/omarchy/cua.lua")\n' >>"$H/.config/hypr/hyprland.lua"; \
    chown -R cua:cua "$H"; \
    su - cua -c 'OMARCHY_PATH=/usr/share/omarchy OMARCHY_SETUP_CONTEXT=iso-chroot OMARCHY_THEME_HEADLESS=1 omarchy-theme-set "Tokyo Night"' \
      || echo "theme-set failed; Omarchy falls back to its defaults" >&2; \
    install -d -m 0755 /etc/sddm.conf.d /var/lib/sddm; \
    printf '[Autologin]\nUser=cua\nSession=omarchy.desktop\nRelogin=true\n' >/etc/sddm.conf.d/50-cua-autologin.conf; \
    printf '[Last]\nSession=omarchy.desktop\nUser=cua\n' >/var/lib/sddm/state.conf; \
    chown -R sddm:sddm /var/lib/sddm 2>/dev/null || true

# cua-spacesd (the same binary libs/images/linux bakes).
RUN --mount=type=bind,source=linux/dist,target=/dist \
    set -eu; bin=/usr/local/bin/cua-spacesd; \
    case "$CUA_SPACESD_SOURCE" in \
      local) src="/dist/$TARGETARCH/cua-spacesd"; \
        [ -f "$src" ] || { echo "CUA_SPACESD_SOURCE=local but $src is missing; run linux/build-spacesd-linux.sh amd64" >&2; exit 1; }; \
        install -m 0755 "$src" "$bin" ;; \
      release) \
        CUA_SPACESD_VERSION="${CUA_SPACESD_VERSION#cua-spacesd-v}"; CUA_SPACESD_VERSION="${CUA_SPACESD_VERSION#v}"; \
        if [ "$(printf '%s' "$CUA_SPACESD_VERSION" | wc -l)" -ne 0 ] \
          || ! printf '%s' "$CUA_SPACESD_VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'; then \
          echo "invalid CUA_SPACESD_VERSION=$CUA_SPACESD_VERSION (want a pinned X.Y.Z, not latest)" >&2; exit 1; \
        fi; \
        if [ -z "$CUA_SPACESD_SHA256" ] && [ "$CUA_SPACESD_VERSION" = "$CUA_SPACESD_DEFAULT_VERSION" ]; then \
          CUA_SPACESD_SHA256="$CUA_SPACESD_DEFAULT_SHA256_AMD64"; \
        fi; \
        if [ "${#CUA_SPACESD_SHA256}" -ne 64 ] || [ -n "$(printf '%s' "$CUA_SPACESD_SHA256" | tr -d '0-9a-f')" ]; then \
          echo "cua-spacesd $CUA_SPACESD_VERSION needs CUA_SPACESD_SHA256 (64 lowercase hex digits)" >&2; exit 1; \
        fi; \
        url="$(printf '%s' "$CUA_SPACESD_RELEASE_URL" | sed "s/{version}/$CUA_SPACESD_VERSION/g; s/{arch}/x86_64/g")"; \
        echo "fetching $url"; \
        curl -fsSL --retry 5 --retry-all-errors --retry-delay 2 -o /tmp/cua-spacesd.tar.gz "$url"; \
        printf '%s  /tmp/cua-spacesd.tar.gz\n' "$CUA_SPACESD_SHA256" | sha256sum --strict -c -; \
        rm -rf /tmp/cua-spacesd-extract && mkdir -p /tmp/cua-spacesd-extract; \
        tar -xzf /tmp/cua-spacesd.tar.gz --no-same-owner --no-same-permissions -C /tmp/cua-spacesd-extract cua-spacesd; \
        [ -f /tmp/cua-spacesd-extract/cua-spacesd ] && [ ! -L /tmp/cua-spacesd-extract/cua-spacesd ] || { echo "archive member cua-spacesd is not a regular file" >&2; exit 1; }; \
        install -o root -g root -m 0755 /tmp/cua-spacesd-extract/cua-spacesd "$bin"; \
        rm -rf /tmp/cua-spacesd.tar.gz /tmp/cua-spacesd-extract; \
        echo "$CUA_SPACESD_VERSION" >/tmp/cua-spacesd-version ;; \
      none) echo "building without cua-spacesd" ;; \
      *) echo "unknown CUA_SPACESD_SOURCE=$CUA_SPACESD_SOURCE" >&2; exit 1 ;; \
    esac; \
    if [ -x "$bin" ]; then \
      ldd "$bin" | grep 'not found' && exit 1 || true; \
      if [ -f /tmp/cua-spacesd-version ]; then \
        got="$("$bin" build-info | python3 -c 'import json,sys; print(json.load(sys.stdin)["version"])')"; \
        want="$(cat /tmp/cua-spacesd-version)"; \
        [ "$got" = "$want" ] || { echo "cua-spacesd release $want reported version $got" >&2; exit 1; }; \
      fi; \
    fi; \
    mkdir -p /etc/cua-image; echo "$CUA_SPACESD_SOURCE" >/etc/cua-image/spacesd-source; \
    if [ -f /tmp/cua-spacesd-version ]; then mv /tmp/cua-spacesd-version /etc/cua-image/spacesd-release; fi

# Token handling, claim token sync and the in-guest fixtures are shared
# with libs/images/linux; the session glue and units are Omarchy's own.
COPY linux/files/ensure-env-token.sh linux/files/env-token-mode.sh \
     linux/files/start-spacesd.sh linux/files/start-token-sync.sh \
     omarchy/files/bin/ /opt/cua/bin/
COPY linux/files/pipewire/ /etc/pipewire/pipewire.conf.d/
COPY linux/files/systemd/cua-env-token-sync.service linux/files/systemd/run-cua.mount \
     linux/files/systemd/cua-volume-helper.service \
     omarchy/files/systemd/ /usr/lib/systemd/system/
COPY omarchy/files/systemd-user/ /usr/lib/systemd/user/
COPY linux/files/udev/ /usr/lib/udev/rules.d/
COPY linux/fixtures/ /opt/cua/fixtures/
COPY omarchy/image.json /etc/cua-image/image.json
RUN set -eu; \
    ln -s /opt/cua/fixtures/bin/cua-fixtures /usr/local/bin/cua-fixtures; \
    printf 'd /run/cua-desktop 0755 cua cua -\n' >/usr/lib/tmpfiles.d/cua-omarchy.conf; \
    printf 'cua-env-token-sync.service\ncua-volume-helper.service\ncua-spacesd.service\ncua-desktop-env.path\nsddm.service\n' >/etc/cua-image/vm-units; \
    echo vm >/etc/cua-image/variant; \
    systemctl --global enable cua-driver.service; \
    python3 -m py_compile /opt/cua/fixtures/*.py; \
    pacman -Q | sort >/etc/cua-image/packages; \
    pacman -Q omarchy-dev cua-driver-bin cua-hyprland-plugin hyprland >/etc/cua-image/omarchy-versions

COPY common/tools/cua-image-manifest /opt/cua/bin/cua-image-manifest
ARG CUA_IMAGE_SOURCE_REVISION=
RUN /opt/cua/bin/cua-image-manifest generate --image-json /etc/cua-image/image.json \
      --variant rootfs --arch "$TARGETARCH" --spacesd-source "$(cat /etc/cua-image/spacesd-source)" \
      --source-revision "$CUA_IMAGE_SOURCE_REVISION" --out /etc/cua-image/manifest.json

ENV HOME=/root
EXPOSE 3211 3212/udp
