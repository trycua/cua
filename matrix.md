# Hyprland plugin requalification, 2026-12-30T22:48:35Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-6 | `dc67d8bd59a1a670` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-6 | `dc67d8bd59a1a670` | main, cua-driver-rs-v0.90.0 (`4b8f3ad7755b`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-edge | 0.57.2-35 | `2fa512cf49ebe280` | main, cua-driver-rs-v0.90.0 (`4b8f3ad7755b`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-edge | 0.57.2-35 | `2fa512cf49ebe280` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `9f4a3e663bd26695` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `9f4a3e663bd26695` | main, cua-driver-rs-v0.88.2 (`4b8f3ad7755b`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `9f4a3e663bd26695` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `9f4a3e663bd26695` | main, cua-driver-rs-v0.88.2 (`4b8f3ad7755b`) | pass | pass (27/27) | pass | pass | pass |

## Header and module hashes

| Hyprland | Binary SHA-256 | Header inventory SHA-256 | GCC | Module SHA-256 | Plugin tree |
| --- | --- | --- | --- | --- | --- |
| 0.57.2-6 | `5723b927998d7b21be93cd59aec9127449dc7adde88a2385e6ba1e5c0c14a190` | `a285e86f30e70611f214ec51b881c97825b4db43b537071b8efd319c831b09c6` | 16.2.1 20260810 | `1bedca029e48db78c2fa4fbfb089d2dc98d9cfabbb8e9cec1005d344dcf9d362` | `4b8f3ad7755b` |
| 0.57.2-6 | `5723b927998d7b21be93cd59aec9127449dc7adde88a2385e6ba1e5c0c14a190` | `a285e86f30e70611f214ec51b881c97825b4db43b537071b8efd319c831b09c6` | 16.2.1 20260810 | `2347d8eebb1ac71f16a0a9d1858e65d789914971fbb6c22b938d8c9c70b30fde` | `99899b60460b` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-48` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-45` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-45` on omarchy-stable: installable.
