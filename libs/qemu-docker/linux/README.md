# Cua Linux Container

> [!WARNING]
> **Deprecated:** the `trycua/cua-qemu-linux` image is no longer maintained by Cua and will not receive rebuilds, updates or security fixes. Its build and publish workflows are switched off. The existing tags stay on Docker Hub so current pulls keep working, but do not start new work on it. Use the images in [`libs/images`](../../images/README.md) (for example `ghcr.io/trycua/linux:24.04`) or a sandbox from the [`cua` SDK and CLI](https://cua.ai/docs/cua-sdk/quickstart). See [Migrate from deprecated packages](https://cua.ai/docs/cua-sdk/guides/cua-cloud-ended#deprecated-packages).


Ubuntu 22.04 virtual desktop container with QEMU/KVM for Computer-Using Agents.

**[Documentation](https://cua.ai/docs/cua/reference/desktop-sandbox/qemu-container/linux)** - Setup and configuration.

The VM runs `cua-spacesd` (gRPC + gRPC-Web on port 3211) as the
`cua-spacesd` systemd service. Its token lives in `/etc/cua/env-token` inside
the VM; put a file named `env-token` next to the setup scripts (`/oem`) at
image-build time to choose it.

QEMU's control socket (QMP) is `/run/cua-qmp/qmp.sock` inside the container, in a
directory only root can open. It is not on the network; use `docker exec` to
reach it.
