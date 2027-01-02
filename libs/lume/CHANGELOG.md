# Changelog

## [0.11.26](https://github.com/trycua/cua/compare/lume-v0.11.25...lume-v0.11.26) (2027-01-01)


### Bug Fixes

* **lume:** keep run config directories in a private per-user root ([#11982](https://github.com/trycua/cua/issues/11982)) ([f482c83](https://github.com/trycua/cua/commit/f482c83e4576e2aaac69836c89a8c01e747b053d))
* **lume:** return clipboard sync to normal speed once the guest answers ([#11970](https://github.com/trycua/cua/issues/11970)) ([0e92d0e](https://github.com/trycua/cua/commit/0e92d0eb931e5de4ff8e966ba5e86a385d839262))

## [0.11.25](https://github.com/trycua/cua/compare/lume-v0.11.24...lume-v0.11.25) (2026-12-31)


### Bug Fixes

* **lume:** end orphaned --vsock-unix connections and close them on the VM queue ([#11584](https://github.com/trycua/cua/issues/11584)) ([daed777](https://github.com/trycua/cua/commit/daed777d775a0ee1c2506160db91ea971178775b))

## [0.11.24](https://github.com/trycua/cua/compare/lume-v0.11.23...lume-v0.11.24) (2026-12-30)


### Bug Fixes

* **lume,lumier:** count every running VM and stop silent setup failures ([#11454](https://github.com/trycua/cua/issues/11454)) ([743fa8f](https://github.com/trycua/cua/commit/743fa8f02eeec07946ec116c2063d78b32edf8bc))

## [0.11.23](https://github.com/trycua/cua/compare/lume-v0.11.22...lume-v0.11.23) (2026-12-30)


### Bug Fixes

* **lume,lumier:** keep image pulls safe from prune and clean up failed starts ([#11402](https://github.com/trycua/cua/issues/11402)) ([b67c3d1](https://github.com/trycua/cua/commit/b67c3d1a9c69d341dd6bf84a88981a82535f646d))
* **lume:** keep VMs alive when a socket peer hangs up, and repair clipboard, status and suspend ([#11334](https://github.com/trycua/cua/issues/11334)) ([9ffe672](https://github.com/trycua/cua/commit/9ffe672ce3eb714cc2a96c57a5d6eadd82d592ec))
* **lume:** verify dry runs, refuse unusable VMs and clean up after registry transfers ([#11360](https://github.com/trycua/cua/issues/11360)) ([ebaf48c](https://github.com/trycua/cua/commit/ebaf48c57559acdd734554fb5c87242bfa4a0102))

## [0.11.22](https://github.com/trycua/cua/compare/lume-v0.11.21...lume-v0.11.22) (2026-12-29)


### Bug Fixes

* **lume,cua-bench:** never resume a stale VM state, and keep traces of failed runs ([#11302](https://github.com/trycua/cua/issues/11302)) ([9fa3edc](https://github.com/trycua/cua/commit/9fa3edcc472d815fbfc00acf727b5daea369d0f4))

## [0.11.21](https://github.com/trycua/cua/compare/lume-v0.11.20...lume-v0.11.21) (2026-12-29)


### Bug Fixes

* **lume, qemu-docker:** start VMs on Macs without a logged-in user ([#11268](https://github.com/trycua/cua/issues/11268)) ([4491455](https://github.com/trycua/cua/commit/4491455ea846b450a5cc48e01c2c8e98e3acba80))

## [0.11.20](https://github.com/trycua/cua/compare/lume-v0.11.19...lume-v0.11.20) (2026-12-29)


### Bug Fixes

* **lume, lumier, qemu-docker:** protect guest secrets and pin image downloads ([#11196](https://github.com/trycua/cua/issues/11196)) ([54e7bc7](https://github.com/trycua/cua/commit/54e7bc73be4f0dd9a33985eb420ce878dd9ae5c7))

## [0.11.19](https://github.com/trycua/cua/compare/lume-v0.11.18...lume-v0.11.19) (2026-12-29)


### Bug Fixes

* **docs:** serve one hardened docs MCP, keep crawled code intact and catch dead links ([#11121](https://github.com/trycua/cua/issues/11121)) ([5daffc2](https://github.com/trycua/cua/commit/5daffc2ad27a8891ebbeb8b58c268f41fcf827f9))
* **lume, cua-spaces:** keep guest names out of ssh options and suspended disks intact ([#11129](https://github.com/trycua/cua/issues/11129)) ([6a68319](https://github.com/trycua/cua/commit/6a683194793093f58fe4271c7c79c99bf61a764b))
* **lume, installers:** keep running VMs' disks, refuse plain-HTTP downloads and stop false passes ([#11163](https://github.com/trycua/cua/issues/11163)) ([778cf21](https://github.com/trycua/cua/commit/778cf21b8f0aeb7d28a0fd8490c8470837d0fa02))

## [0.11.18](https://github.com/trycua/cua/compare/lume-v0.11.17...lume-v0.11.18) (2026-12-29)


### Bug Fixes

* **lume:** copy files with cp, stop starting VMs and suspend the named VM ([#11103](https://github.com/trycua/cua/issues/11103)) ([f06a0ef](https://github.com/trycua/cua/commit/f06a0ef9296ff5d4c6eeae9d0479fb5a0fd62281))

## [0.11.17](https://github.com/trycua/cua/compare/lume-v0.11.16...lume-v0.11.17) (2026-12-28)


### Bug Fixes

* **lume:** bound registry downloads and act on the VM that was named ([#11013](https://github.com/trycua/cua/issues/11013)) ([cb987f0](https://github.com/trycua/cua/commit/cb987f0a0efdbb91e28d926fcdef029374d4bc95))

## [0.11.16](https://github.com/trycua/cua/compare/lume-v0.11.15...lume-v0.11.16) (2026-12-28)


### Bug Fixes

* **lume:** change registry settings under the settings lock ([#10979](https://github.com/trycua/cua/issues/10979)) ([49e3382](https://github.com/trycua/cua/commit/49e338265f7c86a26aff5890117efd4dbe3ab74d))

## [0.11.15](https://github.com/trycua/cua/compare/lume-v0.11.14...lume-v0.11.15) (2026-12-28)


### Bug Fixes

* **lume:** keep settings, storage lookups and offline setup consistent ([#10974](https://github.com/trycua/cua/issues/10974)) ([82708fc](https://github.com/trycua/cua/commit/82708fcdddee4465e4da4d5c91536077cf92a7a7))
* **lume:** limit HTTP connections and read daemon logs in bounded parts ([#10975](https://github.com/trycua/cua/issues/10975)) ([8e4ea39](https://github.com/trycua/cua/commit/8e4ea394d754ab6203524f0bc4481f2ac3eccb35))

## [0.11.14](https://github.com/trycua/cua/compare/lume-v0.11.13...lume-v0.11.14) (2026-12-28)


### Bug Fixes

* **lume:** bound guest-facing connections and keep SSH passwords off disk ([#10958](https://github.com/trycua/cua/issues/10958)) ([654df43](https://github.com/trycua/cua/commit/654df43a1fae4dd2b5ecd030408652d7687f02f3))
* **lume:** read passwords from stdin and reject bad create/run arguments ([#10961](https://github.com/trycua/cua/issues/10961)) ([43f821b](https://github.com/trycua/cua/commit/43f821b401dfa9d60743f14dbc9b40e4b2af8a8f))

## [0.11.13](https://github.com/trycua/cua/compare/lume-v0.11.12...lume-v0.11.13) (2026-12-28)


### Bug Fixes

* **lume:** harden update --apply, size parsing and GCS API key input ([#10948](https://github.com/trycua/cua/issues/10948)) ([acada30](https://github.com/trycua/cua/commit/acada30db88541ef7b1498a3b9c762d0487ff115))
* **lume:** keep private VM files out of GCS images and bound registry I/O ([#10944](https://github.com/trycua/cua/issues/10944)) ([ad1db71](https://github.com/trycua/cua/commit/ad1db71136ee4dcdf7e3e1b9b1ba4393582befe5))
* **lume:** lock and identify VMs by directory for every operation ([#10950](https://github.com/trycua/cua/issues/10950)) ([e96fecf](https://github.com/trycua/cua/commit/e96fecf5d6845cbc112fac11e0cada1ef5dfdb2f))
* **lume:** stop on failed disk detach, unsafe GPTs and failed setup commands ([#10946](https://github.com/trycua/cua/issues/10946)) ([09aad73](https://github.com/trycua/cua/commit/09aad733731ea4aada756501f425654892a862c8))

## [0.11.12](https://github.com/trycua/cua/compare/lume-v0.11.11...lume-v0.11.12) (2026-12-28)


### Bug Fixes

* **lume:** keep pulled images on NAT and verify manifest digests ([#10905](https://github.com/trycua/cua/issues/10905)) ([d1d0521](https://github.com/trycua/cua/commit/d1d0521bccab89d0bdac259425e5d37e733724b1))

## [0.11.11](https://github.com/trycua/cua/compare/lume-v0.11.10...lume-v0.11.11) (2026-12-28)


### Bug Fixes

* **lume:** install only complete images and lock the image cache ([#10853](https://github.com/trycua/cua/issues/10853)) ([de572b2](https://github.com/trycua/cua/commit/de572b23db8158ef8af919acc9b10ca41dae1c05))

## [0.11.10](https://github.com/trycua/cua/compare/lume-v0.11.9...lume-v0.11.10) (2026-12-28)


### Bug Fixes

* **lume:** keep VNC on loopback, confine VM paths and verify installs ([#10840](https://github.com/trycua/cua/issues/10840)) ([812c4b1](https://github.com/trycua/cua/commit/812c4b1a7a6623efb14ca51f03a571f99545c707))

## [0.11.9](https://github.com/trycua/cua/compare/lume-v0.11.8...lume-v0.11.9) (2026-12-28)


### Bug Fixes

* **lume:** require bearer auth on HTTP server and move daemon logs to private user directories ([#10796](https://github.com/trycua/cua/issues/10796)) ([f8189f9](https://github.com/trycua/cua/commit/f8189f949942bb3990f4668c1a326484d96cfce6))

## [0.11.8](https://github.com/trycua/cua/compare/lume-v0.11.7...lume-v0.11.8) (2026-12-28)


### Bug Fixes

* **lume:** bind registry credentials to the host they belong to ([#10783](https://github.com/trycua/cua/issues/10783)) ([01f462e](https://github.com/trycua/cua/commit/01f462e07d19f2547e72699f30237e2bcf58f864))

## [0.11.7](https://github.com/trycua/cua/compare/lume-v0.11.6...lume-v0.11.7) (2026-12-26)


### Bug Fixes

* **lume:** fail the installer when launchd does not load its LaunchAgent ([#10542](https://github.com/trycua/cua/issues/10542)) ([588e166](https://github.com/trycua/cua/commit/588e1662772d24f7b02445964772df5dbcf8f52c))

## [0.11.6](https://github.com/trycua/cua/compare/lume-v0.11.5...lume-v0.11.6) (2026-12-26)


### Performance Improvements

* **lume:** use cached disk mode with fsync for macOS VMs ([#10452](https://github.com/trycua/cua/issues/10452)) ([eb8de94](https://github.com/trycua/cua/commit/eb8de9441a522a40d59ced58448e189c8edcf9c0))

## [0.11.5](https://github.com/trycua/cua/compare/lume-v0.11.4...lume-v0.11.5) (2026-12-24)


### Bug Fixes

* **lume:** drop polling telemetry, deduplicate HTTP events, and persist daily cap ([#10329](https://github.com/trycua/cua/issues/10329)) ([0d9879d](https://github.com/trycua/cua/commit/0d9879dacc92584c9ae876e05c0543d934eba1c5))

## [0.11.4](https://github.com/trycua/cua/compare/lume-v0.11.3...lume-v0.11.4) (2026-12-23)


### Bug Fixes

* **sandbox:** report Lume checkpoint creation time instead of call time ([#10209](https://github.com/trycua/cua/issues/10209)) ([14bf8a0](https://github.com/trycua/cua/commit/14bf8a0d0dafcde304d7d08ccedc9b13eeade3d3)), closes [#4954](https://github.com/trycua/cua/issues/4954)

## [0.11.3](https://github.com/trycua/cua/compare/lume-v0.11.2...lume-v0.11.3) (2026-12-22)


### Bug Fixes

* **lume:** locate Recovery menus via OCR and pin English prev-lang:kbd ([#10155](https://github.com/trycua/cua/issues/10155)) ([7ff5ab2](https://github.com/trycua/cua/commit/7ff5ab2d36f8ff96c5dcecb26731760a5c91e950)), closes [#7525](https://github.com/trycua/cua/issues/7525)
* **lume:** skip Setup Assistant across macOS builds and add SSH fallback ([#10156](https://github.com/trycua/cua/issues/10156)) ([b3da926](https://github.com/trycua/cua/commit/b3da926a09eba8d5ae4dbe4cb97c9ba9c1529803))

## [0.11.2](https://github.com/trycua/cua/compare/lume-v0.11.1...lume-v0.11.2) (2026-12-22)


### Bug Fixes

* **lume:** report running when run lock is held without session marker ([#10091](https://github.com/trycua/cua/issues/10091)) ([5a11e3a](https://github.com/trycua/cua/commit/5a11e3add70d4b85a3dd5db0f4c3b3a992aefd4e)), closes [#9092](https://github.com/trycua/cua/issues/9092)

## [0.11.1](https://github.com/trycua/cua/compare/lume-v0.11.0...lume-v0.11.1) (2026-12-22)


### Bug Fixes

* **lume:** drain SSH output before waiting for exit ([#10085](https://github.com/trycua/cua/issues/10085)) ([debd4a3](https://github.com/trycua/cua/commit/debd4a3d413849862ce588ae482a13bf866441de))

## [0.11.0](https://github.com/trycua/cua/compare/lume-v0.10.0...lume-v0.11.0) (2026-12-12)


### Features

* **lume:** forward guest vsock ports to host Unix sockets (--vsock-unix) ([#9501](https://github.com/trycua/cua/issues/9501)) ([da36fa6](https://github.com/trycua/cua/commit/da36fa6bf8adc8d20b4c3b11ff168fa1d47afd99))

## [0.10.0](https://github.com/trycua/cua/compare/lume-v0.9.0...lume-v0.10.0) (2026-12-08)


### Features

* **lume:** add --audio-device host|null-output|none to lume run ([#9290](https://github.com/trycua/cua/issues/9290)) ([521fd29](https://github.com/trycua/cua/commit/521fd29aba0223741e193e36ee610316fda0d6f1))

## [0.9.0](https://github.com/trycua/cua/compare/lume-v0.8.0...lume-v0.9.0) (2026-11-24)


### Features

* **lume:** optional guest time service over virtio-vsock ([#8546](https://github.com/trycua/cua/issues/8546)) ([f7a7a2f](https://github.com/trycua/cua/commit/f7a7a2f1d7f0915f5d2e63c5164f42bd547de580))

## [0.8.0](https://github.com/trycua/cua/compare/lume-v0.7.2...lume-v0.8.0) (2026-11-23)


### Features

* **lume:** optional runs without audio or clipboard devices ([#8624](https://github.com/trycua/cua/issues/8624)) ([1b5bf6b](https://github.com/trycua/cua/commit/1b5bf6b7f3ecea0698023d60b9e87d756d2d81bb))

## [0.7.2](https://github.com/trycua/cua/compare/lume-v0.7.1...lume-v0.7.2) (2026-11-12)


### Bug Fixes

* **lume:** draw CLI logs and progress through one console ([#7466](https://github.com/trycua/cua/issues/7466)) ([e9756ea](https://github.com/trycua/cua/commit/e9756eadbf605fa3c6a874d92d0c77c8bb8327e7))

## [0.7.1](https://github.com/trycua/cua/compare/lume-v0.7.0...lume-v0.7.1) (2026-11-12)


### Bug Fixes

* **lume:** refuse writable VM starts when host free space is unsafe ([#7457](https://github.com/trycua/cua/issues/7457)) ([a8f7ab2](https://github.com/trycua/cua/commit/a8f7ab2df35096ea3cf67d4773efd01c23e84da4)), closes [#2767](https://github.com/trycua/cua/issues/2767)

## [0.7.0](https://github.com/trycua/cua/compare/lume-v0.6.1...lume-v0.7.0) (2026-11-06)


### Features

* compat gateways for E2B and Daytona, Hetzner as your own cloud, the elastic pool, cua share and the public relay ([#5778](https://github.com/trycua/cua/issues/5778)) ([d4f3f80](https://github.com/trycua/cua/commit/d4f3f8063d7b30a3b3bda2b4c05c565a9dfcb460))
* **lume:** add `lume cp` for host↔guest file transfer ([#4896](https://github.com/trycua/cua/issues/4896)) ([be898dc](https://github.com/trycua/cua/commit/be898dc7fc0034222aa7c75887dcd419e464befb))
* **lume:** install source builds as lume-local, beside the released lume ([#5804](https://github.com/trycua/cua/issues/5804)) ([86aae66](https://github.com/trycua/cua/commit/86aae66ff31135ef6ba1036315b55b5f8892fc15))
* **spaces:** ask first, CI runners, TCP shares, secure networks and the phone app, behind experiments ([#6355](https://github.com/trycua/cua/issues/6355)) ([8cfff8e](https://github.com/trycua/cua/commit/8cfff8ef0e4a904c1534eac44cea3d65e741e6fd))


### Bug Fixes

* **lume:** preserve background service during updates ([#4337](https://github.com/trycua/cua/issues/4337)) ([faa52c9](https://github.com/trycua/cua/commit/faa52c949a6b225332c9be428a2c8f5115f90fab))
* **lume:** preserve legacy multipart disk bytes during assembly ([#4714](https://github.com/trycua/cua/issues/4714)) ([ffaa073](https://github.com/trycua/cua/commit/ffaa073ad9a291ee112d1761d8e01d20917d5fd3))
* **lume:** print VM details as labeled fields in terminals ([#5358](https://github.com/trycua/cua/issues/5358)) ([d9998fb](https://github.com/trycua/cua/commit/d9998fb4af5d94f784209b0129b9f98c80088d5d))
* **lume:** pull parameterized OCI tar disk parts ([9c97c20](https://github.com/trycua/cua/commit/9c97c20ad8908bb9fbd26683f618253b7ca37c1c))
* **lume:** refuse a macOS guest start at the host's macOS guest limit ([#3958](https://github.com/trycua/cua/issues/3958)) ([69ca401](https://github.com/trycua/cua/commit/69ca401e2d6dcd713ba6ec5c52b9a2580a339625))
* **lume:** report a VM stopped once its guest stops on its own ([#4853](https://github.com/trycua/cua/issues/4853)) ([3d9879e](https://github.com/trycua/cua/commit/3d9879ee54e728d4a2fa2f787f0a7353d412a7a8)), closes [#4704](https://github.com/trycua/cua/issues/4704)
* **lume:** shell-escape remote command arguments in lume ssh ([#3879](https://github.com/trycua/cua/issues/3879)) ([#3911](https://github.com/trycua/cua/issues/3911)) ([b1c38d2](https://github.com/trycua/cua/commit/b1c38d2af14295c372f585c560612a9ab28cae91))
* **lume:** stop a VM in lume serve without ending the server ([#4662](https://github.com/trycua/cua/issues/4662)) ([25f63ee](https://github.com/trycua/cua/commit/25f63eea951c1ac31f7b71357ba4c9f849199cec))
* **lume:** verify VM owner before stopping ([524b7c4](https://github.com/trycua/cua/commit/524b7c43276fef51f9f01d9d74e6dfc2f6d9d519))
* **spaces:** reach macOS VMs over vsock, not Local Network or VPN routes (CUA-3139) ([#6380](https://github.com/trycua/cua/issues/6380)) ([37af9df](https://github.com/trycua/cua/commit/37af9dffdd0a79d9bcbcee0667832272b556435a))

## [0.6.1](https://github.com/trycua/cua/compare/lume-v0.6.0...lume-v0.6.1) (2026-10-04)


### Bug Fixes

* **lume:** share SSH event loop infrastructure ([#3272](https://github.com/trycua/cua/issues/3272)) ([ea4abe6](https://github.com/trycua/cua/commit/ea4abe672afc166fa42dcbd991e36749c44edf54))
* **spaces-macos:** make a spare Mac a Spaces host you can use from another Mac ([#4512](https://github.com/trycua/cua/issues/4512)) ([410578a](https://github.com/trycua/cua/commit/410578a4a18e91fbee5d0a169342e3fb669a5bb9))

## [0.6.0](https://github.com/trycua/cua/compare/lume-v0.5.3...lume-v0.6.0) (2026-10-01)


### Features

* **lume:** add macOS GPU passthrough ([#3070](https://github.com/trycua/cua/issues/3070)) ([3c1acf2](https://github.com/trycua/cua/commit/3c1acf27748c3e0f8ff71cd0c9ab072b1e160997))
* add immutable Driver and Lume nightly releases ([#3097](https://github.com/trycua/cua/issues/3097)) ([8cef90b](https://github.com/trycua/cua/commit/8cef90b7ce6f85793a0ca3a3ddc050eac01b6b83))
* add persistent Driver and Lume release channels ([#3102](https://github.com/trycua/cua/issues/3102)) ([0813659](https://github.com/trycua/cua/commit/0813659ac237cd46da21c2a51f9a95f27a3e7845))
* **lume:** support running without a VNC listener ([#3209](https://github.com/trycua/cua/issues/3209)) ([ab957bd](https://github.com/trycua/cua/commit/ab957bdb7566f7e137b00654cc01167d9e42af38))
* merge updated sdk from cua-staging ([#4397](https://github.com/trycua/cua/issues/4397)) ([9166817](https://github.com/trycua/cua/commit/9166817485ae53f3966935c13878a8196d79a399))
* **lume:** add force/timeout to stop and fix stuck stop for detached VMs ([#4235](https://github.com/trycua/cua/issues/4235)) ([14f66c8](https://github.com/trycua/cua/commit/14f66c849217b59c89d72b16e04148e0ab93aea2))

## [0.5.3](https://github.com/trycua/cua/compare/lume-v0.5.2...lume-v0.5.3) (2026-08-11)


### Bug Fixes

* **lume:** handle reused OCI disk layer digests ([#3066](https://github.com/trycua/cua/issues/3066)) ([69a5e38](https://github.com/trycua/cua/commit/69a5e38caea9f29538a1bc57cc6b79617d9a8af1))

## [0.5.2](https://github.com/trycua/cua/compare/lume-v0.5.1...lume-v0.5.2) (2026-08-11)


### Bug Fixes

* **lume:** bound stalled ARP lookups ([#2710](https://github.com/trycua/cua/issues/2710)) ([a410c7a](https://github.com/trycua/cua/commit/a410c7ab7e83a254604082628e705fa1580b5ca8))
* **lume:** tolerate missing terminal capabilities ([#2186](https://github.com/trycua/cua/issues/2186)) ([d7b29a9](https://github.com/trycua/cua/commit/d7b29a9b9520ce5164a92e89935bd365e663acca))

## [0.5.1](https://github.com/trycua/cua/compare/lume-v0.5.0...lume-v0.5.1) (2026-07-31)


### Bug Fixes

* **lume:** run macos installer on vm queue ([#2708](https://github.com/trycua/cua/issues/2708)) ([c4e150c](https://github.com/trycua/cua/commit/c4e150cd90151ad2330aad10e9e23c7cec507167))

## [0.5.0](https://github.com/trycua/cua/compare/lume-v0.4.0...lume-v0.5.0) (2026-07-28)


### Features

* **lume:** add live display attach and guest power commands ([#2642](https://github.com/trycua/cua/issues/2642)) ([57fae6a](https://github.com/trycua/cua/commit/57fae6aed0718a3948cbf575b5b04ad9b30d85cb))
* **lume:** add native file drag and drop ([faa0e1e](https://github.com/trycua/cua/commit/faa0e1e1d4e5bbcef1906189998df704e8cc2052))
* **lume:** add native macOS VM display ([#2641](https://github.com/trycua/cua/issues/2641)) ([7a5bc82](https://github.com/trycua/cua/commit/7a5bc829cd8b9a87ce67953bcf5adf4e3a5165a9))
* **lume:** open native display by default ([644c012](https://github.com/trycua/cua/commit/644c012835b69deb686e2a98fc93e65345eaa372))
* **lume:** support detached VM runs ([#2647](https://github.com/trycua/cua/issues/2647)) ([9b7797a](https://github.com/trycua/cua/commit/9b7797a8a72fa722f401d5e5a91a7fb7cb19ac6d))


### Bug Fixes

* **lume:** distinguish running VMs from resize recovery ([9a02db4](https://github.com/trycua/cua/commit/9a02db498e1729492b6823c1ff14f249e4a141d1))
* **lume:** make native clipboard actions reliable ([7ba697f](https://github.com/trycua/cua/commit/7ba697f1d35556cc754de9bdaed5c83050ca9af5))
* **lume:** prevent SSH promise lifecycle crash ([#2640](https://github.com/trycua/cua/issues/2640)) ([21e3524](https://github.com/trycua/cua/commit/21e352498b782dd0218cd5cb72a2d150cbfea174))
* **lume:** refresh live folder shares ([#2649](https://github.com/trycua/cua/issues/2649)) ([1be5ca1](https://github.com/trycua/cua/commit/1be5ca1e60442b5662118099077f8a671f9da595))

## [0.4.0](https://github.com/trycua/cua/compare/lume-v0.3.16...lume-v0.4.0) (2026-07-23)


### Features

* **lume:** add additional virtio-blk data disks ([a375b3f](https://github.com/trycua/cua/commit/a375b3ff1712a07233f14985de07072810caf498))
* **lume:** add schema-v3 product telemetry ([22ccc04](https://github.com/trycua/cua/commit/22ccc04ed09a4ac0b5fe24f0660ef2169e9acec5))
* **release:** automate Driver and Lume attribution ([#2267](https://github.com/trycua/cua/issues/2267)) ([5019927](https://github.com/trycua/cua/commit/50199272cff60b11df0374dd26db365338be5744))
