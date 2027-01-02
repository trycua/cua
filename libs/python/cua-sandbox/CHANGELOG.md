# Changelog

## [0.12.0](https://github.com/trycua/cua/compare/sandbox-v0.11.18...sandbox-v0.12.0) (2027-01-02)


### ⚠ BREAKING CHANGES

* **cua-driver:** Use browser CDP for pages, click and press_key for gestures, get_desktop_state for display and pointer metadata, and set_agent_cursor for live cursor updates. Migrate Spaces, generated SDK bindings, CLI documentation, and test clients together.
* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903))

### Features

* **cua-driver:** flatten permissioning into 2-layer daemon and optional UI SDK ([#11928](https://github.com/trycua/cua/issues/11928)) ([0e5ca9c](https://github.com/trycua/cua/commit/0e5ca9c1ffd2bc61f451a33e93d7eb32f0c2553f))
* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903)) ([cac33bb](https://github.com/trycua/cua/commit/cac33bb5539dcc09d25b077e517ff92372b89ab2))
* **cua-driver:** retire the page stack and consolidate desktop tools ([#10280](https://github.com/trycua/cua/issues/10280)) ([d283957](https://github.com/trycua/cua/commit/d2839575820c9eb8339412f42b1a704d81ee2919))
* **cua-sdk:** download a byte range of a guest file ([#11986](https://github.com/trycua/cua/issues/11986)) ([b67177a](https://github.com/trycua/cua/commit/b67177ac5fab1aaf79f0919c40e2d5f4dafb4911))


### Bug Fixes

* **cua-bench,cua-sandbox:** run commands once, keep keys on one server and find directories ([#11451](https://github.com/trycua/cua/issues/11451)) ([2492289](https://github.com/trycua/cua/commit/2492289c3df31da6c82e25c0b167af60a1b0e0e5))
* **cua-e2b, cua-sandbox, cua-sandbox-apps:** keep env, metadata and input state right when steps fail or overlap ([#11199](https://github.com/trycua/cua/issues/11199)) ([276d1ac](https://github.com/trycua/cua/commit/276d1acf72213d7a86293815251ac525c62c3c19))
* **cua-sandbox, cua-core:** leave no sandbox, port, connection or VM behind after a failure ([#11173](https://github.com/trycua/cua/issues/11173)) ([a24dcef](https://github.com/trycua/cua/commit/a24dcef258e3955a39592b945cbd9f815112affb))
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
* **cua-sandbox:** accept cua-driver 0.87 ([#10568](https://github.com/trycua/cua/issues/10568)) ([0209b7a](https://github.com/trycua/cua/commit/0209b7af8bb8c1fa4f62a39f3369496a82b5fdd3))
* **cua-sandbox:** accept cua-driver 0.88 ([#11067](https://github.com/trycua/cua/issues/11067)) ([62cac05](https://github.com/trycua/cua/commit/62cac05b1a9088d02f3f1c34ecb0776010470274))
* **cua-sandbox:** accept cua-driver 0.89 ([#11336](https://github.com/trycua/cua/issues/11336)) ([741c08d](https://github.com/trycua/cua/commit/741c08d1806d6cbbf7a910098f7c8e9954fb281d))
* **cua-sandbox:** accept cua-driver 0.90 ([#11462](https://github.com/trycua/cua/issues/11462)) ([564702a](https://github.com/trycua/cua/commit/564702a0630be32824c68b8dea4c6c8e7b6df196))
* **cua-sandbox:** accept cua-driver 0.91 ([#11539](https://github.com/trycua/cua/issues/11539)) ([fa660e6](https://github.com/trycua/cua/commit/fa660e6902e69f75851fffaa4eaf892ca261083f))
* **cua-sandbox:** accept cua-driver 0.92 ([#11592](https://github.com/trycua/cua/issues/11592)) ([d12ae01](https://github.com/trycua/cua/commit/d12ae01fa0af944227f26e00b574351105250662))
* **cua-sandbox:** bind Python QEMU QMP control sockets over private UNIX sockets ([#10762](https://github.com/trycua/cua/issues/10762)) ([6dd790c](https://github.com/trycua/cua/commit/6dd790c1876ec05af174b5f00d1e6af4ad1272e1))
* **cua-sandbox:** carry a signed-URL token into the noVNC websocket at the root ([#11902](https://github.com/trycua/cua/issues/11902)) ([d5cff00](https://github.com/trycua/cua/commit/d5cff0049634c1f28b2d559f89ae3017ad20ddb0))
* **cua-sandbox:** check adb start-server exit code and handle invalid QMP JSON frames ([#10339](https://github.com/trycua/cua/issues/10339)) ([aec4c55](https://github.com/trycua/cua/commit/aec4c55ac7d480e814ade44a44ecec6b8d65d55c))
* **cua-sandbox:** delete only QEMU session overlays the runtime created ([#10574](https://github.com/trycua/cua/issues/10574)) ([6c905b0](https://github.com/trycua/cua/commit/6c905b0d3f2bc6a5906bf6a10f8323d4a036acb6))
* **cua-sandbox:** drop stale path query parameter in noVNC page URL ([#11943](https://github.com/trycua/cua/issues/11943)) ([3be70c4](https://github.com/trycua/cua/commit/3be70c4611e097f14161935d8fbb2e4adfe5c42b))
* **cua-sandbox:** drop vulnerable tar, extract-zip and file-type from Bubblewrap ([#10911](https://github.com/trycua/cua/issues/10911)) ([aacbf69](https://github.com/trycua/cua/commit/aacbf695283231dc0f79cedb9cac8161289ce1a2))
* **cua-sandbox:** enforce ownership checks for Docker, Tart, and Hyper-V and parameterize PowerShell calls ([#10746](https://github.com/trycua/cua/issues/10746)) ([ff5074a](https://github.com/trycua/cua/commit/ff5074ac65e733c38b2cdde193c8fd9e4fc3761b))
* **cua-sandbox:** give Android sandboxes started together their own emulator ([#11838](https://github.com/trycua/cua/issues/11838)) ([196a5e4](https://github.com/trycua/cua/commit/196a5e407088cb8bff84e64cffa101ff471fcab8))
* **cua-sandbox:** harden QEMU disk admission, loopback bindings, WSL execution, and PID stop ([#10728](https://github.com/trycua/cua/issues/10728)) ([9913d5b](https://github.com/trycua/cua/commit/9913d5bed6d94ea2a19def266df6e8084de7a9d2))
* **cua-sandbox:** include the name of a copied file in the image cache key ([#11740](https://github.com/trycua/cua/issues/11740)) ([c24e5cf](https://github.com/trycua/cua/commit/c24e5cf0094c511b0d320767cb877c96008e6bc6))
* **cua-sandbox:** install APKs from URLs that do not end in .apk ([#11769](https://github.com/trycua/cua/issues/11769)) ([e663dd0](https://github.com/trycua/cua/commit/e663dd02db591961904f6831892b99b97c37c8c3))
* **cua-sandbox:** isolate per-call QEMU overlay ownership and reuse WSL2 native runtime ([#10581](https://github.com/trycua/cua/issues/10581)) ([16c1ea2](https://github.com/trycua/cua/commit/16c1ea279a2d40a9d2172de4fd6614a3d7d67f80))
* **cua-sandbox:** keep a sandbox when another create uses its name ([#11248](https://github.com/trycua/cua/issues/11248)) ([d588194](https://github.com/trycua/cua/commit/d5881943ef021d920f5d511b2c2e7de48e0ee525))
* **cua-sandbox:** keep blocking ephemeral sandboxes alive for the with body ([#10573](https://github.com/trycua/cua/issues/10573)) ([51386b5](https://github.com/trycua/cua/commit/51386b558e84f452a0e808378fdece48873133e8))
* **cua-sandbox:** keep SSH tunnels open and stop truncating transfers ([#10822](https://github.com/trycua/cua/issues/10822)) ([e19a9e1](https://github.com/trycua/cua/commit/e19a9e112ff923e1fca1ac625c50535e603fcbcf))
* **cua-sandbox:** keep state files private and pin pwa2apk ([#10852](https://github.com/trycua/cua/issues/10852)) ([848c66f](https://github.com/trycua/cua/commit/848c66f2b6a192d111744063b44c17fb0d406d94))
* **cua-sandbox:** keep the guest's files when a VM is created again by name ([#11889](https://github.com/trycua/cua/issues/11889)) ([73c4557](https://github.com/trycua/cua/commit/73c45576e2fa73ea26eea412da4c4408afc4d409))
* **cua-sandbox:** keep the VM when suspend fails, and never write to a caller's disk ([#10845](https://github.com/trycua/cua/issues/10845)) ([aef755f](https://github.com/trycua/cua/commit/aef755fce7390fd32908e98d6d406b6357df4952))
* **cua-sandbox:** keep tunnels and services working without cua-spacesd ([#11776](https://github.com/trycua/cua/issues/11776)) ([3b66917](https://github.com/trycua/cua/commit/3b6691702a3392cb02f821758fe4bd076f10b8f2))
* **cua-sandbox:** make QMP mouse clicks reach the guest ([#11798](https://github.com/trycua/cua/issues/11798)) ([1e1c13d](https://github.com/trycua/cua/commit/1e1c13d831c4b0cabf7b18987b5a8b2041f3e640))
* **cua-sandbox:** make tunnels, services, MCP and the driver work in the blocking API ([#11664](https://github.com/trycua/cua/issues/11664)) ([e0b2012](https://github.com/trycua/cua/commit/e0b2012f93ccf1764db2110d6926c9a1b02f2eac))
* **cua-sandbox:** make uv_install work on Linux and macOS VM images ([#11810](https://github.com/trycua/cua/issues/11810)) ([033877b](https://github.com/trycua/cua/commit/033877bbe050b2a96ea4811d082f2ef1895e3aac))
* **cua-sandbox:** match QMP replies to their command by id ([#11959](https://github.com/trycua/cua/issues/11959)) ([24e1760](https://github.com/trycua/cua/commit/24e17606d85031bf89c3552d082dc54936095dcf))
* **cua-sandbox:** name the guest's OS in info() after a reconnect ([#11866](https://github.com/trycua/cua/issues/11866)) ([017a590](https://github.com/trycua/cua/commit/017a5900fc79595c0cf072f83141f62280401af3))
* **cua-sandbox:** normalize bare carriage returns in QMP type_text ([#11681](https://github.com/trycua/cua/issues/11681)) ([903b124](https://github.com/trycua/cua/commit/903b124984d193bf232a53625c96ac350db5e26a))
* **cua-sandbox:** pin pwa2apk in the cloud-init script ([#10863](https://github.com/trycua/cua/issues/10863)) ([8f89d24](https://github.com/trycua/cua/commit/8f89d2412cabb7a2d76abe7250dcb31a7884edca))
* **cua-sandbox:** pin SSH host keys, stage QEMU images atomically, and guard Android AVD ownership ([#10804](https://github.com/trycua/cua/issues/10804)) ([2a69c9d](https://github.com/trycua/cua/commit/2a69c9d8c7c9740d966c7ad3100d70cc78ab74e3))
* **cua-sandbox:** press and release the mouse where the pointer is ([#12001](https://github.com/trycua/cua/issues/12001)) ([e2c7705](https://github.com/trycua/cua/commit/e2c7705098b53f543bef68818adcd5c49d58a21d))
* **cua-sandbox:** recognize IPv6 loopback as the local Lume host ([#11914](https://github.com/trycua/cua/issues/11914)) ([86de0b1](https://github.com/trycua/cua/commit/86de0b1dcd531ed445fc8f7ccaeb778e5e06d6d3))
* **cua-sandbox:** reconnect by name to VMs driven over SSH and VNC ([#11788](https://github.com/trycua/cua/issues/11788)) ([06dd383](https://github.com/trycua/cua/commit/06dd383c436c8bc31874c0b980ad51b4e878bbc8))
* **cua-sandbox:** refuse image steps that TartRuntime cannot apply ([#11825](https://github.com/trycua/cua/issues/11825)) ([696030d](https://github.com/trycua/cua/commit/696030d4e7eb442aa57b0fb0b9903c6f557ec6a6))
* **cua-sandbox:** require gRPC bearer token on Android emulator and harden Bubblewrap manifest validation ([#10765](https://github.com/trycua/cua/issues/10765)) ([a5d6274](https://github.com/trycua/cua/commit/a5d6274ae6692ee10cd54f66333c80551b57e768))
* **cua-sandbox:** run the app scripts of the guest's OS after a reconnect ([#11841](https://github.com/trycua/cua/issues/11841)) ([8fd52c1](https://github.com/trycua/cua/commit/8fd52c13416d15b71410d4e94e7268d3de4cd083))
* **cua-sandbox:** run Windows app scripts in PowerShell ([#11877](https://github.com/trycua/cua/issues/11877)) ([a2e758f](https://github.com/trycua/cua/commit/a2e758f9be77220b610bd2458afe69368a5cbe9c))
* **cua-sandbox:** say why a shell command was stopped ([#11833](https://github.com/trycua/cua/issues/11833)) ([48fe29a](https://github.com/trycua/cua/commit/48fe29aa77f7f2837d5fa5dbf01e286d017a37c7))
* **cua-sandbox:** start QEMU VMs whose image steps are built into the disk ([#11855](https://github.com/trycua/cua/issues/11855)) ([594438c](https://github.com/trycua/cua/commit/594438cfb62d3935393d529263b30534fa9f7b2b))
* **cua-sandbox:** stop leaking typed text and VM disks, and refuse unsafe app ids and image configs ([#11379](https://github.com/trycua/cua/issues/11379)) ([d72faf2](https://github.com/trycua/cua/commit/d72faf281ebf8a1a8e7a5a89b5961dc358eec2fd))
* **cua-sandbox:** stop Lume VMs non-destructively during checkpoint ([#10795](https://github.com/trycua/cua/issues/10795)) ([0f474e5](https://github.com/trycua/cua/commit/0f474e5fa607a3b71193a078893a420b1b798d49))
* **cua-sandbox:** track per-VM ephemeral state, clean efivars sidecars, and close unstarted sync coroutines ([#10591](https://github.com/trycua/cua/issues/10591)) ([e8a35de](https://github.com/trycua/cua/commit/e8a35de1b1611ee14cb7f523bbe1145630f1aae8))
* **cua-sandbox:** unify v2 image cache keys, require HTTPS/sha256 downloads, and use ephemeral build tokens ([#10849](https://github.com/trycua/cua/issues/10849)) ([82d5f99](https://github.com/trycua/cua/commit/82d5f99e8c1c9a673d080b516c3a0375d85c8c93))
* **cua-sandbox:** use aarch64 for Linux QEMU VMs on arm64 hosts ([#10633](https://github.com/trycua/cua/issues/10633)) ([8c1a5cd](https://github.com/trycua/cua/commit/8c1a5cd2b727311ffbac1b8676fe061ece83207f)), closes [#3324](https://github.com/trycua/cua/issues/3324)
* **cua-sandbox:** verify uv and cua-spacesd before a build installs them ([#10866](https://github.com/trycua/cua/issues/10866)) ([b234a2d](https://github.com/trycua/cua/commit/b234a2d5e8f1e93c7f4b5d089e288aa445f28488))
* **cua-sandbox:** write env vars and package specs to guests as data ([#10880](https://github.com/trycua/cua/issues/10880)) ([0ced2be](https://github.com/trycua/cua/commit/0ced2be9f9465feef682da557e9a801056783670))
* **cua-vmm,cua-image:** bind registry credentials strictly to matching registry hosts ([#10785](https://github.com/trycua/cua/issues/10785)) ([e587aaa](https://github.com/trycua/cua/commit/e587aaad1ae9bcdee3fd016d8483e82fc1a52418))
* **cua:** retire cua-agent package and remove workspace dependencies ([#9806](https://github.com/trycua/cua/issues/9806)) ([8efbf70](https://github.com/trycua/cua/commit/8efbf7065cc2f3a302331cc053cd9aebbef1e4c7))
* **deps:** bump tar override to 8.2.3 ([#11297](https://github.com/trycua/cua/issues/11297)) ([1ed4fea](https://github.com/trycua/cua/commit/1ed4feaa668f605459817478abd890758bc98ce1))
* **deps:** remediate open High/Critical Dependabot alerts (litellm, dhcp) and clear Medium Python lockfile alerts [CUA-5212] ([#9759](https://github.com/trycua/cua/issues/9759)) ([cbc91d3](https://github.com/trycua/cua/commit/cbc91d3ab2a93b615a37df27f266eb955e5ba1df))
* **deps:** upgrade fastmcp to &gt;=3.4.10 for Dependabot alert [#2305](https://github.com/trycua/cua/issues/2305) ([#9777](https://github.com/trycua/cua/issues/9777)) ([e668128](https://github.com/trycua/cua/commit/e668128e5db028dd2ecec2f0b75e5c41803a83b4))
* **images:** remove the deprecated XFCE and Kasm images ([#10828](https://github.com/trycua/cua/issues/10828)) ([13837dd](https://github.com/trycua/cua/commit/13837dd7cf86d8e242e9f80d66132dd913effdec))
* **libs/python:** keep volume writes in the volume, failed launches clean and errors visible ([#11138](https://github.com/trycua/cua/issues/11138)) ([82acb01](https://github.com/trycua/cua/commit/82acb01bb1513ef04562ea5a59a0963fd9098a32))
* **lume:** require bearer auth on HTTP server and move daemon logs to private user directories ([#10796](https://github.com/trycua/cua/issues/10796)) ([f8189f9](https://github.com/trycua/cua/commit/f8189f949942bb3990f4668c1a326484d96cfce6))
* **python:** bound image pulls, keep credentials out of logs and clean up ([#11084](https://github.com/trycua/cua/issues/11084)) ([353831c](https://github.com/trycua/cua/commit/353831cb4bcd6bbca5b0993d83e41c77596a0e45))
* **python:** bound waits, keep secrets private and clean up failed sandboxes ([#11023](https://github.com/trycua/cua/issues/11023)) ([43e5811](https://github.com/trycua/cua/commit/43e58113de410bb63aa9801ef5f36350ce2b71bb))
* **python:** keep blocking e2b calls alive and apply what a create asks for ([#11270](https://github.com/trycua/cua/issues/11270)) ([f7779ac](https://github.com/trycua/cua/commit/f7779ac07dfef4df7f3a57bf5e04b5cafe1c1bb3))
* **python:** keep extended and paused e2b sandboxes, and build each image once ([#11301](https://github.com/trycua/cua/issues/11301)) ([0ebc941](https://github.com/trycua/cua/commit/0ebc9418ea7994bb40783517726d354a6b69d089))
* **python:** release sandboxes, connections and buttons on every teardown path ([#11332](https://github.com/trycua/cua/issues/11332)) ([b8299e2](https://github.com/trycua/cua/commit/b8299e2ebeeb3bd3b53182e2f9967b8f4c28853a))
* **python:** shell-quote Android typing, preserve TLS verification, validate OCI refs, and harden keytool usage ([#10876](https://github.com/trycua/cua/issues/10876)) ([de82832](https://github.com/trycua/cua/commit/de828325ece3be50dfdf77143d40d44ba838d390))
* **python:** verify Android host tools, Windows ISOs and pinned app downloads ([#10883](https://github.com/trycua/cua/issues/10883)) ([de021b6](https://github.com/trycua/cua/commit/de021b6b83ffe5e3056359663a20faa51601ce65))
* **sandbox:** accept path in QMP drag and preserve legacy coordinates ([#10535](https://github.com/trycua/cua/issues/10535)) ([48e66bf](https://github.com/trycua/cua/commit/48e66bfa72f5ee271b8673e090448d4ccb45a18e))
* **sandbox:** report Lume checkpoint creation time instead of call time ([#10209](https://github.com/trycua/cua/issues/10209)) ([14bf8a0](https://github.com/trycua/cua/commit/14bf8a0d0dafcde304d7d08ccedc9b13eeade3d3)), closes [#4954](https://github.com/trycua/cua/issues/4954)
* **sandbox:** validate QEMURuntime mode and mode-specific options (CUA-5356) ([#10283](https://github.com/trycua/cua/issues/10283)) ([4963831](https://github.com/trycua/cua/commit/496383171ac7a563b265abbef5f0e6ba0caeac9f)), closes [#3160](https://github.com/trycua/cua/issues/3160)


### Performance Improvements

* **cua-sandbox:** stop rehashing an unchanged cached disk on every use ([#11650](https://github.com/trycua/cua/issues/11650)) ([082d4f9](https://github.com/trycua/cua/commit/082d4f9fc64e0e545b0b52a0b37426653305b53f))
* **sandbox:** convert JPEG screenshots off the event loop ([#11620](https://github.com/trycua/cua/issues/11620)) ([7c77468](https://github.com/trycua/cua/commit/7c7746893d6894f16938afe85caef620f991818e))
* **sandbox:** encode VNC screenshots once, off the shared reactor thread ([#11611](https://github.com/trycua/cua/issues/11611)) ([9b128a6](https://github.com/trycua/cua/commit/9b128a667c361e41ac41eeebae2f45aa81669b25))
* **sandbox:** move files without base64 on the event loop ([#11635](https://github.com/trycua/cua/issues/11635)) ([39e7666](https://github.com/trycua/cua/commit/39e7666eefa708158d8b7866a349f55b2ae164b6))


### Reverts

* **cua-driver:** revert the 2-layer permissioning change ([#11928](https://github.com/trycua/cua/issues/11928)) ([#11996](https://github.com/trycua/cua/issues/11996)) ([cee408b](https://github.com/trycua/cua/commit/cee408ba6de55ea7a330f8a38b4bb33f1732656b))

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
