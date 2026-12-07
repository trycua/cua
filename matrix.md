# Hyprland plugin requalification, 2026-12-07T18:49:01Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-3 | `7ff74fb14539f042` | main, cua-driver-rs-v0.73.3 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| arch | 0.57.2-3 | `7ff74fb14539f042` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-edge | 0.57.2-15 | `e6c1ff6c114f7770` | main, cua-driver-rs-v0.73.3 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-15 | `e6c1ff6c114f7770` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `391499c4e6331260` | main, cua-driver-rs-v0.73.3 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `391499c4e6331260` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-stable | 0.57.2-12 | `391499c4e6331260` | main, cua-driver-rs-v0.73.3 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12 | `391499c4e6331260` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |

## Header and module hashes

| Hyprland | Binary SHA-256 | Header inventory SHA-256 | GCC | Module SHA-256 | Plugin tree |
| --- | --- | --- | --- | --- | --- |
| 0.57.2-3 | `09abd35f7e5dd720c742d40f24fa9a0f458b0365b2b9b1bcfd04c7f639ce9335` | `3287ddd09b7bc46cc63e22a79daa55b1dfb9fb8f5a1c71d83ead220309033b6e` | 16.2.1 20260810 | `22f66a791a0e57fa9e2348d4f642dd6664d573163b8f2e8e846c900ab74dca47` | `135325af5f0d` |
| 0.57.2-3 | `09abd35f7e5dd720c742d40f24fa9a0f458b0365b2b9b1bcfd04c7f639ce9335` | `3287ddd09b7bc46cc63e22a79daa55b1dfb9fb8f5a1c71d83ead220309033b6e` | 16.2.1 20260810 | `c0a44aa373956df2b99ada71829d8e235ed972041270f4a3ab67f23212fe4c58` | `99899b60460b` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-19` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-15` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-15` on omarchy-stable: installable.
