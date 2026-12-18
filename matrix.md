# Hyprland plugin requalification, 2026-12-18T02:49:01Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-5 | `9b618bf6d38b2550` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| arch | 0.57.2-5 | `9b618bf6d38b2550` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-5 | `9b618bf6d38b2550` | main, cua-driver-rs-v0.76.4 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-20 | `9ef2b701718ab0b9` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-20 | `9ef2b701718ab0b9` | main, cua-driver-rs-v0.76.4 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-20 | `9ef2b701718ab0b9` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main, cua-driver-rs-v0.74.6 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main, cua-driver-rs-v0.74.6 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |

## Header and module hashes

| Hyprland | Binary SHA-256 | Header inventory SHA-256 | GCC | Module SHA-256 | Plugin tree |
| --- | --- | --- | --- | --- | --- |
| 0.57.2-12.1 | `f6acb61b76ed051f023435a11a304596669b5baa7f2e0894d50f4b8c7ae14749` | `51daf766bd83c034cd1bc59734548112511b69e1cff807794d6f42b4eeecbdf5` | 16.2.1 20260810 | `0c66fe34feefaf80231a3ad5044099e0dafb74145b14262f70fbf292fe23385e` | `4a18eda833e0` |
| 0.57.2-5 | `ea127b5f57f4adc41b9a4151033042107300e9292cd21f95d05b007ef33af4a4` | `1280d3094b02d78c1cae9006de849f2c103e4e0ded8509b43c73f96f67783749` | 16.2.1 20260810 | `7319d44054a30849d3d7bb72cd7284db1eb0ef49bb08e612f3e64f842895717d` | `4a18eda833e0` |
| 0.57.2-20 | `1dd2dd9d6670e7e613e4e8bfc80b0f409342296b4413bb41361e9c83ffeda92c` | `b8e3cdee5f8b96743ed762fcd1a57fff640e88ad071f3fe1107bb3efed85f350` | 16.2.1 20260810 | `7319d44054a30849d3d7bb72cd7284db1eb0ef49bb08e612f3e64f842895717d` | `4a18eda833e0` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-29` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-stable: installable.
