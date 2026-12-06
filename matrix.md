# Hyprland plugin requalification, 2026-12-06T22:48:38Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-3 | `efad3df5e5dc4381` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-3 | `efad3df5e5dc4381` | main, cua-driver-rs-v0.73.2 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-13 | `2203da305532da9c` | main, cua-driver-rs-v0.73.2 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-13 | `2203da305532da9c` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `e2e40c9f8daa4146` | main, cua-driver-rs-v0.71.0 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `e2e40c9f8daa4146` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `e2e40c9f8daa4146` | cua-driver-rs-v0.33.2 (`5b3d63841bb6`) | unsupported | n/a | n/a | n/a | unsupported |
| omarchy-stable | 0.57.2-12 | `e2e40c9f8daa4146` | main, cua-driver-rs-v0.71.0 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12 | `e2e40c9f8daa4146` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-stable | 0.57.2-12 | `e2e40c9f8daa4146` | cua-driver-rs-v0.33.2 (`5b3d63841bb6`) | unsupported | n/a | n/a | n/a | unsupported |

## Header and module hashes

| Hyprland | Binary SHA-256 | Header inventory SHA-256 | GCC | Module SHA-256 | Plugin tree |
| --- | --- | --- | --- | --- | --- |
| 0.57.2-13 | `3c9002d0e16c7f0fb9905f1ed44b7e8a454bce5eeb3c486a30fa3e4d7ad1c84b` | `39cbedacc695c1ba3db935a15b7f6b55188066f94c25240ea2062b6b1a7507ff` | 16.2.1 20260810 | `22f66a791a0e57fa9e2348d4f642dd6664d573163b8f2e8e846c900ab74dca47` | `135325af5f0d` |
| 0.57.2-13 | `3c9002d0e16c7f0fb9905f1ed44b7e8a454bce5eeb3c486a30fa3e4d7ad1c84b` | `39cbedacc695c1ba3db935a15b7f6b55188066f94c25240ea2062b6b1a7507ff` | 16.2.1 20260810 | `c0a44aa373956df2b99ada71829d8e235ed972041270f4a3ab67f23212fe4c58` | `99899b60460b` |
| 0.57.2-3 | `09abd35f7e5dd720c742d40f24fa9a0f458b0365b2b9b1bcfd04c7f639ce9335` | `3287ddd09b7bc46cc63e22a79daa55b1dfb9fb8f5a1c71d83ead220309033b6e` | 16.2.1 20260810 | `22f66a791a0e57fa9e2348d4f642dd6664d573163b8f2e8e846c900ab74dca47` | `135325af5f0d` |
| 0.57.2-3 | `09abd35f7e5dd720c742d40f24fa9a0f458b0365b2b9b1bcfd04c7f639ce9335` | `3287ddd09b7bc46cc63e22a79daa55b1dfb9fb8f5a1c71d83ead220309033b6e` | 16.2.1 20260810 | `c0a44aa373956df2b99ada71829d8e235ed972041270f4a3ab67f23212fe4c58` | `99899b60460b` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-16` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-15` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-15` on omarchy-stable: installable.
