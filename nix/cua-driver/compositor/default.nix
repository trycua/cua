# cua-compositor: a minimal headless wlroots compositor that cua-driver spawns
# as its nested session (CUA_WAYLAND_NEST_COMPOSITOR=cua-compositor) to perform
# focus-free keyboard injection and multi-cursor pointer injection via a unix
# control socket. Built from wlroots' own upstream tinywl example (pinned to the
# same wlroots_0_19 the patch targets) transformed by cua_compositor_patch.py —
# so it tracks the exact wlroots API in nixpkgs and needs no vendored C.
{
  stdenv,
  lib,
  pkg-config,
  python3,
  wayland,
  wayland-scanner,
  wayland-protocols,
  wlroots_0_19,
  libxkbcommon,
  pixman,
  wayland-utils,
}:

stdenv.mkDerivation {
  pname = "cua-compositor";
  version = "0.1.0";

  src = lib.cleanSource ./.;

  nativeBuildInputs = [
    pkg-config
    python3
    wayland-scanner
  ];
  buildInputs = [
    wayland
    wayland-protocols
    wlroots_0_19
    libxkbcommon
    pixman
  ];

  buildPhase = ''
    runHook preBuild
    cp ${wlroots_0_19.src}/tinywl/tinywl.c tinywl.c
    python3 cua_compositor_patch.py tinywl.c cua-compositor.c
    wp=${wayland-protocols}/share/wayland-protocols
    wayland-scanner server-header "$wp/stable/xdg-shell/xdg-shell.xml" xdg-shell-protocol.h
    wayland-scanner private-code  "$wp/stable/xdg-shell/xdg-shell.xml" xdg-shell-protocol.c
    # wlroots' layer-shell header includes this generated header but does not
    # install it; generate it from the same wlroots source.
    wayland-scanner server-header ${wlroots_0_19.src}/protocol/wlr-layer-shell-unstable-v1.xml \
      wlr-layer-shell-unstable-v1-protocol.h
    # Enum mismatches between wlroots and libwayland types compile silently
    # while the values happen to agree; fail the build instead (#7920).
    $CC -DWLR_USE_UNSTABLE -Werror=enum-conversion -I. cua-compositor.c xdg-shell-protocol.c -o cua-compositor \
      $(pkg-config --cflags --libs wlroots-0.19 wayland-server xkbcommon pixman-1)
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    install -Dm755 cua-compositor $out/bin/cua-compositor
    runHook postInstall
  '';

  # cua-driver draws the agent cursor only on a compositor that advertises
  # wlr-layer-shell; without it the cursor and badge are silently absent.
  doInstallCheck = true;
  nativeInstallCheckInputs = [ wayland-utils ];
  installCheckPhase = ''
    runHook preInstallCheck
    export XDG_RUNTIME_DIR=$(mktemp -d) WLR_BACKENDS=headless WLR_RENDERER=pixman \
      WLR_LIBINPUT_NO_DEVICES=1 WAYLAND_DISPLAY=wayland-0
    export CUA_INJECT_SOCKET=$XDG_RUNTIME_DIR/cua-inject.sock
    $out/bin/cua-compositor > compositor.log 2>&1 &
    compositor=$!
    for _ in $(seq 100); do
      [ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ] && break
      sleep 0.1
    done
    wayland-info > globals.txt || true
    # Desktop click and wheel with no window open must be delivered, not
    # refused with no-surface-at-point.
    python3 empty_desktop_check.py "$CUA_INJECT_SOCKET" || {
      kill $compositor
      cat compositor.log >&2
      exit 1
    }
    kill $compositor
    for global in zwlr_layer_shell_v1 zwlr_screencopy_manager_v1 zwlr_foreign_toplevel_manager_v1; do
      grep -q "'$global'" globals.txt || {
        echo "cua-compositor does not advertise $global" >&2
        cat globals.txt compositor.log >&2
        exit 1
      }
    done
    runHook postInstallCheck
  '';

  meta = {
    description = "Headless wlroots compositor with focus-free + multi-cursor input injection for cua-driver";
    platforms = lib.platforms.linux;
    mainProgram = "cua-compositor";
  };
}
