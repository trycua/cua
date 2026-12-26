# Changelog

## [0.12.0](https://github.com/trycua/cua/compare/sandbox-v0.11.18...sandbox-v0.12.0) (2026-12-26)


### ⚠ BREAKING CHANGES

* **cua-driver:** Use browser CDP for pages, click and press_key for gestures, get_desktop_state for display and pointer metadata, and set_agent_cursor for live cursor updates. Migrate Spaces, generated SDK bindings, CLI documentation, and test clients together.
* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903))

### Features

* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903)) ([cac33bb](https://github.com/trycua/cua/commit/cac33bb5539dcc09d25b077e517ff92372b89ab2))
* **cua-driver:** retire the page stack and consolidate desktop tools ([#10280](https://github.com/trycua/cua/issues/10280)) ([d283957](https://github.com/trycua/cua/commit/d2839575820c9eb8339412f42b1a704d81ee2919))


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.60 ([#8601](https://github.com/trycua/cua/issues/8601)) ([6e4dfc0](https://github.com/trycua/cua/commit/6e4dfc0a7089eade7fe92eec8e2f495b5825c960))
* **cua-sandbox:** accept cua-driver 0.61 ([#8617](https://github.com/trycua/cua/issues/8617)) ([d475fb1](https://github.com/trycua/cua/commit/d475fb11673750f5a85d5dc5aaa4e089525fdc6d))
* **cua-sandbox:** accept cua-driver 0.62 ([#8679](https://github.com/trycua/cua/issues/8679)) ([6feb735](https://github.com/trycua/cua/commit/6feb735385f8d9ef5e347129ce9f2d0256caedce))
* **cua-sandbox:** accept cua-driver 0.63 ([#8734](https://github.com/trycua/cua/issues/8734)) ([b333980](https://github.com/trycua/cua/commit/b333980b64003fd81d3a19e3606eb4abbdf3d17c))
* **cua-sandbox:** accept cua-driver 0.64 ([#8761](https://github.com/trycua/cua/issues/8761)) ([0df567e](https://github.com/trycua/cua/commit/0df567ee4abdcac8b979d80cd92b436b5885d9f9))
* **cua-sandbox:** accept cua-driver 0.65 ([#8823](https://github.com/trycua/cua/issues/8823)) ([a46bee8](https://github.com/trycua/cua/commit/a46bee83a1cbfdd0cfbe8cdaa487fc9e826ee3e1))
* **cua-sandbox:** accept cua-driver 0.66 ([#8835](https://github.com/trycua/cua/issues/8835)) ([c8bbac2](https://github.com/trycua/cua/commit/c8bbac2ede7bc01f29c4833b5e69fea2c79fdb0c))
* **cua-sandbox:** accept cua-driver 0.67 ([#8841](https://github.com/trycua/cua/issues/8841)) ([1b14778](https://github.com/trycua/cua/commit/1b14778d3a2dcb94f40294ae6c6f947b4c6187e1))
* **cua-sandbox:** accept cua-driver 0.68 ([#8847](https://github.com/trycua/cua/issues/8847)) ([d448582](https://github.com/trycua/cua/commit/d4485821966149ce0caadcd59fd3b1a161094557))
* **cua-sandbox:** accept cua-driver 0.69 ([#8868](https://github.com/trycua/cua/issues/8868)) ([55543f3](https://github.com/trycua/cua/commit/55543f3b670f19debfb9b78aa123c62bbd93e43e))
* **cua-sandbox:** accept cua-driver 0.70 ([#8939](https://github.com/trycua/cua/issues/8939)) ([b549615](https://github.com/trycua/cua/commit/b549615f70c13b501227d6befef3ed0e577a7dd9))
* **cua-sandbox:** accept cua-driver 0.71 ([#9042](https://github.com/trycua/cua/issues/9042)) ([d672da5](https://github.com/trycua/cua/commit/d672da5b549843c54102325c162ec9d599566fd3))
* **cua-sandbox:** accept cua-driver 0.72 ([#9068](https://github.com/trycua/cua/issues/9068)) ([fcd8999](https://github.com/trycua/cua/commit/fcd899933de7ab679bd39ac312ec99feff937b16))
* **cua-sandbox:** accept cua-driver 0.73 ([#9114](https://github.com/trycua/cua/issues/9114)) ([57f6d8b](https://github.com/trycua/cua/commit/57f6d8b56a92043a2f2c4721692e6d68ad9f12d8))
* **cua-sandbox:** accept cua-driver 0.74 ([#9295](https://github.com/trycua/cua/issues/9295)) ([3c3bae5](https://github.com/trycua/cua/commit/3c3bae5dfe3314f2dbf19ae8adfb63f538248718))
* **cua-sandbox:** accept cua-driver 0.75 ([#9402](https://github.com/trycua/cua/issues/9402)) ([8a75ec4](https://github.com/trycua/cua/commit/8a75ec446350adf620b0f8300476a89bf287d01c))
* **cua-sandbox:** accept cua-driver 0.76 ([#9454](https://github.com/trycua/cua/issues/9454)) ([db39108](https://github.com/trycua/cua/commit/db39108e5e50b6c572d9ce1b34c96d66079391f1))
* **cua-sandbox:** accept cua-driver 0.77 ([#9749](https://github.com/trycua/cua/issues/9749)) ([0e217ee](https://github.com/trycua/cua/commit/0e217ee0da1d94b3e3a1c0bf41c395cf6c101929))
* **cua-sandbox:** accept cua-driver 0.78 ([#9809](https://github.com/trycua/cua/issues/9809)) ([9d455b1](https://github.com/trycua/cua/commit/9d455b16e6484ed3e9b936db908a7615a004789a))
* **cua-sandbox:** accept cua-driver 0.79 ([#9835](https://github.com/trycua/cua/issues/9835)) ([b32f32d](https://github.com/trycua/cua/commit/b32f32d618b7e617e868b4c175b56a20f8249430))
* **cua-sandbox:** accept cua-driver 0.80 ([#9860](https://github.com/trycua/cua/issues/9860)) ([2bd06ac](https://github.com/trycua/cua/commit/2bd06ac263b25f83e1973ea874a326a4f8295613))
* **cua-sandbox:** accept cua-driver 0.81 ([#9878](https://github.com/trycua/cua/issues/9878)) ([d532ee3](https://github.com/trycua/cua/commit/d532ee38d782f100f77bcf49726dd8a2a007e5f0))
* **cua-sandbox:** accept cua-driver 0.82 ([#9891](https://github.com/trycua/cua/issues/9891)) ([dfd6490](https://github.com/trycua/cua/commit/dfd64909d38ec2984e4883858842b21dcfc777a2))
* **cua-sandbox:** accept cua-driver 0.83 ([#9941](https://github.com/trycua/cua/issues/9941)) ([7ca559e](https://github.com/trycua/cua/commit/7ca559e17d2962ede709a20dc7d77a0d62e78be9))
* **cua-sandbox:** accept cua-driver 0.84 ([#9985](https://github.com/trycua/cua/issues/9985)) ([db1545f](https://github.com/trycua/cua/commit/db1545f31c7345f5a89242a43f379058b6a22781))
* **cua-sandbox:** accept cua-driver 0.85 ([#10108](https://github.com/trycua/cua/issues/10108)) ([ab2b0dc](https://github.com/trycua/cua/commit/ab2b0dc38305686097e67666e617d26c94c569a7))
* **cua-sandbox:** accept cua-driver 0.86 ([#10282](https://github.com/trycua/cua/issues/10282)) ([5f2d68e](https://github.com/trycua/cua/commit/5f2d68e6e5e39a0d887f0b550f20c2d9dc7fd01c))
* **cua-sandbox:** check adb start-server exit code and handle invalid QMP JSON frames ([#10339](https://github.com/trycua/cua/issues/10339)) ([aec4c55](https://github.com/trycua/cua/commit/aec4c55ac7d480e814ade44a44ecec6b8d65d55c))
* **cua-sandbox:** stage installer downloads privately and verify them ([#8573](https://github.com/trycua/cua/issues/8573)) ([#8590](https://github.com/trycua/cua/issues/8590)) ([83a764e](https://github.com/trycua/cua/commit/83a764e79bc93491f2f1ca0d0a380e8b1e97df0a))
* **cua:** retire cua-agent package and remove workspace dependencies ([#9806](https://github.com/trycua/cua/issues/9806)) ([8efbf70](https://github.com/trycua/cua/commit/8efbf7065cc2f3a302331cc053cd9aebbef1e4c7))
* **deps:** remediate open High/Critical Dependabot alerts (litellm, dhcp) and clear Medium Python lockfile alerts [CUA-5212] ([#9759](https://github.com/trycua/cua/issues/9759)) ([cbc91d3](https://github.com/trycua/cua/commit/cbc91d3ab2a93b615a37df27f266eb955e5ba1df))
* **deps:** upgrade fastmcp to &gt;=3.4.10 for Dependabot alert [#2305](https://github.com/trycua/cua/issues/2305) ([#9777](https://github.com/trycua/cua/issues/9777)) ([e668128](https://github.com/trycua/cua/commit/e668128e5db028dd2ecec2f0b75e5c41803a83b4))
* **sandbox:** report Lume checkpoint creation time instead of call time ([#10209](https://github.com/trycua/cua/issues/10209)) ([14bf8a0](https://github.com/trycua/cua/commit/14bf8a0d0dafcde304d7d08ccedc9b13eeade3d3)), closes [#4954](https://github.com/trycua/cua/issues/4954)
* **sandbox:** validate QEMURuntime mode and mode-specific options (CUA-5356) ([#10283](https://github.com/trycua/cua/issues/10283)) ([4963831](https://github.com/trycua/cua/commit/496383171ac7a563b265abbef5f0e6ba0caeac9f)), closes [#3160](https://github.com/trycua/cua/issues/3160)

## [0.11.18](https://github.com/trycua/cua/compare/sandbox-v0.11.17...sandbox-v0.11.18) (2026-11-22)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.59 ([#8531](https://github.com/trycua/cua/issues/8531)) ([fc65652](https://github.com/trycua/cua/commit/fc6565225647eee294e38f40191454f39d7c81aa))

## [0.11.17](https://github.com/trycua/cua/compare/sandbox-v0.11.16...sandbox-v0.11.17) (2026-11-22)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.58 ([#8502](https://github.com/trycua/cua/issues/8502)) ([2a15e14](https://github.com/trycua/cua/commit/2a15e141e23d72eb3c73df9a289d2cf079033516))

## [0.11.16](https://github.com/trycua/cua/compare/sandbox-v0.11.15...sandbox-v0.11.16) (2026-11-21)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.57 ([#8496](https://github.com/trycua/cua/issues/8496)) ([559d62c](https://github.com/trycua/cua/commit/559d62cff589da10caef3f7e868fc6bd8e621212))

## [0.11.15](https://github.com/trycua/cua/compare/sandbox-v0.11.14...sandbox-v0.11.15) (2026-11-20)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.56 ([#8376](https://github.com/trycua/cua/issues/8376)) ([d8b1a15](https://github.com/trycua/cua/commit/d8b1a151b997e78cbcf85d478baf2c40a28b14da))

## [0.11.14](https://github.com/trycua/cua/compare/sandbox-v0.11.13...sandbox-v0.11.14) (2026-11-20)


### Bug Fixes

* **deps:** python security bumps (Twisted, pypdf, filelock, virtualenv, litellm, transformers, pyasn1, GitPython, fsspec, joserfc, black, langgraph-sdk) ([#8312](https://github.com/trycua/cua/issues/8312)) ([ee59258](https://github.com/trycua/cua/commit/ee592588b4a6ff6fc8ea929a4354dcb62c64076f))

## [0.11.13](https://github.com/trycua/cua/compare/sandbox-v0.11.12...sandbox-v0.11.13) (2026-11-20)


### Bug Fixes

* **deps:** bump mcp to 1.30.0+ (GHSA-qx49-fqc8-xw99) ([#8300](https://github.com/trycua/cua/issues/8300)) ([3d9c32f](https://github.com/trycua/cua/commit/3d9c32fc21e9e9326b330da26e230f8f56c69c0b))

## [0.11.12](https://github.com/trycua/cua/compare/sandbox-v0.11.11...sandbox-v0.11.12) (2026-11-20)


### Bug Fixes

* **deps:** bump aiohttp to 3.14.5 (44 Dependabot alerts) ([#8309](https://github.com/trycua/cua/issues/8309)) ([006c897](https://github.com/trycua/cua/commit/006c897412aef0820e43a67beab8fe262a4a9886))

## [0.11.11](https://github.com/trycua/cua/compare/sandbox-v0.11.10...sandbox-v0.11.11) (2026-11-19)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.55 ([#8210](https://github.com/trycua/cua/issues/8210)) ([53df2e4](https://github.com/trycua/cua/commit/53df2e420a143ab4eb56e433c923c02e00c652e5))

## [0.11.10](https://github.com/trycua/cua/compare/sandbox-v0.11.9...sandbox-v0.11.10) (2026-11-18)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.54 ([#8162](https://github.com/trycua/cua/issues/8162)) ([d4de173](https://github.com/trycua/cua/commit/d4de1736c29f754ae5b0cf607f8fc227118a0698))

## [0.11.9](https://github.com/trycua/cua/compare/sandbox-v0.11.8...sandbox-v0.11.9) (2026-11-17)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.53 ([#8042](https://github.com/trycua/cua/issues/8042)) ([fcc16eb](https://github.com/trycua/cua/commit/fcc16ebb629eb20a9f1279421185620ca14aa0e5))

## [0.11.8](https://github.com/trycua/cua/compare/sandbox-v0.11.7...sandbox-v0.11.8) (2026-11-16)


### Bug Fixes

* **sandbox:** honor shell timeout on Android ADB transport ([#7981](https://github.com/trycua/cua/issues/7981)) ([bf75fc9](https://github.com/trycua/cua/commit/bf75fc924950f760cdab877ae99e9bb01a865575))

## [0.11.7](https://github.com/trycua/cua/compare/sandbox-v0.11.6...sandbox-v0.11.7) (2026-11-15)


### Bug Fixes

* **sandbox:** preserve registry identity for QEMU image layers ([#7865](https://github.com/trycua/cua/issues/7865)) ([2509cba](https://github.com/trycua/cua/commit/2509cba9f3769807c7fb3a5c752de93e5f6697a1))

## [0.11.6](https://github.com/trycua/cua/compare/sandbox-v0.11.5...sandbox-v0.11.6) (2026-11-15)


### Bug Fixes

* **cua-sandbox:** allow cua-driver 0.52 in the driver extra ([#7840](https://github.com/trycua/cua/issues/7840)) ([a7d3173](https://github.com/trycua/cua/commit/a7d317373f80372c0bc93a130c0e22f5383ba61d))

## [0.11.5](https://github.com/trycua/cua/compare/sandbox-v0.11.4...sandbox-v0.11.5) (2026-11-15)


### Bug Fixes

* **cua-sandbox:** allow cua-driver 0.51 ([#7781](https://github.com/trycua/cua/issues/7781)) ([1569bea](https://github.com/trycua/cua/commit/1569bea5977d61d38b5f341bb7632cc809e2f464))

## [0.11.4](https://github.com/trycua/cua/compare/sandbox-v0.11.3...sandbox-v0.11.4) (2026-11-14)


### Bug Fixes

* **cua-sandbox:** allow cua-driver 0.50 ([#7767](https://github.com/trycua/cua/issues/7767)) ([e31ab77](https://github.com/trycua/cua/commit/e31ab7705de2806bd22492b70867cb5fb767f224))

## [0.11.3](https://github.com/trycua/cua/compare/sandbox-v0.11.2...sandbox-v0.11.3) (2026-11-14)


### Bug Fixes

* **core:** upgrade dnspython and the OpenTelemetry stack (CVE-2026-128089, CVE-2026-126360) ([#7699](https://github.com/trycua/cua/issues/7699)) ([79c4a8d](https://github.com/trycua/cua/commit/79c4a8dd7e0de599cd29739f6c04523aca54835c))

## [0.11.2](https://github.com/trycua/cua/compare/sandbox-v0.11.1...sandbox-v0.11.2) (2026-11-13)


### Bug Fixes

* **deps:** upgrade pillow to 13.0.0 and soupsieve to 4.1 (CVE-2026-128066, CVE-2026-128067, CVE-2026-126190) ([#7598](https://github.com/trycua/cua/issues/7598)) ([4d14f88](https://github.com/trycua/cua/commit/4d14f88d9482528ea0e9bdf2c7020d002bcd488d))

## [0.11.1](https://github.com/trycua/cua/compare/sandbox-v0.11.0...sandbox-v0.11.1) (2026-11-13)


### Bug Fixes

* **cua-sandbox:** let the driver extra install Cua Driver 0.48 and 0.49 ([#7588](https://github.com/trycua/cua/issues/7588)) ([db29132](https://github.com/trycua/cua/commit/db29132bcf91da170cd7fd98fe7129db08d80c91))

## [0.11.0](https://github.com/trycua/cua/compare/sandbox-v0.10.2...sandbox-v0.11.0) (2026-11-13)


### Features

* **cua:** Windows 11 on Apple silicon built locally, ISO downloaded automatically (QEMU+HVF); Windows 10, Server 2019 and 2025 from an ISO ([#6631](https://github.com/trycua/cua/issues/6631)) ([49bf362](https://github.com/trycua/cua/commit/49bf362196b9dc8b420e11f771969cd6d61a1f8c))

## [0.10.2](https://github.com/trycua/cua/compare/sandbox-v0.10.1...sandbox-v0.10.2) (2026-11-12)


### Bug Fixes

* **sandbox:** unpin cua-driver in the driver extra so installs resolve ([#7464](https://github.com/trycua/cua/issues/7464)) ([934d527](https://github.com/trycua/cua/commit/934d527c41320cd17461367f6fe171175eb2b978))

## [0.10.1](https://github.com/trycua/cua/compare/sandbox-v0.10.0...sandbox-v0.10.1) (2026-11-10)


### Bug Fixes

* **sandbox:** forward time_to_start to the local runtime's readiness budget ([#7304](https://github.com/trycua/cua/issues/7304)) ([6086a10](https://github.com/trycua/cua/commit/6086a10126945c1079b5069a720436aab32a2bf6))

## [0.10.0](https://github.com/trycua/cua/compare/sandbox-v0.9.1...sandbox-v0.10.0) (2026-11-10)


### Features

* compat gateways for E2B and Daytona, Hetzner as your own cloud, the elastic pool, cua share and the public relay ([#5778](https://github.com/trycua/cua/issues/5778)) ([d4f3f80](https://github.com/trycua/cua/commit/d4f3f8063d7b30a3b3bda2b4c05c565a9dfcb460))
* **spaces:** Secure Spaces, child Spaces, conformance, space jobs and the macOS developer-tools image, behind experiments ([#6306](https://github.com/trycua/cua/issues/6306)) ([4715a72](https://github.com/trycua/cua/commit/4715a723a450610cdf77f688776c1fdd40660149))


### Bug Fixes

* **sandbox:** the [driver] extra installs the current cua-driver (0.37.0) (CUA-1902) ([#5533](https://github.com/trycua/cua/issues/5533)) ([34f3279](https://github.com/trycua/cua/commit/34f3279247e0e910e4896ee33c499beafdb7ab9a))
* **sdk:** delete the Fleet SDK, pools and claims from the Rust SDK, cua-sandbox, Cua Bench and the apps (CUA-1836) ([#5488](https://github.com/trycua/cua/issues/5488)) ([348c47c](https://github.com/trycua/cua/commit/348c47cc30b1d222844480838ccc4acf53f7a511))
* **security:** distrust the compromised eMudhra intermediates in every Cua client (CUA-1948) ([#5622](https://github.com/trycua/cua/issues/5622)) ([149ea51](https://github.com/trycua/cua/commit/149ea51c613cc840c3760dec822c57b7e65df05a))
* **spaces:** say computer instead of machine (CUA-1863) ([#5508](https://github.com/trycua/cua/issues/5508)) ([5cbe31c](https://github.com/trycua/cua/commit/5cbe31c7109fa70eb596b6bde3b5964449e8676e))

## [0.9.1](https://github.com/trycua/cua/compare/sandbox-v0.9.0...sandbox-v0.9.1) (2026-10-19)


### Bug Fixes

* post-launch CI follow-ups ([#4405](https://github.com/trycua/cua/issues/4405)) ([352507b](https://github.com/trycua/cua/commit/352507b6c03162ab286b21d5ed509125cc3daece))
* lock the cua SDK checkout at 0.3.1 ([#4593](https://github.com/trycua/cua/issues/4593)) ([fcb386f](https://github.com/trycua/cua/commit/fcb386f4f958d1357af31ccb0056376f06d9db37))
* **python:** cua-sandbox, cua-bench and the playground no longer depend on Fleet; remove cua-train (CUA-1834) ([#5445](https://github.com/trycua/cua/issues/5445)) ([7733289](https://github.com/trycua/cua/commit/773328941ead1b83a616e8b6c5a5ac4851af7114))
* **sandbox:** report directory types in file listings ([#5175](https://github.com/trycua/cua/issues/5175)) ([1e53b1c](https://github.com/trycua/cua/commit/1e53b1cef43a650ff35a7299c470963244b84ce0))
* **sandbox:** roll back partially opened tunnels ([#5174](https://github.com/trycua/cua/issues/5174)) ([ca6a0e2](https://github.com/trycua/cua/commit/ca6a0e21050966e8ed6a3404b7ba2843b1cf6878))
* stop Cua Cloud (on="cloud") with a clear "Cua Cloud has ended" error (CUA-1854) ([#5415](https://github.com/trycua/cua/issues/5415)) ([5d78ec8](https://github.com/trycua/cua/commit/5d78ec8b7705d942a3d260b276bcce76614a634c))

## [0.9.0](https://github.com/trycua/cua/compare/sandbox-v0.8.0...sandbox-v0.9.0) (2026-10-01)


### ⚠ BREAKING CHANGES

* **sandbox:** Sandbox.create runs locally unless local=False; the localhost module and the computer_server, http, local and websocket transports are removed.

### Features

* merge updated sdk from cua-staging ([#4397](https://github.com/trycua/cua/issues/4397)) ([9166817](https://github.com/trycua/cua/commit/9166817485ae53f3966935c13878a8196d79a399))
* **sandbox:** run on the cua SDK, local by default ([#4413](https://github.com/trycua/cua/issues/4413)) ([203cd1e](https://github.com/trycua/cua/commit/203cd1eebd3cc9f8e4706b7af7ab33e9ec578afe))

### Behaviour changes

* **sandbox:** sandboxes are local by default. `Sandbox.create` / `Sandbox.ephemeral` without `on=`/`local=` follow the user default (`CUA_DEFAULT_ON`, else `cua config set default.on cloud`, else local; the built-in local default shows a one-time notice, hidden by `CUA_QUIET_DEFAULT=1`). Pass `on="cloud"`/`local=False` (or `cloud=CloudOptions(...)`, which implies the cloud) for the cloud. For compatibility, omitting both while passing a cloud-only argument (a Fleet `pool`, `warm`, `max_pool_size`, `claim_ttl`, `claim_spec`, `api_key`, ...) still runs in the cloud with a `DeprecationWarning`. `local=True` together with `cloud=`, or `on=` contradicting `local=`, raises `InvalidArgument`. Without cloud credentials, a cloud that came from the default says how to switch back (`cua config set default.on local`).
* **sandbox:** `Sandbox.create` / `ephemeral` / `sandbox()` take `on=`, `kind=` (`auto`, `container`, `vm`) and `runtime=` as an engine name (local `gvisor`, `runc`, `qemu`, `lume`; cloud `gvisor`, `kubevirt`), validated by the cua SDK: a combination that does not exist raises `InvalidPlacement` (an `InvalidArgument`) listing the valid values. `CUA_DEFAULT_KIND` / `CUA_DEFAULT_RUNTIME` and `default.kind` / `default.runtime` fill unset values when they fit. A `Runtime` object keeps working as before. `SandboxInfo` gains `kind` and `runtime`; `Sandbox.list(location="local"|"cloud")` is the same filter as `local=`.
* **sandbox:** `Sandbox.suspend` / `resume` / `restart` on a cloud sandbox raise `Unsupported` (a `NotImplementedError`): Fleet cannot suspend a single sandbox. They no longer scale a pool named after the sandbox. With `local` omitted, these and `connect` / `get_info` / `delete` pick the local sandbox of that name when one exists.
* **sandbox:** `Sandbox.list()` lists local and cloud sandboxes by default (`local=True` / `local=False` filter; `all=` is deprecated), each row with `location`. The cloud part never fails it (silent without credentials, a warning after 5 s or on error) and reads the OS keychain only when the SDK's session marker says a session is stored (for sessions from before this release, run `cua auth status` once). `Sandbox.resume(name)` of a running cloud sandbox reconnects.
* **sandbox:** `SandboxInfo.location` says where a sandbox runs.
* **sandbox:** `Image.from_registry(ref)` is literal: `ubuntu:24.04` is Docker Hub's image, never the canonical Linux alias.

## [0.8.0](https://github.com/trycua/cua/compare/sandbox-v0.7.0...sandbox-v0.8.0) (2026-09-15)


### Features

* **sandbox:** OSWorld disks on Fleet via agent_type="osworld" + "Run OSWorld on Fleet" guide ([#3686](https://github.com/trycua/cua/issues/3686)) ([db8ba21](https://github.com/trycua/cua/commit/db8ba214b6fb954d5d2044a54261552dda5ddaf5))


### Bug Fixes

* **sandbox:** keep Image file sizes JSON-safe ([#3839](https://github.com/trycua/cua/issues/3839)) ([1d6e81e](https://github.com/trycua/cua/commit/1d6e81ea513a06a29a8e756bbc8ff26d64e03a02))

## [0.7.0](https://github.com/trycua/cua/compare/sandbox-v0.6.0...sandbox-v0.7.0) (2026-09-11)


### Features

* **sandbox:** use shared Driver MCP client ([#3718](https://github.com/trycua/cua/issues/3718)) ([d1ac400](https://github.com/trycua/cua/commit/d1ac40014457556c9d66a4d791fa40a8db5b9d68))

## [0.6.0](https://github.com/trycua/cua/compare/sandbox-v0.5.0...sandbox-v0.6.0) (2026-09-10)


### ⚠ BREAKING CHANGES

* **cua-driver:** ClickInput now requires target, position, and delivery_mode; click returns ActionResult directly and raises typed tool errors for refusals.

### Features

* **cua-driver:** expose typed native-window SDK flow ([#3683](https://github.com/trycua/cua/issues/3683)) ([75b04aa](https://github.com/trycua/cua/commit/75b04aac03ed6cb1e08c41b2384595e5c5ab2d9f))
* **sandbox:** connect typed Driver through explicit MCP carrier ([#3693](https://github.com/trycua/cua/issues/3693)) ([dc3d35c](https://github.com/trycua/cua/commit/dc3d35cb40cacceb6d9cc08c61940204ca076a3f))


### Bug Fixes

* **sandbox:** align optional Driver dependency with 0.26.0 ([#3699](https://github.com/trycua/cua/issues/3699)) ([2b748f6](https://github.com/trycua/cua/commit/2b748f64335cb2bf204e9f96d90346460a4419ab))
* **sandbox:** drain MCP responses before cancellation teardown ([#3696](https://github.com/trycua/cua/issues/3696)) ([07e36a3](https://github.com/trycua/cua/commit/07e36a3f05d88ca8be3a04454b8738f81c9d92f6))

## [0.5.0](https://github.com/trycua/cua/compare/sandbox-v0.4.3...sandbox-v0.5.0) (2026-09-09)


### Features

* **cua-driver:** integrate typed Driver access with Fleet Sandbox ([#3654](https://github.com/trycua/cua/issues/3654)) ([c9c29dc](https://github.com/trycua/cua/commit/c9c29dcffea354e3ae0cf75927845e79c9d38028))
* **cua-sandbox:** add signed service URLs ([#3508](https://github.com/trycua/cua/issues/3508)) ([8ab33c7](https://github.com/trycua/cua/commit/8ab33c739f74cd6e7b0a321b7e75ac7b795b4216))
* **sandbox:** add an optional compatible Driver SDK extra ([#3678](https://github.com/trycua/cua/issues/3678)) ([80f2dee](https://github.com/trycua/cua/commit/80f2dee09bca5e44ae6ac6ff3dc0ae81cf91d820))
* **sandbox:** define the Image API contract ([#3327](https://github.com/trycua/cua/issues/3327)) ([a525001](https://github.com/trycua/cua/commit/a52500167b8518dba137abf0b33ea59a504e161d))


### Bug Fixes

* **cua-sandbox:** honor Fleet request timeouts ([#3381](https://github.com/trycua/cua/issues/3381)) ([a925ffa](https://github.com/trycua/cua/commit/a925ffa25e6ea13388e8bead02237785b46e1b4a))
* **sandbox:** manage package releases with Release Please ([#3675](https://github.com/trycua/cua/issues/3675)) ([f880ac4](https://github.com/trycua/cua/commit/f880ac42540d7be6231b89c75115749923fa21be))

## Changelog

Release Please maintains entries for releases after the migration from
`sandbox-v0.4.3`. Earlier releases remain available in the repository's GitHub
release history.
