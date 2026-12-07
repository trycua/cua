# Hyprland plugin requalification, 2026-12-07T02:49:01Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-3 | `efad3df5e5dc4381` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-3 | `efad3df5e5dc4381` | main, cua-driver-rs-v0.73.2 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-14 | `d279611d4fda38fc` | main, cua-driver-rs-v0.73.3 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-14 | `d279611d4fda38fc` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `e2e40c9f8daa4146` | main, cua-driver-rs-v0.71.0 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `e2e40c9f8daa4146` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `e2e40c9f8daa4146` | cua-driver-rs-v0.33.2 (`5b3d63841bb6`) | unsupported | n/a | n/a | n/a | unsupported |
| omarchy-stable | 0.57.2-12 | `e2e40c9f8daa4146` | main, cua-driver-rs-v0.71.0 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12 | `e2e40c9f8daa4146` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-stable | 0.57.2-12 | `e2e40c9f8daa4146` | cua-driver-rs-v0.33.2 (`5b3d63841bb6`) | unsupported | n/a | n/a | n/a | unsupported |

## Header and module hashes

| Hyprland | Binary SHA-256 | Header inventory SHA-256 | GCC | Module SHA-256 | Plugin tree |
| --- | --- | --- | --- | --- | --- |
| 0.57.2-14 | `ccf4ce50fa1676002297593bd1e608e295a6a8c1ad77a4e5b476d8ef2be6951e` | `39cbedacc695c1ba3db935a15b7f6b55188066f94c25240ea2062b6b1a7507ff` | 16.2.1 20260810 | `22f66a791a0e57fa9e2348d4f642dd6664d573163b8f2e8e846c900ab74dca47` | `135325af5f0d` |
| 0.57.2-14 | `ccf4ce50fa1676002297593bd1e608e295a6a8c1ad77a4e5b476d8ef2be6951e` | `39cbedacc695c1ba3db935a15b7f6b55188066f94c25240ea2062b6b1a7507ff` | 16.2.1 20260810 | `c0a44aa373956df2b99ada71829d8e235ed972041270f4a3ab67f23212fe4c58` | `99899b60460b` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-17` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-15` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-15` on omarchy-stable: installable.
