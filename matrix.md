# Hyprland plugin requalification, 2026-12-07T10:50:10Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-3 | `efad3df5e5dc4381` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-3 | `efad3df5e5dc4381` | main, cua-driver-rs-v0.73.2 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-15 | `e6c1ff6c114f7770` | main, cua-driver-rs-v0.73.3 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-15 | `e6c1ff6c114f7770` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `391499c4e6331260` | main, cua-driver-rs-v0.73.3 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `391499c4e6331260` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-stable | 0.57.2-12 | `391499c4e6331260` | main, cua-driver-rs-v0.73.3 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12 | `391499c4e6331260` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |

## Header and module hashes

| Hyprland | Binary SHA-256 | Header inventory SHA-256 | GCC | Module SHA-256 | Plugin tree |
| --- | --- | --- | --- | --- | --- |
| 0.57.2-12 | `4f6c91e89e96f19760b32c910de14f43f579e17838f1d70b93c88cea5a090534` | `51daf766bd83c034cd1bc59734548112511b69e1cff807794d6f42b4eeecbdf5` | 16.2.1 20260810 | `0c66fe34feefaf80231a3ad5044099e0dafb74145b14262f70fbf292fe23385e` | `135325af5f0d` |
| 0.57.2-12 | `4f6c91e89e96f19760b32c910de14f43f579e17838f1d70b93c88cea5a090534` | `51daf766bd83c034cd1bc59734548112511b69e1cff807794d6f42b4eeecbdf5` | 16.2.1 20260810 | `08626ce8ce18eeacad1d2b53ce79c1c996585821edbacea7a34a6df94807f08d` | `99899b60460b` |
| 0.57.2-15 | `3c9002d0e16c7f0fb9905f1ed44b7e8a454bce5eeb3c486a30fa3e4d7ad1c84b` | `39cbedacc695c1ba3db935a15b7f6b55188066f94c25240ea2062b6b1a7507ff` | 16.2.1 20260810 | `22f66a791a0e57fa9e2348d4f642dd6664d573163b8f2e8e846c900ab74dca47` | `135325af5f0d` |
| 0.57.2-15 | `3c9002d0e16c7f0fb9905f1ed44b7e8a454bce5eeb3c486a30fa3e4d7ad1c84b` | `39cbedacc695c1ba3db935a15b7f6b55188066f94c25240ea2062b6b1a7507ff` | 16.2.1 20260810 | `c0a44aa373956df2b99ada71829d8e235ed972041270f4a3ab67f23212fe4c58` | `99899b60460b` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-19` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-15` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-15` on omarchy-stable: installable.
