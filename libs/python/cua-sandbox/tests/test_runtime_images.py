from cua_sandbox.runtime.images import internal_ports


def test_desktop_ports() -> None:
    # The canonical Linux image ships cua-spacesd (and its viewer) on 3211
    # and no VNC server.
    assert internal_ports("ghcr.io/trycua/linux:24.04") == (3211, None)
