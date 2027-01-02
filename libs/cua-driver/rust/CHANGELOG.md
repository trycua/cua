# Changelog

## [0.92.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.92.1...cua-driver-rs-v0.92.2) (2027-01-02)


### Bug Fixes

* **cua-driver:** handle clicks and scrolls on helper-hosted macOS panes ([#12037](https://github.com/trycua/cua/issues/12037)) ([38198e2](https://github.com/trycua/cua/commit/38198e2bdc2c4fdb1092234f8755c2c82b2de806))
* **cua-driver:** keep window-targeted foreground pointer actions inside the window ([#12036](https://github.com/trycua/cua/issues/12036)) ([316522f](https://github.com/trycua/cua/commit/316522f07e8f25c27a4063cbde3e2364f21aee01))

## [0.92.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.92.0...cua-driver-rs-v0.92.1) (2027-01-02)


### Bug Fixes

* **cua-driver:** escape app-controlled text in accessibility output ([#12020](https://github.com/trycua/cua/issues/12020)) ([32a4e94](https://github.com/trycua/cua/commit/32a4e94a33e416fcc1c1d548ef5faeffdd5ace37))
* **cua-driver:** keep page typing out of the address bar on macOS ([#12019](https://github.com/trycua/cua/issues/12019)) ([53c0ae7](https://github.com/trycua/cua/commit/53c0ae771f7c73c7fbb6a4e0447f45bbb955dcac))

## [0.92.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.91.1...cua-driver-rs-v0.92.0) (2027-01-02)


### Features

* **cua-driver:** add staged window-frame handoff and metadata-first occlusion check ([#11965](https://github.com/trycua/cua/issues/11965)) ([c3badda](https://github.com/trycua/cua/commit/c3badda6e749639d45e7b9821c5ac7f3ee61f870))
* **cua-driver:** flatten permissioning into 2-layer daemon and optional UI SDK ([#11928](https://github.com/trycua/cua/issues/11928)) ([0e5ca9c](https://github.com/trycua/cua/commit/0e5ca9c1ffd2bc61f451a33e93d7eb32f0c2553f))
* **cua-driver:** show what the agent does on a dark satin cursor ([#11663](https://github.com/trycua/cua/issues/11663)) ([20ac79d](https://github.com/trycua/cua/commit/20ac79dc7c832fbacb397d02ca45ca25022778f2))


### Bug Fixes

* **cua-driver-core:** compute screenshot_frame width from rounded edges ([#11731](https://github.com/trycua/cua/issues/11731)) ([7d841d6](https://github.com/trycua/cua/commit/7d841d6d77fd29e86b03c0f65114e67b0443448f))
* **cua-driver-core:** keep a zoomed recording at its real speed ([#11858](https://github.com/trycua/cua/issues/11858)) ([68dd32d](https://github.com/trycua/cua/commit/68dd32de8ee486d2bef36ecbed5927e98523f672))
* **cua-driver-core:** parse automation id only from trailing attribute block ([#11721](https://github.com/trycua/cua/issues/11721)) ([5276534](https://github.com/trycua/cua/commit/5276534b6ca75558da3ff0841af5c90228f962a6))
* **cua-driver-core:** prevent division-by-zero panic in DragPath::pause on 64-bit systems ([#11712](https://github.com/trycua/cua/issues/11712)) ([228640c](https://github.com/trycua/cua/commit/228640cd88427656faa98d470ee879ab74cea4f8))
* **cua-driver-core:** prevent skip_label from producing "+10.0 s" ([#11748](https://github.com/trycua/cua/issues/11748)) ([1d66715](https://github.com/trycua/cua/commit/1d66715bc04d12d43e541844b3dd4ac790ec8ea4))
* **cua-driver-core:** redact multi-line secrets whatever their line breaks ([#11886](https://github.com/trycua/cua/issues/11886)) ([f996157](https://github.com/trycua/cua/commit/f996157e98d7dfcd4d849b09c10c4fa7b7d51bf1))
* **cua-driver-core:** redact secrets sent as numbers or echoed in quotes ([#11819](https://github.com/trycua/cua/issues/11819)) ([73f64ca](https://github.com/trycua/cua/commit/73f64ca27c5463b7d226269e295ec78b6cd67d19))
* **cua-driver-core:** refuse modifiers and launch lists that cannot be read ([#11786](https://github.com/trycua/cua/issues/11786)) ([ced581e](https://github.com/trycua/cua/commit/ced581efa181efbe45a22352908bfdd3d6f5d3e3))
* **cua-driver-core:** report moved rows instead of "no change" in since reads ([#11778](https://github.com/trycua/cua/issues/11778)) ([ca6d5d7](https://github.com/trycua/cua/commit/ca6d5d7f3c74fec6262809a7b4f9e31d5fae5a25))
* **cua-driver-core:** split Windows launch paths whose arguments contain '!' ([#11750](https://github.com/trycua/cua/issues/11750)) ([f66d37a](https://github.com/trycua/cua/commit/f66d37a22a281b0983a810f743167bf89c6bb437))
* **cua-driver-core:** stop confirming a different large number on read-back ([#11755](https://github.com/trycua/cua/issues/11755)) ([ca2e841](https://github.com/trycua/cua/commit/ca2e8415f00bd582c0574470f3276a1054f61817))
* **cua-driver:** apply policy rules to arguments sent as null ([#11897](https://github.com/trycua/cua/issues/11897)) ([d5a8f85](https://github.com/trycua/cua/commit/d5a8f858e5e0c13a8f22c75f75356d1acbc42885))
* **cua-driver:** carry visible element indices structurally through query filtering ([#11694](https://github.com/trycua/cua/issues/11694)) ([b65b1ca](https://github.com/trycua/cua/commit/b65b1ca80b9f821edd5642941a0e174d070b535e))
* **cua-driver:** confirm typed text on macOS only when a new copy shows ([#11801](https://github.com/trycua/cua/issues/11801)) ([5d79a22](https://github.com/trycua/cua/commit/5d79a22083584669fb08b9020c125d6b90c6eff3))
* **cua-driver:** do not panic on Linux app names in non-Latin scripts ([#11762](https://github.com/trycua/cua/issues/11762)) ([662a8f5](https://github.com/trycua/cua/commit/662a8f525a67f197a8f7182234b8a8611514446e))
* **cua-driver:** escape file names in Linux clipboard file links ([#11822](https://github.com/trycua/cua/issues/11822)) ([25d6598](https://github.com/trycua/cua/commit/25d65980858dce34f860c4e52e582228384175a5))
* **cua-driver:** fail a call that could not save its screenshot ([#11861](https://github.com/trycua/cua/issues/11861)) ([b9017d4](https://github.com/trycua/cua/commit/b9017d44963e757ac6fb09e70017488c49801110))
* **cua-driver:** filter Linux kernel threads from proc_fs::list_processes ([#11727](https://github.com/trycua/cua/issues/11727)) ([7cee748](https://github.com/trycua/cua/commit/7cee7483ebbc66c9628756cb4222b7b119c6cb84))
* **cua-driver:** find expected text on any line of a multi-line element ([#11756](https://github.com/trycua/cua/issues/11756)) ([b114695](https://github.com/trycua/cua/commit/b1146959c9007874149ab05a6d89ae0298f54e05))
* **cua-driver:** isolate macOS panel-service prewarm slot from foreground lookups ([#11952](https://github.com/trycua/cua/issues/11952)) ([1a11229](https://github.com/trycua/cua/commit/1a11229a4dff6a906de8de95e401246d8ad747c9))
* **cua-driver:** keep agents connected after a Linux update ([#11831](https://github.com/trycua/cua/issues/11831)) ([492f203](https://github.com/trycua/cua/commit/492f203d59345dc517a56eb78d252be38dfa5c58))
* **cua-driver:** keep one session across unnamed CLI calls in a terminal ([#12007](https://github.com/trycua/cua/issues/12007)) ([a42d0c0](https://github.com/trycua/cua/commit/a42d0c0bde29c36dc3bcd29c82cfb832b221d1de))
* **cua-driver:** keep skill links the user made on uninstall and update ([#11839](https://github.com/trycua/cua/issues/11839)) ([69cf93b](https://github.com/trycua/cua/commit/69cf93b71e5f3ded3513a7981cf9affcf1ccbff1))
* **cua-driver:** keep skills and telemetry out of the working directory ([#11879](https://github.com/trycua/cua/issues/11879)) ([e5414f2](https://github.com/trycua/cua/commit/e5414f23e451596c2fe4e61327ef32ac276df6f5))
* **cua-driver:** keep telemetry off when its saved setting cannot be read ([#11890](https://github.com/trycua/cua/issues/11890)) ([9bdf188](https://github.com/trycua/cua/commit/9bdf188c0b795f649b8013ebfa2a63b5b9ab616e))
* **cua-driver:** keep the MCP session open after a long request ([#11797](https://github.com/trycua/cua/issues/11797)) ([82b781b](https://github.com/trycua/cua/commit/82b781bfa1f52d5e54532eb507781246a6174e0f))
* **cua-driver:** press Return once for a Windows line ending on macOS ([#11782](https://github.com/trycua/cua/issues/11782)) ([e088a5a](https://github.com/trycua/cua/commit/e088a5aef58e2f8a073cb83fbd1d7ce902f92793))
* **cua-driver:** prevent zoom merging clicks that are far apart on screen ([#11683](https://github.com/trycua/cua/issues/11683)) ([d01eb15](https://github.com/trycua/cua/commit/d01eb15cf012b520b394f7fe765dd2c953995e86))
* **cua-driver:** put a path Explorer can paste on the Windows clipboard ([#11791](https://github.com/trycua/cua/issues/11791)) ([aa58372](https://github.com/trycua/cua/commit/aa58372fb07f78c53b345506a7303fb42b85c4c7))
* **cua-driver:** quote the driver's path in mcp-config setup commands ([#11864](https://github.com/trycua/cua/issues/11864)) ([6043331](https://github.com/trycua/cua/commit/60433310c1121dcfb05401c7ee73b61341fad201))
* **cua-driver:** reach a menu item named like the menu that holds it ([#11848](https://github.com/trycua/cua/issues/11848)) ([22f2a28](https://github.com/trycua/cua/commit/22f2a28785becedea402823c198f5513c1afc886))
* **cua-driver:** read the release channel from the installers' package home ([#11854](https://github.com/trycua/cua/issues/11854)) ([ad8d12a](https://github.com/trycua/cua/commit/ad8d12a9dc327cdbd51deb2cb3ea25b2b2236071))
* **cua-driver:** record to the folder named in recording start ([#11842](https://github.com/trycua/cua/issues/11842)) ([dfd4f4d](https://github.com/trycua/cua/commit/dfd4f4d2567b716ebdc14042e8df29a954a0d95f))
* **cua-driver:** redact overlapping secrets completely in recordings ([#11764](https://github.com/trycua/cua/issues/11764)) ([6c77126](https://github.com/trycua/cua/commit/6c7712667d4a8ba5f3e36046c26cfa5fab4bc72e))
* **cua-driver:** refuse a bad screenshot size cap and reset it to the default ([#11870](https://github.com/trycua/cua/issues/11870)) ([3ac58f4](https://github.com/trycua/cua/commit/3ac58f4e83aa6839830fbd0270e364028304b007))
* **cua-driver:** refuse a manifest resource rule the driver cannot read ([#11876](https://github.com/trycua/cua/issues/11876)) ([c655394](https://github.com/trycua/cua/commit/c65539453a55aa3bb66efed97f510192e2ce0600))
* **cua-driver:** refuse background clicks on parts a helper process draws ([#12008](https://github.com/trycua/cua/issues/12008)) ([06ee00d](https://github.com/trycua/cua/commit/06ee00d45df03fcc18dda81e2e5b32cb98e1dc7b))
* **cua-driver:** refuse piped call arguments that are not valid JSON ([#11835](https://github.com/trycua/cua/issues/11835)) ([f4bd230](https://github.com/trycua/cua/commit/f4bd23046ceffadde04a4fee0a83d4d61552ce88))
* **cua-driver:** refuse tar entries that escape the skill-pack directory ([#11942](https://github.com/trycua/cua/issues/11942)) ([dff637a](https://github.com/trycua/cua/commit/dff637aa721ff37a4cab7f7fde8832d8f139bd78))
* **cua-driver:** refuse to record over an earlier recording ([#11893](https://github.com/trycua/cua/issues/11893)) ([309f5be](https://github.com/trycua/cua/commit/309f5bedc0ea3c2cf67e47de7c0ef0815443fc36))
* **cua-driver:** refuse to render a recording over its own video ([#11885](https://github.com/trycua/cua/issues/11885)) ([138d49a](https://github.com/trycua/cua/commit/138d49aa143dddb4bd3dd149f8a4706dbcb42be1))
* **cua-driver:** refuse unknown modifier keys instead of dropping them ([#11827](https://github.com/trycua/cua/issues/11827)) ([84d39f4](https://github.com/trycua/cua/commit/84d39f46a70e49f9465550350825700f343acb7a)), closes [#9292](https://github.com/trycua/cua/issues/9292)
* **cua-driver:** refuse untypable control characters in X11 type_text ([#11761](https://github.com/trycua/cua/issues/11761)) ([f02af77](https://github.com/trycua/cua/commit/f02af775353d1f7be59f740f2a0c59a5fe6fe9df))
* **cua-driver:** register Windows autostart when the install path has a space ([#11790](https://github.com/trycua/cua/issues/11790)) ([6462a4e](https://github.com/trycua/cua/commit/6462a4ef12c6ae2be6e0b17277547a91973df6b6))
* **cua-driver:** report smart punctuation in macOS type_text without waiting 2 s ([#11973](https://github.com/trycua/cua/issues/11973)) ([36f560c](https://github.com/trycua/cua/commit/36f560c3e22d10a83bdbd7638004e126a13a300e))
* **cua-driver:** reuse request-scoped macOS panel prewarm and report source ([#12015](https://github.com/trycua/cua/issues/12015)) ([bbe0600](https://github.com/trycua/cua/commit/bbe06006128bcb968235cf4b31374a3ec6f09a70))
* **cua-driver:** scroll Windows elements by lines when asked for lines ([#11805](https://github.com/trycua/cua/issues/11805)) ([d84e7f4](https://github.com/trycua/cua/commit/d84e7f40ebd134e6894abcca61f4c0e7b4c07b75))
* **cua-driver:** scrub inherited desktop identity env vars for Linux isolated browser launches ([#11704](https://github.com/trycua/cua/issues/11704)) ([32c68a8](https://github.com/trycua/cua/commit/32c68a8e7f2a028dc54b841e10743a04cef48759))
* **cua-driver:** send Enter to Linux terminals as a carriage return ([#11815](https://github.com/trycua/cua/issues/11815)) ([862de9a](https://github.com/trycua/cua/commit/862de9a659f1384420a9082973b907617bc657c2))
* **cua-driver:** stamp macOS clicks with a real event time ([#12000](https://github.com/trycua/cua/issues/12000)) ([fcc9934](https://github.com/trycua/cua/commit/fcc9934ee05af744d6e37975466c33a17f3a8219))
* **cua-driver:** try every address a VNC server name resolves to ([#11758](https://github.com/trycua/cua/issues/11758)) ([99418cb](https://github.com/trycua/cua/commit/99418cb573689c5c325d0144c78025803c7e0ced))
* **cua-driver:** use single-pass scanner in Redactions::scrub_str ([#11709](https://github.com/trycua/cua/issues/11709)) ([b6c8a6c](https://github.com/trycua/cua/commit/b6c8a6c65943aa4025991665c3d05f531a5f0dd5))
* **cua-driver:** validate webkit_inspector_port before casting to u16 ([#11699](https://github.com/trycua/cua/issues/11699)) ([0ae541d](https://github.com/trycua/cua/commit/0ae541d540a34fac9f6563002e774b49780d2704))
* **cua-driver:** verify skill symlink target before removing it on uninstall ([#11910](https://github.com/trycua/cua/issues/11910)) ([3b57fc4](https://github.com/trycua/cua/commit/3b57fc458419640971d7d6f41ae3b2fe3956e139))
* **cua-driver:** wait until a macOS window can take a foreground click ([#12006](https://github.com/trycua/cua/issues/12006)) ([99ad30c](https://github.com/trycua/cua/commit/99ad30ccb293d96e99bffbbd8fc710d3ee1ad3e2))
* **cursor-overlay:** keep drawing when the idle-hide time is too long for a timer ([#11751](https://github.com/trycua/cua/issues/11751)) ([09e6c7e](https://github.com/trycua/cua/commit/09e6c7ec95492deadf891b948bed6e7d78b2dcd1))
* **drag_path:** redistribute steps after slop lead instead of dropping them ([#11737](https://github.com/trycua/cua/issues/11737)) ([11546f8](https://github.com/trycua/cua/commit/11546f8a2e1692338daf9109f34a062580054adc))
* **platform-linux:** unminimize X11 windows and report restored state in bring_to_front ([#11926](https://github.com/trycua/cua/issues/11926)) ([cb542b2](https://github.com/trycua/cua/commit/cb542b2dd0985a8c84402949522ef08e9f5cd4cc))


### Performance Improvements

* **cua-driver:** eliminate redundant WindowServer scans and bound macOS background input checks ([#11701](https://github.com/trycua/cua/issues/11701)) ([238787e](https://github.com/trycua/cua/commit/238787e82b2e2293a1ff8380acf8aa8f5d2d5746))


### Reverts

* **cua-driver:** restore classic blue cursor overlay ([#11663](https://github.com/trycua/cua/issues/11663)) ([#11689](https://github.com/trycua/cua/issues/11689)) ([27ed56a](https://github.com/trycua/cua/commit/27ed56aef0476420bf1a99fbe6847dc1608fa18a))
* **cua-driver:** revert the 2-layer permissioning change ([#11928](https://github.com/trycua/cua/issues/11928)) ([#11996](https://github.com/trycua/cua/issues/11996)) ([cee408b](https://github.com/trycua/cua/commit/cee408ba6de55ea7a330f8a38b4bb33f1732656b))

## [0.91.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.91.0...cua-driver-rs-v0.91.1) (2026-12-31)


### Features

* **cua-driver:** add an opt-in include_menu_bar to CaptureFilter ([#11564](https://github.com/trycua/cua/issues/11564)) ([6d91142](https://github.com/trycua/cua/commit/6d911425c55b94d2d84f23450159f5990682ea94))


### Bug Fixes

* **cua-driver:** accept create({ embedded: true }) and connect() in TypeScript ([#11651](https://github.com/trycua/cua/issues/11651)) ([d00f357](https://github.com/trycua/cua/commit/d00f35791df8d876da519563fd4cd9fbc66488cc))
* **cua-driver:** allow macOS focus handback to windowless Regular apps ([#11641](https://github.com/trycua/cua/issues/11641)) ([c2c9810](https://github.com/trycua/cua/commit/c2c9810c80f81e118efb0c077ba35a8b0039dde9))
* **cua-driver:** attribute X11 windows of sandboxed apps to their host process ([#11619](https://github.com/trycua/cua/issues/11619)) ([9e44794](https://github.com/trycua/cua/commit/9e4479498a8651e21ed29b17f16cb118ade082ce)), closes [#11600](https://github.com/trycua/cua/issues/11600)
* **cua-driver:** cancel disconnected calls and share foreground handback ([#11598](https://github.com/trycua/cua/issues/11598)) ([df19a55](https://github.com/trycua/cua/commit/df19a554a3d7d192a54ba5a17085983c5c8545a1))
* **cua-driver:** choose Chrome &lt;select&gt; options on macOS ([#11630](https://github.com/trycua/cua/issues/11630)) ([7165cf7](https://github.com/trycua/cua/commit/7165cf7d6c96191d6681a7691d10bb1f5e55aa54))
* **cua-driver:** choose Chrome &lt;select&gt; options on macOS ([#11630](https://github.com/trycua/cua/issues/11630)) ([7c01691](https://github.com/trycua/cua/commit/7c016917660675259b6cf79044029a73b28f5449))
* **cua-driver:** eliminate macOS shared_display panel-check stalls ([#11660](https://github.com/trycua/cua/issues/11660)) ([1018888](https://github.com/trycua/cua/commit/10188882824a045d4e5129cb2beb155bd0b5e408))
* **cua-driver:** keep shared-mode file drags going to their drop on Windows and Linux ([#11613](https://github.com/trycua/cua/issues/11613)) ([f1d81ca](https://github.com/trycua/cua/commit/f1d81ca3666657917270ea75dd5d50798849cf44)), closes [#11417](https://github.com/trycua/cua/issues/11417)
* **cua-driver:** let clicks reach macOS "quit unexpectedly" alerts ([#11610](https://github.com/trycua/cua/issues/11610)) ([c45d85b](https://github.com/trycua/cua/commit/c45d85b8c5b7e1e3b480bc35869eb69ab8045ec2)), closes [#11015](https://github.com/trycua/cua/issues/11015)
* **cua-driver:** refuse instead of panicking when WindowServer stalls a pixel lookup ([#11585](https://github.com/trycua/cua/issues/11585)) ([f4dac5e](https://github.com/trycua/cua/commit/f4dac5ea56549defef7c97d962e3651503f42291))
* **cua-driver:** release the perception install lock explicitly ([#11575](https://github.com/trycua/cua/issues/11575)) ([498e2b8](https://github.com/trycua/cua/commit/498e2b80c3fa1da70fb4e4b245f5c736f838ba31))
* **cua-driver:** render recordings with more than 80 separate clicks ([#11671](https://github.com/trycua/cua/issues/11671)) ([fffc1a4](https://github.com/trycua/cua/commit/fffc1a40ec382f3cc5704ecb32f35a1824e069d9))
* **cua-driver:** return a view that is current after a drag ([#11614](https://github.com/trycua/cua/issues/11614)) ([5f833f1](https://github.com/trycua/cua/commit/5f833f10e9dfb9b93dd5df0a4f17c9cd491e2b16)), closes [#11231](https://github.com/trycua/cua/issues/11231)
* **cua-driver:** track Linux URL handlers through window mapping ([#11609](https://github.com/trycua/cua/issues/11609)) ([7d0a67e](https://github.com/trycua/cua/commit/7d0a67eff12c215720fba285531afa3da8751180))
* **cua-driver:** wait for macOS popup selections to commit before the next action ([#11625](https://github.com/trycua/cua/issues/11625)) ([e4b90c6](https://github.com/trycua/cua/commit/e4b90c6042580c89a9af2f3414b452ee0bfbbe82))


### Performance Improvements

* **cua-driver:** add macOS launch_app fast path and drop redundant app scans ([#10666](https://github.com/trycua/cua/issues/10666)) ([415e409](https://github.com/trycua/cua/commit/415e4097a9d5234f0ded03dca757cc8191f8f074)), closes [#10383](https://github.com/trycua/cua/issues/10383)
* **cua-driver:** answer an unchanged window read 10x faster ([#11618](https://github.com/trycua/cua/issues/11618)) ([fdf468f](https://github.com/trycua/cua/commit/fdf468fefa8eda4eff921da0589222145a7b91d9))
* **cua-driver:** build a Markdown window read 20x faster ([#11608](https://github.com/trycua/cua/issues/11608)) ([0b7744c](https://github.com/trycua/cua/commit/0b7744c7294de4eb72ca89131cdf40a8cb4de53a))
* **cua-driver:** copy Python SDK payloads to Rust in bulk ([#11570](https://github.com/trycua/cua/issues/11570)) ([70b01d2](https://github.com/trycua/cua/commit/70b01d273459ad3d16ea902dd462fae6fb06be03))
* **cua-driver:** decode typed window snapshots 2 to 18 times faster ([#11644](https://github.com/trycua/cua/issues/11644)) ([6a4d6b5](https://github.com/trycua/cua/commit/6a4d6b5fa117ba1fcf3436e505de820918358750))
* **cua-driver:** diff large window trees in a certified LCS band ([#11571](https://github.com/trycua/cua/issues/11571)) ([bb206db](https://github.com/trycua/cua/commit/bb206dbad1eb59886eccfb474ce63f9c0e75e22a))
* **cua-driver:** encode large JPEG screenshots on several threads ([#11603](https://github.com/trycua/cua/issues/11603)) ([48a9792](https://github.com/trycua/cua/commit/48a9792a82854ae2280b587f2aaae07bbbc2050b))
* **cua-driver:** encode large PNG screenshots on several threads ([#11583](https://github.com/trycua/cua/issues/11583)) ([f5b8920](https://github.com/trycua/cua/commit/f5b8920de3e35b7ab8b2842cece3d00bad3eb410))
* **cua-driver:** parse macOS window lists 2.5x faster ([#11577](https://github.com/trycua/cua/issues/11577)) ([79e81c2](https://github.com/trycua/cua/commit/79e81c275d080ef3de328969f05b20c493dde58c))
* **cua-driver:** render each daemon tool reply once instead of three times ([#11574](https://github.com/trycua/cua/issues/11574)) ([e49af6f](https://github.com/trycua/cua/commit/e49af6f04cc910b9397c3b4cc4425832e9a04808))
* **cua-driver:** resize and unpremultiply captured windows faster ([#11565](https://github.com/trycua/cua/issues/11565)) ([5249875](https://github.com/trycua/cua/commit/5249875d5a7a52b8fa2aa4801497694782eb0c97))
* **cua-driver:** start the perception worker 2.6 times faster on arm64 ([#11626](https://github.com/trycua/cua/issues/11626)) ([6ae62ee](https://github.com/trycua/cua/commit/6ae62eebf85384b18da3cda7b9ca31fc9f8bd82c))

## [0.91.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.90.0...cua-driver-rs-v0.91.0) (2026-12-31)


### Features

* **cua-driver:** add native browser-tab inspection and default-browser URL launch ([#11548](https://github.com/trycua/cua/issues/11548)) ([978e279](https://github.com/trycua/cua/commit/978e2796f1806b90da69cd8817d508a1603c153f))
* **cua-driver:** let agents dismiss system security prompts (CUA-5451) ([#11517](https://github.com/trycua/cua/issues/11517)) ([4c22919](https://github.com/trycua/cua/commit/4c22919e0ee64048cfc9e3e7a4a03cc77024c7b2))


### Bug Fixes

* **cua-driver:** confirm macOS AX click on clicked-element label or state flip ([#11563](https://github.com/trycua/cua/issues/11563)) ([7ebc7e1](https://github.com/trycua/cua/commit/7ebc7e1f1f13e761700705572f65ea6b00014d76))
* **cua-driver:** honor locked_input in screen-lock admission ([#11522](https://github.com/trycua/cua/issues/11522)) ([2eb880c](https://github.com/trycua/cua/commit/2eb880c1aa446ec22731b1a9c5ca1a146d0d8bd1))
* **cua-driver:** include AX descriptions and HTML tooltips in browser snapshots ([#11521](https://github.com/trycua/cua/issues/11521)) ([c528204](https://github.com/trycua/cua/commit/c528204dd5e9eca2dfb6e611f378d0af408b9edb))
* **cua-driver:** keep agent skill packs current and report stale copies ([#11483](https://github.com/trycua/cua/issues/11483)) ([6629c82](https://github.com/trycua/cua/commit/6629c82b9146cbc6c58a43a5a728b1b1401d3388)), closes [#11478](https://github.com/trycua/cua/issues/11478) [#11479](https://github.com/trycua/cua/issues/11479)
* **cua-driver:** keep saved settings intact and enforce manifest file rules ([#11529](https://github.com/trycua/cua/issues/11529)) ([8961668](https://github.com/trycua/cua/commit/8961668236895c8f06515b6004b3a91c3eda15f5))
* **cua-driver:** keep typed text, agent configs and the reply channel safe ([#11541](https://github.com/trycua/cua/issues/11541)) ([b4accc3](https://github.com/trycua/cua/commit/b4accc35234f86f993a51ef20e02f97869964be2))
* **cua-driver:** keep Windows elements alive and app windows enabled ([#11535](https://github.com/trycua/cua/issues/11535)) ([c2671b9](https://github.com/trycua/cua/commit/c2671b9d841dac66051ca84d5fa7b0be144500c0))
* **cua-driver:** list and resolve untitled Windows top-level windows ([#9855](https://github.com/trycua/cua/issues/9855)) ([8959428](https://github.com/trycua/cua/commit/8959428461b714de14c2495f9a4fdd8acaefe440))
* **cua-driver:** reuse armed input gate in click_focused ([#11477](https://github.com/trycua/cua/issues/11477)) ([1711126](https://github.com/trycua/cua/commit/171112654948c94400afb3f439109e29bebc2b43))
* **cua-driver:** scope macOS Open/Save panel checks and cache connections ([#11488](https://github.com/trycua/cua/issues/11488)) ([9ac97e9](https://github.com/trycua/cua/commit/9ac97e9419f1aa5fea5d78caf61d0fca6365a495))

## [0.90.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.89.0...cua-driver-rs-v0.90.0) (2026-12-30)


### Features

* **cua-driver:** discover native OS default and preferred apps across macOS, Linux, and Windows ([#11439](https://github.com/trycua/cua/issues/11439)) ([32cdc78](https://github.com/trycua/cua/commit/32cdc78caab5ed88235f542ae0ca5d62f1aa7bc0))


### Bug Fixes

* **cua-driver:** cache macOS screen-lock checks and panel-service lookups ([#11468](https://github.com/trycua/cua/issues/11468)) ([8fbb395](https://github.com/trycua/cua/commit/8fbb395b6f79558b0be9a5b131158d6cff31edb2))
* **cua-driver:** check macOS Open/Save panels without reading every window ([#11411](https://github.com/trycua/cua/issues/11411)) ([258103d](https://github.com/trycua/cua/commit/258103dcbc221e487eccc77231b6dc0123449fdd))
* **cua-driver:** deliver the first Windows click in a reopened WinUI menu ([#11432](https://github.com/trycua/cua/issues/11432)) ([e9af099](https://github.com/trycua/cua/commit/e9af099f1464dc72a8fdc2611243c156f56ebf80))
* **cua-driver:** keep macOS input admission fast when the screen is unlocked ([#11446](https://github.com/trycua/cua/issues/11446)) ([1838873](https://github.com/trycua/cua/commit/1838873dd5f64e4a5085efb7cd026106e42858f0))


### Performance Improvements

* **cua-driver:** wake live checks on paints and verify native presses ([#11448](https://github.com/trycua/cua/issues/11448)) ([422ec01](https://github.com/trycua/cua/commit/422ec01b210a10c69ddd57843335c68b12af6abb))

## [0.89.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.88.2...cua-driver-rs-v0.89.0) (2026-12-30)


### Features

* **cua-driver:** add CaptureFilter, fail-closed ExcludedAppsPolicy, active_context, and screen_lock ([#11346](https://github.com/trycua/cua/issues/11346)) ([20f6a9c](https://github.com/trycua/cua/commit/20f6a9c3a8f2946dc565701a48fee274e8375a17))
* **cua-driver:** unify display primitives and add full multi-monitor support ([#11314](https://github.com/trycua/cua/issues/11314)) ([06c2c4d](https://github.com/trycua/cua/commit/06c2c4d5bec41588b6ba8b40fde9549200150813))


### Bug Fixes

* **cua-driver,ci:** eliminate flaky unit/E2E tests and fix CI cache, prelink, and timeout bottlenecks ([#11227](https://github.com/trycua/cua/issues/11227)) ([b5cc29a](https://github.com/trycua/cua/commit/b5cc29ac652e4649a266e17cd418462e33744c8f))
* **cua-driver:** avoid false screen_locked refusals when macOS lock probe is indeterminate ([#11261](https://github.com/trycua/cua/issues/11261)) ([64fc278](https://github.com/trycua/cua/commit/64fc27876d6bd052d9401f1cfba14e085ce05ee8)), closes [#10836](https://github.com/trycua/cua/issues/10836)
* **cua-driver:** bound shared_display budget, preserve SCK SkyLight reserve, and record step timings ([#11245](https://github.com/trycua/cua/issues/11245)) ([bab80b1](https://github.com/trycua/cua/commit/bab80b1d7cf43e7d322f34ad83db474de957d53b))
* **cua-driver:** check only the named points before a mixed live plan ([#11395](https://github.com/trycua/cua/issues/11395)) ([c429a38](https://github.com/trycua/cua/commit/c429a389b9e98bd28cc6f3ee2399c4eaf64a78dd))
* **cua-driver:** cut shared_display WindowServer round trips and stop native fallback storms on timeout ([#11277](https://github.com/trycua/cua/issues/11277)) ([7c31270](https://github.com/trycua/cua/commit/7c312709ea5d2473a71fc845a69976a1cc54ee14))
* **cua-driver:** populate macOS Display.monitors and fix multi-monitor frame wording ([#11229](https://github.com/trycua/cua/issues/11229)) ([485da7a](https://github.com/trycua/cua/commit/485da7a6d0ccfce0c9d4aec6b407df5b684e651f))
* **cua-driver:** respect Z-order in CaptureFilter include_window_ids fallback masking ([#11376](https://github.com/trycua/cua/issues/11376)) ([e50092d](https://github.com/trycua/cua/commit/e50092d15184951ca08e2a473dabc1d520c57fb5))
* **cua-driver:** rewrite a foreground set_value that File Explorer replaces on focus ([#11283](https://github.com/trycua/cua/issues/11283)) ([4bede37](https://github.com/trycua/cua/commit/4bede37fc687d05ccd2980f049369707c621d064))
* **cua-driver:** unify Layer 1 capture on native RawFrame and drop subprocess hot paths ([#11236](https://github.com/trycua/cua/issues/11236)) ([5fe1d31](https://github.com/trycua/cua/commit/5fe1d3172c22f13dd5b2278ebe4f2d0052a9806f))


### Performance Improvements

* **cua-driver:** reuse caller display_frame_info in staged-frame crops ([#11342](https://github.com/trycua/cua/issues/11342)) ([10c9529](https://github.com/trycua/cua/commit/10c9529cb4f69e5b9b00605078e0bf55277fa364))
* **cua-driver:** share native window frames with live views ([#11266](https://github.com/trycua/cua/issues/11266)) ([13bd121](https://github.com/trycua/cua/commit/13bd121a9379515bb2ca2e008b790fd4de179988))
* **cua-driver:** trim redundant macOS accessibility reads ([#11300](https://github.com/trycua/cua/issues/11300)) ([f2503af](https://github.com/trycua/cua/commit/f2503afe5fca396e48788052b2125e1ea56fa670))

## [0.88.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.88.1...cua-driver-rs-v0.88.2) (2026-12-29)


### Bug Fixes

* **cua-driver:** keep skill hints on the local CLI for source builds ([#11214](https://github.com/trycua/cua/issues/11214)) ([ae153bc](https://github.com/trycua/cua/commit/ae153bcce57645c4ddf3d2f86f7942c69093e711)), closes [#4066](https://github.com/trycua/cua/issues/4066)
* **cua-driver:** skip window inheritance for desktop actions in run_steps ([#11202](https://github.com/trycua/cua/issues/11202)) ([03f0389](https://github.com/trycua/cua/commit/03f0389da6d50f1baf4a4d0a120b92804a0b02eb))
* **cua-driver:** use the shipped CLI name in release installer messages ([#11211](https://github.com/trycua/cua/issues/11211)) ([c435c92](https://github.com/trycua/cua/commit/c435c92d29cd1473be58d3dafb858f287c469668)), closes [#2215](https://github.com/trycua/cua/issues/2215)

## [0.88.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.88.0...cua-driver-rs-v0.88.1) (2026-12-29)


### Bug Fixes

* **cua-driver:** bound shared_display worker budget and record in-flight capture attempts on timeout ([#11038](https://github.com/trycua/cua/issues/11038)) ([27ef31a](https://github.com/trycua/cua/commit/27ef31a5fae042c84e153517f0e876293042a44f))
* **cua-driver:** document isolated browser profiles and live grants ([#11136](https://github.com/trycua/cua/issues/11136)) ([7a0f77c](https://github.com/trycua/cua/commit/7a0f77cd5224e3c77bdca74ef6876bef792cdc61))
* **cua-driver:** enforce a single shared deadline across macOS launch_app ([#11167](https://github.com/trycua/cua/issues/11167)) ([b01266b](https://github.com/trycua/cua/commit/b01266b557ea1135a30ab51932527168755f8853))
* **cua-driver:** focus and type into macOS date and time segments ([#11139](https://github.com/trycua/cua/issues/11139)) ([7dec11f](https://github.com/trycua/cua/commit/7dec11f43ddee39a300e217b35d076e6a8ea4022))
* **cua-driver:** give packed browser calls a named session ([#11142](https://github.com/trycua/cua/issues/11142)) ([4baeca8](https://github.com/trycua/cua/commit/4baeca8d4400ef1b8f4209c5f58a7a0ec1ab20df)), closes [#11093](https://github.com/trycua/cua/issues/11093)
* **cua-driver:** let background typing in different windows run in parallel on Windows ([#11090](https://github.com/trycua/cua/issues/11090)) ([f2ed77f](https://github.com/trycua/cua/commit/f2ed77f3274488995d897fbc863ad5ecf8413182))
* **cua-driver:** remove 2.5 s shared_display sub-budget cap ([#11088](https://github.com/trycua/cua/issues/11088)) ([34ad5cd](https://github.com/trycua/cua/commit/34ad5cd98ce9caf4f0f4882e4a51465bb2e4c640)), closes [#11038](https://github.com/trycua/cua/issues/11038)
* **cua-driver:** restore CLI commands, telemetry, doctor probes, installers, and regression guards ([#11178](https://github.com/trycua/cua/issues/11178)) ([8635087](https://github.com/trycua/cua/commit/8635087bd19fa480055585c95a0943ced4abcb70))
* **cua-driver:** return Firefox control frames on the first read on Linux ([#11156](https://github.com/trycua/cua/issues/11156)) ([feab8fa](https://github.com/trycua/cua/commit/feab8fa074139340f6bdb9d20605901af9588945))
* **cua-driver:** stop Windows autostart from elevating repeatedly ([#10315](https://github.com/trycua/cua/issues/10315)) ([25ba33a](https://github.com/trycua/cua/commit/25ba33aba24f062a09118b4f3301050c46be1cd7)), closes [#10295](https://github.com/trycua/cua/issues/10295)


### Performance Improvements

* reuse full monitor buffers for Windows DXGI captures ([#11092](https://github.com/trycua/cua/issues/11092)) ([ef642f3](https://github.com/trycua/cua/commit/ef642f31eb0d79054c793d57ee1f46bbffb1a0b0))

## [0.88.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.87.0...cua-driver-rs-v0.88.0) (2026-12-29)


### ⚠ BREAKING CHANGES

* **cua-driver:** reduce the binary to a clap CLI and daemon shell ([#10628](https://github.com/trycua/cua/issues/10628))

### Features

* **cua-driver:** add session pointer holds, native crops and Chrome snapshots ([#10931](https://github.com/trycua/cua/issues/10931)) ([86e3173](https://github.com/trycua/cua/commit/86e317382b552350f8fb035cb63a5ba7cd05243e))
* **cua-driver:** expose keyboard focus on Linux elements ([#10683](https://github.com/trycua/cua/issues/10683)) ([3f7069e](https://github.com/trycua/cua/commit/3f7069eb35678b84d386dc155a5f7a24c8a664a4))
* **cua-driver:** reduce the binary to a clap CLI and daemon shell ([#10628](https://github.com/trycua/cua/issues/10628)) ([116adc6](https://github.com/trycua/cua/commit/116adc68e7d2311299e45740f2650f03cc4b0697))
* **cua-driver:** support multi-point path in drag ([#10854](https://github.com/trycua/cua/issues/10854)) ([f4becf5](https://github.com/trycua/cua/commit/f4becf57ef3da4e7e14f00c725b5f2327affb57a))


### Bug Fixes

* **cua-driver:** accept null app ids in the Sway window tree ([#11028](https://github.com/trycua/cua/issues/11028)) ([31bf559](https://github.com/trycua/cua/commit/31bf55953a75471beb9175a533bcef24f44c140d))
* **cua-driver:** allow full-display Dock backing in shared_display and emit skipped ShotAttempt ([#10924](https://github.com/trycua/cua/issues/10924)) ([4e9493e](https://github.com/trycua/cua/commit/4e9493efd62d5fdaa073f6a6548a748284ed114b))
* **cua-driver:** avoid double-counting _GTK_FRAME_EXTENTS on Linux X11 ([#10837](https://github.com/trycua/cua/issues/10837)) ([ab0c938](https://github.com/trycua/cua/commit/ab0c938645cb75cc96bcbf2d172c425406d30643))
* **cua-driver:** bound macOS click fallback and harden parent/display caches ([#10657](https://github.com/trycua/cua/issues/10657)) ([fa39f56](https://github.com/trycua/cua/commit/fa39f56e47ff882fba7e513d3cae40eb1fd20a9b)), closes [#10383](https://github.com/trycua/cua/issues/10383)
* **cua-driver:** bound post-capture describe_window lookup to deadline ([#10988](https://github.com/trycua/cua/issues/10988)) ([3f449e6](https://github.com/trycua/cua/commit/3f449e6a47f73448d3aa531acd8113e9099b5038))
* **cua-driver:** cache macOS visibleFrame, bound shared_display IPCs, and preserve capture attempts on timeout ([#10993](https://github.com/trycua/cua/issues/10993)) ([6cfca96](https://github.com/trycua/cua/commit/6cfca969deeae370d9266238a374c1919bde7f4f))
* **cua-driver:** coalesce superset macOS captures, wait on busy gate, and order auxiliary windows last ([#10738](https://github.com/trycua/cua/issues/10738)) ([176d7fc](https://github.com/trycua/cua/commit/176d7fccbfdca56011de5d5b6c777e4c10f40311))
* **cua-driver:** correct scaled LibreOffice bounds on Wayland ([#10676](https://github.com/trycua/cua/issues/10676)) ([3e27d29](https://github.com/trycua/cua/commit/3e27d291011a7e514096166349991d7b2e475efe))
* **cua-driver:** deliver background X11 releases exactly once when stop ends a call ([#10767](https://github.com/trycua/cua/issues/10767)) ([802420c](https://github.com/trycua/cua/commit/802420cd26e748e07f103eecc35bcff690458a7f))
* **cua-driver:** drain Windows foreground input before detaching queue ([#10839](https://github.com/trycua/cua/issues/10839)) ([9769af8](https://github.com/trycua/cua/commit/9769af85ac5495bcfe1ff722cdb5ff7fa5eaf82e)), closes [#10691](https://github.com/trycua/cua/issues/10691)
* **cua-driver:** gate macOS overlay restack IPC on completion and observer epochs ([#10641](https://github.com/trycua/cua/issues/10641)) ([5bf9ddc](https://github.com/trycua/cua/commit/5bf9ddc3527bb0e9dd314f06d8780d173191c89b)), closes [#10383](https://github.com/trycua/cua/issues/10383)
* **cua-driver:** hear a Qt window's ping answer before X11 keyboard input ([#10667](https://github.com/trycua/cua/issues/10667)) ([d1de197](https://github.com/trycua/cua/commit/d1de197915831c1453cfebb7eb81d98144349b91))
* **cua-driver:** keep X11 background pixel clicks from grabbing focus ([#10982](https://github.com/trycua/cua/issues/10982)) ([a807260](https://github.com/trycua/cua/commit/a8072606060c8a5c7fe6fde8b3b36723b560afe9))
* **cua-driver:** move keyboard focus after foreground Windows set_value ([#10838](https://github.com/trycua/cua/issues/10838)) ([f931c3d](https://github.com/trycua/cua/commit/f931c3dfe3afb87067234333b0b16bcf1e39fa59))
* **cua-driver:** pass --legacy-mcp in socket scripts and update docs ([#10776](https://github.com/trycua/cua/issues/10776)) ([c44575e](https://github.com/trycua/cua/commit/c44575e3ee6b9e23cab0d7af44d8aae946d80ad7)), closes [#10593](https://github.com/trycua/cua/issues/10593) [#10771](https://github.com/trycua/cua/issues/10771)
* **cua-driver:** refuse Windows foreground clicks on covered windows ([#10842](https://github.com/trycua/cua/issues/10842)) ([e724e62](https://github.com/trycua/cua/commit/e724e626e7aa0a8dd2b3a98023293cc931d32eb8)), closes [#10704](https://github.com/trycua/cua/issues/10704)
* **cua-driver:** release runtime resources on SDK shutdown ([#10865](https://github.com/trycua/cua/issues/10865)) ([e29dc6e](https://github.com/trycua/cua/commit/e29dc6e893d544ece2f35a0a6c813842454bd0f0))
* **cua-driver:** restore macOS release gate fixture and focus contracts ([#11027](https://github.com/trycua/cua/issues/11027)) ([1e7fbe8](https://github.com/trycua/cua/commit/1e7fbe80f379384618fea27e4816dfbe5439c15b))
* **cua-driver:** return Umbriel window captures at logical size ([#11033](https://github.com/trycua/cua/issues/11033)) ([2dfc97b](https://github.com/trycua/cua/commit/2dfc97b9c46faabb3a07453f9cc805ea47f7d98b))
* **cua-driver:** skip confirmed window-sharing indicator pills in shared_display ([#10953](https://github.com/trycua/cua/issues/10953)) ([9bab722](https://github.com/trycua/cua/commit/9bab7222951eb23fab0d0dd1ead57b53b310a958))
* **cua-driver:** skip defunct AT-SPI nodes before batching properties ([#10833](https://github.com/trycua/cua/issues/10833)) ([0d39271](https://github.com/trycua/cua/commit/0d3927113b2210045071d85f0e106e4ae8fc2fc6))


### Performance Improvements

* **cua-driver:** bound macOS press_key popup check and stop focus-cache poisoning ([#10671](https://github.com/trycua/cua/issues/10671)) ([9efbf20](https://github.com/trycua/cua/commit/9efbf2085bb6603666289b7da2744aef727ac469)), closes [#10383](https://github.com/trycua/cua/issues/10383)
* **cua-driver:** cut fixed input waits and share gesture pacing across macOS, Linux and Windows ([#10745](https://github.com/trycua/cua/issues/10745)) ([16d5513](https://github.com/trycua/cua/commit/16d5513a0a882a3dc84cff9b03cd0378b034916d))
* **cua-driver:** replace Linux, Windows, and core polling with event-driven waits ([#10618](https://github.com/trycua/cua/issues/10618)) ([dbfbef2](https://github.com/trycua/cua/commit/dbfbef28a24c248b478630a97605de2a2225a7ec))
* **cua-driver:** replace remaining blind sleeps with event-driven waits ([#10607](https://github.com/trycua/cua/issues/10607)) ([eec56bf](https://github.com/trycua/cua/commit/eec56bfdd1f2fab3be06c3c83efd629838c51620))
* **cua-driver:** restore macOS window caches and cut WindowServer IPC ([#10784](https://github.com/trycua/cua/issues/10784)) ([64a6976](https://github.com/trycua/cua/commit/64a69769033f9bc00b5cc4430c47a005848d88af))
* **cua-driver:** retry macOS AXObserver, bound screen-lock TTL, and restore display cache ([#10836](https://github.com/trycua/cua/issues/10836)) ([c09f40f](https://github.com/trycua/cua/commit/c09f40f5433077b9c2d59a2f20c94eed6cc11ed4))
* **cua-driver:** reuse observer-fenced macOS on-screen snapshot and filter out_owner ([#10692](https://github.com/trycua/cua/issues/10692)) ([2a57c1d](https://github.com/trycua/cua/commit/2a57c1d40b2d9eacd326c00d62f21fd0588a5975))
* **cua-driver:** warm SCK probe with full window list and accept staged macOS display frames ([#10881](https://github.com/trycua/cua/issues/10881)) ([2bf50b6](https://github.com/trycua/cua/commit/2bf50b6897f922670e99a24410206661474a773e))

## [0.87.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.86.0...cua-driver-rs-v0.87.0) (2026-12-27)


### ⚠ BREAKING CHANGES

* **cua-driver:** `cua-driver kwin-capture` is removed. Exact window capture needs a compositor that can copy one window. GNOME and KDE refuse bring_to_front and foreground input at a window. Hyprland and Niri lose isolated background input and window positions. Window-scoped input from cua-spacesd on Hyprland is refused.

### Features

* **cua-driver:** add 1-call isolated profiles, declarative steps, and manifest-safe view to packed browser ([#10420](https://github.com/trycua/cua/issues/10420)) ([cc34d0a](https://github.com/trycua/cua/commit/cc34d0a35fde65cf2e30ca35fb38b2e023964ab4))
* **cua-driver:** add restart-free scoped browser grants and live revocation ([#10424](https://github.com/trycua/cua/issues/10424)) ([62f8625](https://github.com/trycua/cua/commit/62f862545a7140194bd6373f86ff7778781d93c4))
* **cua-driver:** GPU-scaled and JPEG get_desktop_state screenshots ([#10595](https://github.com/trycua/cua/issues/10595)) ([0984601](https://github.com/trycua/cua/commit/09846015de414ee21338dd6d0b4d8416996ac40a))
* **cua-driver:** ship portal video capture in Linux releases ([#10485](https://github.com/trycua/cua/issues/10485)) ([8d62d24](https://github.com/trycua/cua/commit/8d62d24acc437c3fc36953a2fc6dfb1e09592d2b))
* **cua-driver:** standardize Linux Wayland on Portals, ext/wlr protocols and cua-compositor ([#10421](https://github.com/trycua/cua/issues/10421)) ([4cf1f15](https://github.com/trycua/cua/commit/4cf1f1561a70f597a9ff99cf72e4d984d6485d42))
* **cua-driver:** turn native Wayland on by default on verified compositors ([#10474](https://github.com/trycua/cua/issues/10474)) ([cbdcc28](https://github.com/trycua/cua/commit/cbdcc288c7f1271974d7b0fa298921bb7baaef84))


### Bug Fixes

* **cua-driver:** a Linux session whose GNOME Shell owns its bus name counts as GNOME for the accessibility advertisement ([#9005](https://github.com/trycua/cua/issues/9005)) ([2fee733](https://github.com/trycua/cua/commit/2fee733902b296a8957f7d698d5d91cb909538bb))
* **cua-driver:** attach macOS AXObserver to main run loop and serialize feed transitions ([#10365](https://github.com/trycua/cua/issues/10365)) ([1b68a72](https://github.com/trycua/cua/commit/1b68a7226511628f2c74bad1837243e7a16fbce8))
* **cua-driver:** attach to the Windows foreground thread only when it answers WM_NULL within 250 ms ([#8363](https://github.com/trycua/cua/issues/8363)) ([06519df](https://github.com/trycua/cua/commit/06519df115af8c497316c197eb025ee360e806f4))
* **cua-driver:** avoid forcing foreground on Windows desktop clicks ([#9548](https://github.com/trycua/cua/issues/9548)) ([66370c6](https://github.com/trycua/cua/commit/66370c633cd3f94c0f4678f54d00e32c64e36f11))
* **cua-driver:** batch telemetry into daily rollups and auto-disable in CI ([#10332](https://github.com/trycua/cua/issues/10332)) ([1b26997](https://github.com/trycua/cua/commit/1b2699726e66157669c5c8110bce64317b85a916))
* **cua-driver:** capture macOS windows that hang past a display edge whole ([#10517](https://github.com/trycua/cua/issues/10517)) ([d5bb961](https://github.com/trycua/cua/commit/d5bb961585a82a2fbbfd8831f283defa45ea838d))
* **cua-driver:** check daemon availability once more after final sleep ([#10405](https://github.com/trycua/cua/issues/10405)) ([c3b2489](https://github.com/trycua/cua/commit/c3b2489eed3974978a998fe0d306c3cb841fdd10))
* **cua-driver:** click Wayland elements with the session's own pointer ([#10466](https://github.com/trycua/cua/issues/10466)) ([ac0cb22](https://github.com/trycua/cua/commit/ac0cb2244670e788fcab8075aeedd7e4f32e96a6))
* **cua-driver:** close seven desktop bugs and type the platform interface ([#10340](https://github.com/trycua/cua/issues/10340)) ([2849801](https://github.com/trycua/cua/commit/28498017157daed6ef583f8e654138edead1d93e))
* **cua-driver:** coalesce macOS SCK window capture retries and skip SkyLight fallback when stalled ([#10587](https://github.com/trycua/cua/issues/10587)) ([09368b3](https://github.com/trycua/cua/commit/09368b3f7e329d89c5581e07493dc086b33f109e))
* **cua-driver:** deduplicate macOS capture IPCs, filter shareable content, and hedge SkyLight ([#10422](https://github.com/trycua/cua/issues/10422)) ([ea41115](https://github.com/trycua/cua/commit/ea41115b7126aece476fde94f274b46c50551f3e))
* **cua-driver:** detect symlinked app bundles and inspect system TCC DB in doctor ([#10480](https://github.com/trycua/cua/issues/10480)) ([40b7727](https://github.com/trycua/cua/commit/40b7727f1dd4b36912dcd298c1aee0696bd19897))
* **cua-driver:** distinguish macOS 27.3+ per-app Accessibility trust scope ([#10398](https://github.com/trycua/cua/issues/10398)) ([ea4631f](https://github.com/trycua/cua/commit/ea4631f054b81e4975c72bef2219be6f0bb2f197))
* **cua-driver:** fail Linux doctor when the RemoteDesktop portal backend offers no input devices ([#8639](https://github.com/trycua/cua/issues/8639)) ([e6e0c46](https://github.com/trycua/cua/commit/e6e0c463e1f348f967f6a46a40984eee64246107))
* **cua-driver:** flush the GTK repaint after a macOS background click ([#9404](https://github.com/trycua/cua/issues/9404)) ([fe6c59e](https://github.com/trycua/cua/commit/fe6c59ee45cceb422aa82d62fcff1ebcbe2c2b46)), closes [#8034](https://github.com/trycua/cua/issues/8034)
* **cua-driver:** give cold macOS Chromium its full page-tree wait under a short walk budget ([#10528](https://github.com/trycua/cua/issues/10528)) ([4bbcee5](https://github.com/trycua/cua/commit/4bbcee555dbf570d571d9527fef28847b5c095cf))
* **cua-driver:** harden loan target close matching and limit short-circuit ([#10486](https://github.com/trycua/cua/issues/10486)) ([50e4959](https://github.com/trycua/cua/commit/50e4959e2592bffbbf9c6a1f6f03adae5c9669c3))
* **cua-driver:** honor --socket in permissions status ([#10604](https://github.com/trycua/cua/issues/10604)) ([4de4877](https://github.com/trycua/cua/commit/4de48776f41387a52034f5e9686cdc94f8869afa)), closes [#7741](https://github.com/trycua/cua/issues/7741)
* **cua-driver:** hover a window point with the real pointer on request, and don't refuse a window hover when the cursor overlay is missing ([#9678](https://github.com/trycua/cua/issues/9678)) ([6fe4783](https://github.com/trycua/cua/commit/6fe4783be9303459a09b500fc19eccc7f8abc2d8))
* **cua-driver:** include capture_id and region details in MCP text ([#7195](https://github.com/trycua/cua/issues/7195)) ([7184986](https://github.com/trycua/cua/commit/718498618b19f5ed565304f8324af1d9ce5931a9)), closes [#6731](https://github.com/trycua/cua/issues/6731)
* **cua-driver:** isolate macOS launch helper binary and clean up foreground HID drag ([#10350](https://github.com/trycua/cua/issues/10350)) ([ebb53ff](https://github.com/trycua/cua/commit/ebb53ff63aa34e4083009db86b9bc147918bb465))
* **cua-driver:** keep macOS Chromium AX enablement wait from starving tree walk ([#10501](https://github.com/trycua/cua/issues/10501)) ([ac9fadb](https://github.com/trycua/cua/commit/ac9fadb61c38e476cc14f3ac6ffe7ae9a6fbda35))
* **cua-driver:** keep macOS recorder state walks inside their budget ([#10552](https://github.com/trycua/cua/issues/10552)) ([0f6be82](https://github.com/trycua/cua/commit/0f6be82015454bb2b2caeb3be8f6493393a942fb))
* **cua-driver:** keep occluded same-bounds browser windows ambiguous and align tab visibility E2E ([#10496](https://github.com/trycua/cua/issues/10496)) ([ea7f7df](https://github.com/trycua/cua/commit/ea7f7df0f07f75faef6f8d6bd779cada5850ee08))
* **cua-driver:** keep serving after accept errors and shut down cleanly on signals ([#10544](https://github.com/trycua/cua/issues/10544)) ([2102026](https://github.com/trycua/cua/commit/210202669448b5e85642e703e858d2583a8a2806))
* **cua-driver:** keep Windows Chromium background input on its intended target ([#10556](https://github.com/trycua/cua/issues/10556)) ([8951886](https://github.com/trycua/cua/commit/8951886be6efde1e2a0b4d7206aa0f5ff7d62211))
* **cua-driver:** let run_steps continue after a step closes its target window ([#10045](https://github.com/trycua/cua/issues/10045)) ([d27a851](https://github.com/trycua/cua/commit/d27a851e11e051497a93dd3daf6200ebb220c2c9))
* **cua-driver:** let the display sleep during permission polling ([#9341](https://github.com/trycua/cua/issues/9341)) ([41e93d2](https://github.com/trycua/cua/commit/41e93d20b3ded5f5902863d1ffd62f85e514229e))
* **cua-driver:** Linux XTest typing ignores latched and locked modifiers ([#9084](https://github.com/trycua/cua/issues/9084)) ([3b85e78](https://github.com/trycua/cua/commit/3b85e789f4374b1ed7cd02d7ce0eacf7511ae4c5))
* **cua-driver:** list every Windows key name in the press_key description ([#9744](https://github.com/trycua/cua/issues/9744)) ([aafc51b](https://github.com/trycua/cua/commit/aafc51bb2c758bc605fe105429deeb8ffa702fcc))
* **cua-driver:** make pacing unit tests deterministic with injected clocks ([#10541](https://github.com/trycua/cua/issues/10541)) ([c69b181](https://github.com/trycua/cua/commit/c69b1819c6a9fa71af4bcf25a006ead7655092a8))
* **cua-driver:** omit foreground escalation when unavailable on Hyprland ([#10612](https://github.com/trycua/cua/issues/10612)) ([6243412](https://github.com/trycua/cua/commit/6243412958a69b226caa73dcfe64f5cfa72ba81d)), closes [#7900](https://github.com/trycua/cua/issues/7900)
* **cua-driver:** place Firefox and GTK windows under XWayland on KWin ([#10269](https://github.com/trycua/cua/issues/10269)) ([3575faf](https://github.com/trycua/cua/commit/3575fafb52097a3678fe5604c5341e6e7f797423))
* **cua-driver:** populate macOS SCShareableContent cache lazily on capture ([#10467](https://github.com/trycua/cua/issues/10467)) ([92a579c](https://github.com/trycua/cua/commit/92a579c079465c02750675059ad6cbf9c6943ef0))
* **cua-driver:** preserve macOS screencapture fallback and off-Space SkyLight bounds ([#10494](https://github.com/trycua/cua/issues/10494)) ([0a887db](https://github.com/trycua/cua/commit/0a887dbaba01f802ce42a622f89cb34c7d10b9dc))
* **cua-driver:** preserve screenshots on AxUnresolved and bound macOS AX walk IPCs ([#10436](https://github.com/trycua/cua/issues/10436)) ([54ecc9b](https://github.com/trycua/cua/commit/54ecc9b4b202eace6f799e3c45c6fbd8254bdd31))
* **cua-driver:** preserve X11 modal focus and isolate Linux input state ([#10330](https://github.com/trycua/cua/issues/10330)) ([f91ade7](https://github.com/trycua/cua/commit/f91ade7bb787be4208ffa2d500565b8883b1bfaf))
* **cua-driver:** press Windows punctuation chords on the target's keyboard layout ([#10369](https://github.com/trycua/cua/issues/10369)) ([9dcbcbd](https://github.com/trycua/cua/commit/9dcbcbd72870c87feb2db6c522ea1e051b2e23ae))
* **cua-driver:** prevent Windows foreground type_text from repeating the last character ([#9525](https://github.com/trycua/cua/issues/9525)) ([3cfdc67](https://github.com/trycua/cua/commit/3cfdc6731f4ffa02d644b05205bfc2e5cd23737b))
* **cua-driver:** prune closed off-screen windows still on the current Space ([#10411](https://github.com/trycua/cua/issues/10411)) ([a0df395](https://github.com/trycua/cua/commit/a0df395219d877f32191fcf9ce04dd87c808542e))
* **cua-driver:** prune closed titled ghost windows and preflight foreground HID targets ([#10359](https://github.com/trycua/cua/issues/10359)) ([f0e5aa8](https://github.com/trycua/cua/commit/f0e5aa8e7155661183678541a78d65c6ac48a3e7))
* **cua-driver:** publish an element's AXHelp on macOS get_window_state ([#10558](https://github.com/trycua/cua/issues/10558)) ([bb51886](https://github.com/trycua/cua/commit/bb518869a2000def6edbc6a52512a8419b035fd8))
* **cua-driver:** publish capture_id for AxUnresolved screenshots ([#10497](https://github.com/trycua/cua/issues/10497)) ([e1c067e](https://github.com/trycua/cua/commit/e1c067e0794ef3a26547895be865555dee278cbe))
* **cua-driver:** read macOS text that contains half an emoji ([#10477](https://github.com/trycua/cua/issues/10477)) ([d809e8c](https://github.com/trycua/cua/commit/d809e8c0e9817836f7ad8f4d12821fcd110c24a1))
* **cua-driver:** refuse a Windows element action on a hung app within 2 s instead of waiting for it ([#8362](https://github.com/trycua/cua/issues/8362)) ([48cd6c4](https://github.com/trycua/cua/commit/48cd6c41988b6abc6a53c9a692ed18af65b94abb))
* **cua-driver:** refuse background type_text when a target rejects the write ([#10588](https://github.com/trycua/cua/issues/10588)) ([9d61cb1](https://github.com/trycua/cua/commit/9d61cb138a9807c047d7cf94b22762207eb88f11))
* **cua-driver:** refuse the UIA walk of a higher-integrity Windows target ([#8905](https://github.com/trycua/cua/issues/8905)) ([10df21d](https://github.com/trycua/cua/commit/10df21d1b963354ead45b15757405fb21ea65f3b))
* **cua-driver:** refuse ValuePattern type_text when the current value is unreadable ([#8692](https://github.com/trycua/cua/issues/8692)) ([f93861c](https://github.com/trycua/cua/commit/f93861ca215416fcedd872e96e44783607a49a03))
* **cua-driver:** report a failed release lookup next to the cached version ([#10409](https://github.com/trycua/cua/issues/10409)) ([deabb50](https://github.com/trycua/cua/commit/deabb504f5090882e9845f0277fa0a4912bc725b))
* **cua-driver:** report the running build's bundle, CLI links, TCC rows and daemon plist in diagnose ([#8785](https://github.com/trycua/cua/issues/8785)) ([0674f76](https://github.com/trycua/cua/commit/0674f763bb782b6e91d114cab1876be31498fd27))
* **cua-driver:** resolve id-less macOS destroy notices before voiding foreground loans ([#10522](https://github.com/trycua/cua/issues/10522)) ([f1fdd8f](https://github.com/trycua/cua/commit/f1fdd8ff10b68b97ef4e0d2acd822a723044df60))
* **cua-driver:** restore macOS background click priming, key focus check, and toolkit cache safety ([#10500](https://github.com/trycua/cua/issues/10500)) ([405c43c](https://github.com/trycua/cua/commit/405c43c447afd4426f75149a52ddc73a1ff982ba))
* **cua-driver:** retry connect's agent CLI spawn on ETXTBSY ([#8544](https://github.com/trycua/cua/issues/8544)) ([1151046](https://github.com/trycua/cua/commit/11510467b022cc2ad550e1b35a4e712582634d42)), closes [#8468](https://github.com/trycua/cua/issues/8468)
* **cua-driver:** reuse macOS virtual display identities ([#10469](https://github.com/trycua/cua/issues/10469)) ([7305a6c](https://github.com/trycua/cua/commit/7305a6c4a019473b50259af7f5912647f8867067))
* **cua-driver:** say when parse_visual_regions cannot work, and stop one session's captures evicting another's ([#9677](https://github.com/trycua/cua/issues/9677)) ([39aa832](https://github.com/trycua/cua/commit/39aa83294a0879c36b7f27555d896678b892f04a))
* **cua-driver:** scope delegated session expiry pruning to the caller runtime scope ([#10554](https://github.com/trycua/cua/issues/10554)) ([39c904e](https://github.com/trycua/cua/commit/39c904e22c4fbd9cc151880ef8b1ba633ab7abfc))
* **cua-driver:** send opening keys to web menu buttons in the background on macOS ([#10407](https://github.com/trycua/cua/issues/10407)) ([9032767](https://github.com/trycua/cua/commit/9032767d86c306cb319fc724fd316807df7c6f0d))
* **cua-driver:** serve packed MCP on --socket and restart idle stale daemon ([#10593](https://github.com/trycua/cua/issues/10593)) ([a81278b](https://github.com/trycua/cua/commit/a81278b035d939abb621740ff62aa191b29736fa))
* **cua-driver:** simplify browser onboarding, active-tab binding, and doctor checks ([#10418](https://github.com/trycua/cua/issues/10418)) ([e0c2950](https://github.com/trycua/cua/commit/e0c2950c3923b0e60c6c3499daa4980280c7950a))
* **cua-driver:** stabilize macOS bring_to_front verification and reserve fallback capture budget ([#10356](https://github.com/trycua/cua/issues/10356)) ([d8eb3e7](https://github.com/trycua/cua/commit/d8eb3e7b50ca656b2c4bfd4a03cad6da4256fcfd))
* **cua-driver:** stop caching locked state in macOS screen-lock cache ([#10437](https://github.com/trycua/cua/issues/10437)) ([31568d2](https://github.com/trycua/cua/commit/31568d2067f62e666c2bea59e35d704301b8b473)), closes [#10430](https://github.com/trycua/cua/issues/10430)
* **cua-driver:** stop claiming bring_to_front binds later input on Linux ([#9321](https://github.com/trycua/cua/issues/9321)) ([6259e71](https://github.com/trycua/cua/commit/6259e713d730b54aab8be7c77811d8cd123cab4b))
* **cua-driver:** stop Linux type_text and set_value writing past a Qt line edit validator; in the background, type_text by token into Qt line edits and spin boxes refuses until [#8188](https://github.com/trycua/cua/issues/8188) lands, and set_value there needs a writable /dev/uinput or else refuses with set_value_unavailable, which [#8188](https://github.com/trycua/cua/issues/8188) does not change (foreground works for both) ([44f929e](https://github.com/trycua/cua/commit/44f929ec4cb7f12ad94919c83ae4b925b33bc813))
* **cua-driver:** stop repeating Linux AT-SPI cold-start waits on warm reads ([#10489](https://github.com/trycua/cua/issues/10489)) ([20da509](https://github.com/trycua/cua/commit/20da509ff4deb66cd95c7201303bb80aeac09ce3))
* **cua-driver:** stop the stray second press after macOS 27 background clicks and drags ([#9358](https://github.com/trycua/cua/issues/9358)) ([1efa147](https://github.com/trycua/cua/commit/1efa147b1bd660011629bb037f78e1344d7e9ffb))
* **cua-driver:** stop the video startup probe skewing recording times ([#6239](https://github.com/trycua/cua/issues/6239)) ([1444839](https://github.com/trycua/cua/commit/1444839b01c544b7299a878d6de62ca216832385))
* **cua-driver:** surface AT-SPI Text content as value on State::Editable controls ([#8517](https://github.com/trycua/cua/issues/8517)) ([653a362](https://github.com/trycua/cua/commit/653a362e66b1d33b040c9f53916545bb531a7474))
* **cua-driver:** switch background Chromium tabs through UIA selection ([#10446](https://github.com/trycua/cua/issues/10446)) ([1aea4f3](https://github.com/trycua/cua/commit/1aea4f355fdf57c804c222849414b374192e663f))
* **cua-driver:** track explicit SnapshotFrameInput in SnapshotStore ([#10322](https://github.com/trycua/cua/issues/10322)) ([bb3ab63](https://github.com/trycua/cua/commit/bb3ab635118e3802a551e985b8401ac2c466d88f))
* **cua-driver:** treat CRLF-stored newlines as delivered in Windows type_text verification ([#9334](https://github.com/trycua/cua/issues/9334)) ([b0ae93c](https://github.com/trycua/cua/commit/b0ae93c2080c5e35a36d84386b13521c2c2c2f4a)), closes [#7712](https://github.com/trycua/cua/issues/7712)
* **cua-driver:** type at the caret in packaged Notepad on Windows ([#10476](https://github.com/trycua/cua/issues/10476)) ([5418738](https://github.com/trycua/cua/commit/54187385ea88b52146fef1782a0f9c44233558c0))
* **cua-driver:** typecheck SDK guide cleanup examples ([#8917](https://github.com/trycua/cua/issues/8917)) ([355fd04](https://github.com/trycua/cua/commit/355fd04cd901819b2d87ab272364405cea39c5d4))
* **cua-driver:** unblock macOS release gate (overlay startup race and revert [#10582](https://github.com/trycua/cua/issues/10582)) ([#10616](https://github.com/trycua/cua/issues/10616)) ([423d7db](https://github.com/trycua/cua/commit/423d7db8aaba9ef449724a4607a108df36a714fc))
* **cua-driver:** unify macOS foreground target refusal errors across click, drag, and type_text ([#10367](https://github.com/trycua/cua/issues/10367)) ([f4415af](https://github.com/trycua/cua/commit/f4415af919c1e1de9c71cd09787759f0ed35dc92))
* **cua-driver:** unminimize macOS windows in bring_to_front and report visibility honestly ([#10569](https://github.com/trycua/cua/issues/10569)) ([0efd94d](https://github.com/trycua/cua/commit/0efd94d836b971d5185f06f53304529956074471))
* **cua-driver:** use verified macOS window previews when embedded hosts cannot read replayd approvals ([#10305](https://github.com/trycua/cua/issues/10305)) ([ade6600](https://github.com/trycua/cua/commit/ade6600060d9941d7450be4c2465a3a51619aae2))
* **cua-driver:** wait for attached macOS sheets to become key before foreground input ([#10582](https://github.com/trycua/cua/issues/10582)) ([efe8513](https://github.com/trycua/cua/commit/efe85137bb61cea4a9cdb328ed2280e48df31cb0))
* **cua-driver:** wait for the embedded demo result ([#10363](https://github.com/trycua/cua/issues/10363)) ([aabed59](https://github.com/trycua/cua/commit/aabed59fe46e535427e29d2934e1dcb3de812a33)), closes [#7740](https://github.com/trycua/cua/issues/7740)
* **cua-driver:** write set_value as a number only to macOS controls that hold one ([#10513](https://github.com/trycua/cua/issues/10513)) ([70b73f1](https://github.com/trycua/cua/commit/70b73f1fa43192d56336ebe84bf91ea42d32f725))


### Performance Improvements

* **cua-driver:** batch Windows UIA containers and cut Linux AT-SPI D-Bus round trips ([#10413](https://github.com/trycua/cua/issues/10413)) ([1967720](https://github.com/trycua/cua/commit/1967720c3550d94e4ff3412c739b2d1db8c1859b))
* **cua-driver:** bound macOS post-capture get_window_state facts and reuse window state ([#10386](https://github.com/trycua/cua/issues/10386)) ([a1a4429](https://github.com/trycua/cua/commit/a1a4429dea152fd38d412324939926cbb44b5187))
* **cua-driver:** cache macOS SCDisplay handle across main-display captures ([#10372](https://github.com/trycua/cua/issues/10372)) ([ce1b8c9](https://github.com/trycua/cua/commit/ce1b8c9818e40db1864f21bf2dcccb7514844c7b))
* **cua-driver:** cache macOS SCShareableContent and gate SkyLight hedge ([#10461](https://github.com/trycua/cua/issues/10461)) ([67f9183](https://github.com/trycua/cua/commit/67f9183081a18250f845bc7518f11199fb97b783))
* **cua-driver:** cache macOS Space and frontmost-process state with observer gating ([#10443](https://github.com/trycua/cua/issues/10443)) ([4027bcd](https://github.com/trycua/cua/commit/4027bcdcd2948f8b8c722400f7a571b5b8087668))
* **cua-driver:** cache overlay SCWindow, raise window-plan TTL to 15s, and single-pass encode get_desktop_state ([#10384](https://github.com/trycua/cua/issues/10384)) ([cc536a8](https://github.com/trycua/cua/commit/cc536a888258a265c1cc9378c7b6688e550c76f5))
* **cua-driver:** coalesce macOS overlay commits and guard background frame-size cache ([#10508](https://github.com/trycua/cua/issues/10508)) ([b50ad81](https://github.com/trycua/cua/commit/b50ad811c2319cc2f9103976b7c0e8b9f1c94b93))
* **cua-driver:** coalesce macOS overlay pinning and cut aim_at_pixel IPC stalls ([#10537](https://github.com/trycua/cua/issues/10537)) ([b81e876](https://github.com/trycua/cua/commit/b81e8763167f7490135872558849073aa464788f))
* **cua-driver:** cut Windows UI reads and macOS click latency ([#10338](https://github.com/trycua/cua/issues/10338)) ([14829d6](https://github.com/trycua/cua/commit/14829d621f10a1ad6a919c57a64e6fa10a2d5a67))
* **cua-driver:** deduplicate macOS OnScreenWindows scans across action tools ([#10387](https://github.com/trycua/cua/issues/10387)) ([b8a4852](https://github.com/trycua/cua/commit/b8a48528eec572feda925caacb093c81a3a45c74))
* **cua-driver:** deduplicate macOS pre-click CGWindowList snapshots ([#10381](https://github.com/trycua/cua/issues/10381)) ([2a37a0a](https://github.com/trycua/cua/commit/2a37a0a800c1f75c7bc574deb12bc7457abc5322))
* **cua-driver:** defer macOS AX-unresolved revalidation and drop SkyLight hedge ([#10487](https://github.com/trycua/cua/issues/10487)) ([948b649](https://github.com/trycua/cua/commit/948b649e253e2037d226c275b798688a348ad07d))
* **cua-driver:** eliminate O(W) SkyLight Space queries and redundant window scans on macOS ([#10388](https://github.com/trycua/cua/issues/10388)) ([3d44d27](https://github.com/trycua/cua/commit/3d44d273637442633cabdc4824f58b9b11a85d43))
* **cua-driver:** eliminate redundant click CGWindowList scans, unify incremental watch detection, and bound aim_gate ([#10570](https://github.com/trycua/cua/issues/10570)) ([853b738](https://github.com/trycua/cua/commit/853b73873f1bee9ffe360db06bc138fb4f12b4bb))
* **cua-driver:** eliminate redundant intra-call WindowServer IPCs in macOS click and press_key ([#10451](https://github.com/trycua/cua/issues/10451)) ([1e55b23](https://github.com/trycua/cua/commit/1e55b230e999c0dfe3b9f0eee4ef2c086a7b0f5e))
* **cua-driver:** eliminate redundant macOS press_key IPCs and cache process metadata ([#10540](https://github.com/trycua/cua/issues/10540)) ([85dc479](https://github.com/trycua/cua/commit/85dc479c29d70642f6cc378f3a3c455d201bd2ad))
* **cua-driver:** eliminate redundant macOS WindowServer IPCs on click and press_key ([#10430](https://github.com/trycua/cua/issues/10430)) ([a7b3dba](https://github.com/trycua/cua/commit/a7b3dba51c637b5a21758a03978252288f4d68c5))
* **cua-driver:** end fixed waits once the target has reacted ([#10483](https://github.com/trycua/cua/issues/10483)) ([7e333dd](https://github.com/trycua/cua/commit/7e333dd8cdb00c43c773279e48f36feabaeb7cca))
* **cua-driver:** end macOS set_value waits when the field is ready ([#10598](https://github.com/trycua/cua/issues/10598)) ([9bffc64](https://github.com/trycua/cua/commit/9bffc6440a0dcb3777549e243d75e6f1edf3e981))
* **cua-driver:** finish eliminating redundant macOS press_key IPCs ([#10559](https://github.com/trycua/cua/issues/10559)) ([8ca0bd4](https://github.com/trycua/cua/commit/8ca0bd4481df90bf6c06a41750266fdf2c4cfe9c))
* **cua-driver:** gate macOS overlay repin on epoch changes, stop 12.5 Hz idle HID hover polling, and cache bundle_names_for_pid ([#10585](https://github.com/trycua/cua/issues/10585)) ([8cea945](https://github.com/trycua/cua/commit/8cea945d0ac200e29349a5c3371bb9e09758f86b))
* **cua-driver:** keep small edits to large window snapshots in the diff ([#10374](https://github.com/trycua/cua/issues/10374)) ([337124f](https://github.com/trycua/cua/commit/337124fda2f25e247dfa40ff21b917bc8c800065))
* **cua-driver:** make macOS watch startup non-blocking and cache/bound preflight ([#10464](https://github.com/trycua/cua/issues/10464)) ([466794f](https://github.com/trycua/cua/commit/466794fa9a7a04f9769d2e35315dcbe876229eff))
* **cua-driver:** move PinAbove WindowServer IPC off OVERLAY.map and eliminate secondary CGWindowList double-scans ([#10578](https://github.com/trycua/cua/issues/10578)) ([f1252a2](https://github.com/trycua/cua/commit/f1252a2163d10fb64ed47f51f44d280c8281bf63))
* **cua-driver:** optimize capture_registry, PNG encode, Linux double-encode, macOS GPU scale, and Windows PrintWindow cache ([#10432](https://github.com/trycua/cua/issues/10432)) ([7fd9ce9](https://github.com/trycua/cua/commit/7fd9ce9702841df0c7d4e8ceea3933a39fa2b0db))
* **cua-driver:** paint just the cursor area on Wayland ([#10360](https://github.com/trycua/cua/issues/10360)) ([d07f3fa](https://github.com/trycua/cua/commit/d07f3fa1a4ae31842facd335de183304ab8bdd08))
* **cua-driver:** read macOS browser listeners through libproc instead of lsof ([#10525](https://github.com/trycua/cua/issues/10525)) ([46ba488](https://github.com/trycua/cua/commit/46ba48849e5ec2f261033564c134866a7437407f))
* **cua-driver:** replace heavy browser attach stack with lean CDP codemode wrapper ([#10380](https://github.com/trycua/cua/issues/10380)) ([25cbc01](https://github.com/trycua/cua/commit/25cbc01ce530c2db116b43c0e73c93691599c1cf))
* **cua-driver:** size macOS windows without capturing them ([#10390](https://github.com/trycua/cua/issues/10390)) ([9367377](https://github.com/trycua/cua/commit/9367377ba9d41398344248d84cc1988fd7b6c870))
* **cua-driver:** speed up Linux window reads, CLI calls and macOS table reads ([#10349](https://github.com/trycua/cua/issues/10349)) ([9670770](https://github.com/trycua/cua/commit/9670770606b056810ba4d85a01c8c60a77e79789))

## [0.86.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.85.1...cua-driver-rs-v0.86.0) (2026-12-24)


### ⚠ BREAKING CHANGES

* **cua-driver:** Use browser CDP for pages, click and press_key for gestures, get_desktop_state for display and pointer metadata, and set_agent_cursor for live cursor updates. Migrate Spaces, generated SDK bindings, CLI documentation, and test clients together.

### Features

* **cua-driver:** add MCP browser targeting, focus policy and image defaults ([#10260](https://github.com/trycua/cua/issues/10260)) ([a01e6af](https://github.com/trycua/cua/commit/a01e6afd585107094433a5e19eac483d1bcbe04e))
* **cua-driver:** retire the page stack and consolidate desktop tools ([#10280](https://github.com/trycua/cua/issues/10280)) ([d283957](https://github.com/trycua/cua/commit/d2839575820c9eb8339412f42b1a704d81ee2919))


### Bug Fixes

* **cua-driver:** bound and park macOS custom cursor theme repaints ([#10270](https://github.com/trycua/cua/issues/10270)) ([3333f37](https://github.com/trycua/cua/commit/3333f3756612aa2b9cd40cefc9afc6bf4bba5b10)), closes [#8345](https://github.com/trycua/cua/issues/8345)
* **cua-driver:** bound macOS window capture deadline, pre-warm SCK, and emit stage timings ([#10316](https://github.com/trycua/cua/issues/10316)) ([0c90e01](https://github.com/trycua/cua/commit/0c90e01d6fb749c95daae79a2f1177619713239b))
* **cua-driver:** correlate generic Wayland foreign toplevels to PIDs fail-closed ([#10254](https://github.com/trycua/cua/issues/10254)) ([8bfc6b3](https://github.com/trycua/cua/commit/8bfc6b311cf403fdc93af1467055a99d1f542f6d)), closes [#9668](https://github.com/trycua/cua/issues/9668)
* **cua-driver:** describe Windows scroll element_token and Linux launch_app bundle_id accurately ([#9575](https://github.com/trycua/cua/issues/9575)) ([b133d0e](https://github.com/trycua/cua/commit/b133d0e64b4d89477175807fc2a5e64ff5fe8325))
* **cua-driver:** explain per-app control permissions on macOS 27.3 ([#10307](https://github.com/trycua/cua/issues/10307)) ([8b98edb](https://github.com/trycua/cua/commit/8b98edbdab96fcfd22fa6dbac536953dff02525a))
* **cua-driver:** filter transient Windows MSAA menu events and wait for live caret blinks ([#10324](https://github.com/trycua/cua/issues/10324)) ([452b42d](https://github.com/trycua/cua/commit/452b42d6db5238f5598835c783610eec68efbb1e))
* **cua-driver:** give each connection its own live session labels ([#10294](https://github.com/trycua/cua/issues/10294)) ([ddb518b](https://github.com/trycua/cua/commit/ddb518b1b04ddf32ef08bd76f70c5fc9e5b1eaa3))
* **cua-driver:** index and click actionless macOS AXLink nodes ([#10277](https://github.com/trycua/cua/issues/10277)) ([be69a6f](https://github.com/trycua/cua/commit/be69a6faf0dee20491c30544bc90f36e6be56024)), closes [#9254](https://github.com/trycua/cua/issues/9254)
* **cua-driver:** make macOS AX reveal scroll symmetric across clipped and long containers ([#10262](https://github.com/trycua/cua/issues/10262)) ([8bebb22](https://github.com/trycua/cua/commit/8bebb2273cf7df2986d5391889f88ca14e6bb1e8)), closes [#9387](https://github.com/trycua/cua/issues/9387)
* **cua-driver:** report browser access and keep native input on target ([#10257](https://github.com/trycua/cua/issues/10257)) ([2316fd0](https://github.com/trycua/cua/commit/2316fd012b2e42c8d58df9a17c67915c29bf92a2))
* **cua-driver:** report honest overlay availability for agent cursor tools ([#10274](https://github.com/trycua/cua/issues/10274)) ([12a2a30](https://github.com/trycua/cua/commit/12a2a305da71c42cf49c61e7b3fac557daba4c86)), closes [#8031](https://github.com/trycua/cua/issues/8031)
* **cua-driver:** treat ScreenSaver.GetActive NotSupported as unsupported ([#10299](https://github.com/trycua/cua/issues/10299)) ([77757a6](https://github.com/trycua/cua/commit/77757a6f3962cbbe50284bfba3312dab7781f71a)), closes [#10296](https://github.com/trycua/cua/issues/10296)
* **cua-driver:** unblock release gate Windows hotkey, apt local .deb, and large diffs ([#10321](https://github.com/trycua/cua/issues/10321)) ([37de77d](https://github.com/trycua/cua/commit/37de77d1a3ab4a9dd51c423fd812f60c1487a4db))
* **cua-driver:** use Cargo's emitted SDK library for bindings ([#10301](https://github.com/trycua/cua/issues/10301)) ([4c20f12](https://github.com/trycua/cua/commit/4c20f12150eacae8b73e24f90ec133148c0167f2))
* **cua-driver:** wait for macOS popup menu dismissal after set_value selection (CUA-5356) ([#10275](https://github.com/trycua/cua/issues/10275)) ([6c67bb0](https://github.com/trycua/cua/commit/6c67bb0bd8f63edc1dfef36d470bec1e339e86fc)), closes [#10211](https://github.com/trycua/cua/issues/10211)
* **hyprland-plugin:** avoid mixed enum/int ternary in bind_seat capabilities ([#10255](https://github.com/trycua/cua/issues/10255)) ([43285cf](https://github.com/trycua/cua/commit/43285cfb613e240a9e3bc167256142edef98685b))


### Performance Improvements

* **cua-driver:** share bounded accessibility reads and browser setup ([#10320](https://github.com/trycua/cua/issues/10320)) ([a3795cf](https://github.com/trycua/cua/commit/a3795cfeeab9771626acf9c75577480485b0e8f0))
* **cua-driver:** share desktop dispatch and fast foreground input ([#10302](https://github.com/trycua/cua/issues/10302)) ([a5dca5b](https://github.com/trycua/cua/commit/a5dca5bafa34a24070a01af8ffdf8d08e340feec))
* **cua-driver:** trim macOS action, window read and CLI startup latency ([#10263](https://github.com/trycua/cua/issues/10263)) ([7b34f85](https://github.com/trycua/cua/commit/7b34f85f82fc060773d036cebfbf6b8b3366f422))

## [0.85.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.85.0...cua-driver-rs-v0.85.1) (2026-12-23)


### Bug Fixes

* **cua-driver:** align Windows session badge hover with rendered bounds ([#10251](https://github.com/trycua/cua/issues/10251)) ([3b38ff5](https://github.com/trycua/cua/commit/3b38ff5f84962de342774ad11fa151b734632ab6))
* **cua-driver:** confirm KWin Wayland focus readiness, gate counts, and read-back on foreground type_text ([#10238](https://github.com/trycua/cua/issues/10238)) ([4eeb48a](https://github.com/trycua/cua/commit/4eeb48ae6c61d60761dafea6b2681c53da70dbe9)), closes [#9638](https://github.com/trycua/cua/issues/9638)
* **cua-driver:** read the Windows UIA tree one element per call ([#10239](https://github.com/trycua/cua/issues/10239)) ([9b22d35](https://github.com/trycua/cua/commit/9b22d35dcdf0ae0ed874312eb4ce2353b79a3f42))
* **cua-driver:** require get_desktop_state before macOS desktop scroll ([#10227](https://github.com/trycua/cua/issues/10227)) ([5431661](https://github.com/trycua/cua/commit/543166103984975c20001e3c532f529178a1e99c)), closes [#9795](https://github.com/trycua/cua/issues/9795)
* **cua-driver:** scale Windows agent cursor and session badge with display DPI ([#10231](https://github.com/trycua/cua/issues/10231)) ([2e7105c](https://github.com/trycua/cua/commit/2e7105cdf3de99384f85ee4e5cdc73b1c7a51d70)), closes [#10223](https://github.com/trycua/cua/issues/10223)
* **cua-driver:** send single-character Unicode events to background Chromium on macOS ([#10232](https://github.com/trycua/cua/issues/10232)) ([41bc938](https://github.com/trycua/cua/commit/41bc9386952c1448935ba4aef02fc4df16a125a8)), closes [#10212](https://github.com/trycua/cua/issues/10212)

## [0.85.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.84.1...cua-driver-rs-v0.85.0) (2026-12-23)


### ⚠ BREAKING CHANGES

* **cua-driver:** event-driven BrowserState + raw CDP browser tool, remove legacy browser engine ([#9974](https://github.com/trycua/cua/issues/9974))

### Features

* **cua-driver:** event-driven BrowserState + raw CDP browser tool, remove legacy browser engine ([#9974](https://github.com/trycua/cua/issues/9974)) ([f1a0978](https://github.com/trycua/cua/commit/f1a09780fea94d093874b042f4d350a4b752a1d8))
* **cua-driver:** route Windows background hotkeys through classic menu shortcuts ([#10082](https://github.com/trycua/cua/issues/10082)) ([dbbf5c7](https://github.com/trycua/cua/commit/dbbf5c769f5103dcdf5b4622a2d573ac9e3e2fa8))


### Bug Fixes

* **cua-driver:** attribute answering process in Windows check_permissions ([#10213](https://github.com/trycua/cua/issues/10213)) ([e2ec383](https://github.com/trycua/cua/commit/e2ec383a845356b917822d766c54675a2a894db4)), closes [#5899](https://github.com/trycua/cua/issues/5899)
* **cua-driver:** classify Windows hybrid Chromium hotkeys by target focus ([#10204](https://github.com/trycua/cua/issues/10204)) ([b7b6d8e](https://github.com/trycua/cua/commit/b7b6d8ef5c6cf7d553f2be5da421b402ad9eab40)), closes [#9183](https://github.com/trycua/cua/issues/9183)
* **cua-driver:** clean up cancelled Windows browser CIM query child ([#10102](https://github.com/trycua/cua/issues/10102)) ([61cef62](https://github.com/trycua/cua/commit/61cef62da4ea348e23a704ce94708c4b1db75f04))
* **cua-driver:** clean up desktop capture scale on session end and align macOS docs ([#10080](https://github.com/trycua/cua/issues/10080)) ([20a5b65](https://github.com/trycua/cua/commit/20a5b65235aa3b592f7725014c950f1b76458bd8))
* **cua-driver:** diagnose KWin desktop-entry binary-path mismatches ([#10088](https://github.com/trycua/cua/issues/10088)) ([392046c](https://github.com/trycua/cua/commit/392046cd418f0422dc2369f93c23a18289de05f0))
* **cua-driver:** document which window a macOS menu command takes under a sheet ([#10065](https://github.com/trycua/cua/issues/10065)) ([5db8e94](https://github.com/trycua/cua/commit/5db8e94f8a1e8b2553474b320e0224bae7eb7b31))
* **cua-driver:** export Linux AT-SPI checked and expanded element states ([#10164](https://github.com/trycua/cua/issues/10164)) ([177cff4](https://github.com/trycua/cua/commit/177cff466d74a7f033b28fa9c7e940d345204671))
* **cua-driver:** extend Linux cold-start Chromium/Electron walk budget and report cold-start timeouts ([#10185](https://github.com/trycua/cua/issues/10185)) ([925c2e0](https://github.com/trycua/cua/commit/925c2e021c0d2857d78e72dd0d55ace4e000d3d8)), closes [#4356](https://github.com/trycua/cua/issues/4356)
* **cua-driver:** finish Windows packaged launch_app wait as soon as a window appears ([#10195](https://github.com/trycua/cua/issues/10195)) ([953b4ed](https://github.com/trycua/cua/commit/953b4ededb964732d85f1518d81aed744eb5d5df)), closes [#9740](https://github.com/trycua/cua/issues/9740)
* **cua-driver:** guard Windows point typing when the target control changes ([#10198](https://github.com/trycua/cua/issues/10198)) ([0a54919](https://github.com/trycua/cua/commit/0a5491975efcd3ecda5ad1d95c9e57983b2ab644))
* **cua-driver:** harden isolated browser teardown, CDP eviction, and idle cleanup ([#10123](https://github.com/trycua/cua/issues/10123)) ([26ec4a9](https://github.com/trycua/cua/commit/26ec4a9100a8b55f37b2f016596697fcf1b5347a)), closes [#8397](https://github.com/trycua/cua/issues/8397)
* **cua-driver:** harden macOS background z-order and overlay guard ([#10152](https://github.com/trycua/cua/issues/10152)) ([33b594e](https://github.com/trycua/cua/commit/33b594e2f2e43f8e2f5953c5af259e661d3d1913)), closes [#8116](https://github.com/trycua/cua/issues/8116)
* **cua-driver:** keep Linux X11 fallback metadata discovery-only ([#10112](https://github.com/trycua/cua/issues/10112)) ([64326ea](https://github.com/trycua/cua/commit/64326ea90887314c67553e06449a7f14cbbe91d3))
* **cua-driver:** keep the current wl_output mode for Wayland virtual pointers ([#10104](https://github.com/trycua/cua/issues/10104)) ([2e00507](https://github.com/trycua/cua/commit/2e00507cdc891124294ed44541682240366ae9ac)), closes [#8859](https://github.com/trycua/cua/issues/8859)
* **cua-driver:** pin Node runtime Cargo dependencies with a lockfile ([#10165](https://github.com/trycua/cua/issues/10165)) ([01b0997](https://github.com/trycua/cua/commit/01b099701cb626cf8bb9cbcf58f5ada1e432b6f0)), closes [#5941](https://github.com/trycua/cua/issues/5941)
* **cua-driver:** place web content of XWayland windows on KWin ([#10183](https://github.com/trycua/cua/issues/10183)) ([0834099](https://github.com/trycua/cua/commit/083409983e0f9beea767234012385cc0d4251ac7))
* **cua-driver:** preserve element identity when focusing macOS web hotkeys ([#10115](https://github.com/trycua/cua/issues/10115)) ([8525fef](https://github.com/trycua/cua/commit/8525fef93c51162a3f326f18d66561f9871c028c)), closes [#9747](https://github.com/trycua/cua/issues/9747)
* **cua-driver:** preserve pixel focus refusal details ([#10084](https://github.com/trycua/cua/issues/10084)) ([6e7d168](https://github.com/trycua/cua/commit/6e7d168d54413cd88dc575b16c7aa46bde9f486c))
* **cua-driver:** probe cached UIA desktop root without enumerating children ([#10220](https://github.com/trycua/cua/issues/10220)) ([c3b3808](https://github.com/trycua/cua/commit/c3b3808a3e63d6956898286a4b7e631f0ce34924)), closes [#3895](https://github.com/trycua/cua/issues/3895)
* **cua-driver:** publish window coordinate_space and rescale host-resized coordinates ([#10216](https://github.com/trycua/cua/issues/10216)) ([99626b7](https://github.com/trycua/cua/commit/99626b76458de7acd0aaf6158031d3e7413a429c)), closes [#6138](https://github.com/trycua/cua/issues/6138)
* **cua-driver:** recover collapsed X11 AT-SPI screen bounds for element clicks ([#10190](https://github.com/trycua/cua/issues/10190)) ([710c586](https://github.com/trycua/cua/commit/710c5861e54843e3f013e6c8395054928ff99962)), closes [#9658](https://github.com/trycua/cua/issues/9658)
* **cua-driver:** recover Hyprland IPC after a compositor restart ([#10135](https://github.com/trycua/cua/issues/10135)) ([02a8979](https://github.com/trycua/cua/commit/02a89795a4937caf404b43176ffc2a71715a0b3a))
* **cua-driver:** refuse Linux input while the session screen is locked ([#10107](https://github.com/trycua/cua/issues/10107)) ([14cbde0](https://github.com/trycua/cua/commit/14cbde0157f529a660deda6ef305d22e8bc77a08)), closes [#8297](https://github.com/trycua/cua/issues/8297)
* **cua-driver:** refuse stale Linux X11 captures while screen is locked ([#10178](https://github.com/trycua/cua/issues/10178)) ([86a6995](https://github.com/trycua/cua/commit/86a6995eed1aeb93665e36c52983c56171364187))
* **cua-driver:** refuse untargeted Windows background type_text when unfocused without a sole editor ([#10143](https://github.com/trycua/cua/issues/10143)) ([23ebf22](https://github.com/trycua/cua/commit/23ebf22a817c26b0c789860b8ff132b2acc9c8d7)), closes [#9224](https://github.com/trycua/cua/issues/9224)
* **cua-driver:** reopen macOS regular apps that cold-launch windowless ([#10117](https://github.com/trycua/cua/issues/10117)) ([b15a057](https://github.com/trycua/cua/commit/b15a057df1541ae1befc7074be2c192a9edeb0da)), closes [#9957](https://github.com/trycua/cua/issues/9957)
* **cua-driver:** report and verify Linux X11 overlay exclusion in get_window_state ([#10170](https://github.com/trycua/cua/issues/10170)) ([5318831](https://github.com/trycua/cua/commit/53188310dd3baff4d25b2c4b185644c795a6de77)), closes [#5945](https://github.com/trycua/cua/issues/5945)
* **cua-driver:** report missing or invalid WAYLAND_DISPLAY in Linux list_windows ([#10100](https://github.com/trycua/cua/issues/10100)) ([59f1528](https://github.com/trycua/cua/commit/59f15287c779cf62ea818407bad7d389c47fb9c5)), closes [#8729](https://github.com/trycua/cua/issues/8729)
* **cua-driver:** restore and report foreground changes on isolated browser launch ([#10097](https://github.com/trycua/cua/issues/10097)) ([733a7a8](https://github.com/trycua/cua/commit/733a7a807373378092fd030753d2bdfd7b8db475)), closes [#9222](https://github.com/trycua/cua/issues/9222)
* **cua-driver:** reuse pooled Linux X11 uinput slaves across sessions ([#10151](https://github.com/trycua/cua/issues/10151)) ([dfc6802](https://github.com/trycua/cua/commit/dfc6802e0e42743f88a7bbb98f501886b715fed1)), closes [#8451](https://github.com/trycua/cua/issues/8451)
* **cua-driver:** reuse running packaged Windows app on launch_app ([#10203](https://github.com/trycua/cua/issues/10203)) ([c13729b](https://github.com/trycua/cua/commit/c13729b60e8dedc8d949d3f1c21db325fc164f37)), closes [#9430](https://github.com/trycua/cua/issues/9430)
* **cua-driver:** revert macOS foreground HID pixel wheel scroll ([#10217](https://github.com/trycua/cua/issues/10217)) ([#10230](https://github.com/trycua/cua/issues/10230)) ([05b9a72](https://github.com/trycua/cua/commit/05b9a72413797f25b7a11525e86375bba4276b0d))
* **cua-driver:** route macOS foreground window scroll through HID pixel wheel ([#10217](https://github.com/trycua/cua/issues/10217)) ([f15987f](https://github.com/trycua/cua/commit/f15987f5e014ac09f3daca794d42a09d1905b9ee)), closes [#9778](https://github.com/trycua/cua/issues/9778)
* **cua-driver:** scope macOS background scroll keystrokes to the target window ([#10106](https://github.com/trycua/cua/issues/10106)) ([3202208](https://github.com/trycua/cua/commit/3202208783c150640df50fe95021ac1a7a6508e9))
* **cua-driver:** set CREATE_NO_WINDOW for Windows private worker ([#10191](https://github.com/trycua/cua/issues/10191)) ([15d99e1](https://github.com/trycua/cua/commit/15d99e17c24ad96edd8db00cc7d53ed0aedca7ae)), closes [#8192](https://github.com/trycua/cua/issues/8192)
* **cua-driver:** skip X11 focus guard on Wayland element clicks and preserve dispatch deadline ([#10069](https://github.com/trycua/cua/issues/10069)) ([7848049](https://github.com/trycua/cua/commit/7848049eb09b3ae142dbf20c399b5724b82b93ad)), closes [#10004](https://github.com/trycua/cua/issues/10004)
* **cua-driver:** stabilize Linux X11 non-ASCII typing order and keymap remaps ([#10120](https://github.com/trycua/cua/issues/10120)) ([d0ab3e6](https://github.com/trycua/cua/commit/d0ab3e60d290bec4af220397250584b0a2b2e792)), closes [#8295](https://github.com/trycua/cua/issues/8295)
* **cua-driver:** support generic Wayland foreign-toplevel browser cardinality ([#10162](https://github.com/trycua/cua/issues/10162)) ([0a2bf41](https://github.com/trycua/cua/commit/0a2bf41aa677de01e2137e3bb9a2d89a44a72b7d)), closes [#6712](https://github.com/trycua/cua/issues/6712)
* **cua-driver:** support generic wlroots foreign-toplevel foreground transactions ([#10163](https://github.com/trycua/cua/issues/10163)) ([1827b93](https://github.com/trycua/cua/commit/1827b9377e6caa10b14eb13aa90ac6184e368aaa))
* **cua-driver:** support rotated outputs in Hyprland multi-monitor layouts ([#10089](https://github.com/trycua/cua/issues/10089)) ([2181eff](https://github.com/trycua/cua/commit/2181effe34254cd75172d6b63e2a0f0ec93e1c33)), closes [#8731](https://github.com/trycua/cua/issues/8731)
* **cua-driver:** verify Linux AT-SPI type_text via read-back ([#10124](https://github.com/trycua/cua/issues/10124)) ([d61d848](https://github.com/trycua/cua/commit/d61d848b3d639d01a8bd784ba300ac299d184f39)), closes [#8296](https://github.com/trycua/cua/issues/8296)
* **cua-driver:** wait for Linux X11 client focus readiness before keyboard input ([#10125](https://github.com/trycua/cua/issues/10125)) ([9194f1d](https://github.com/trycua/cua/commit/9194f1debef7d457767d73f98d2dcdc7e8e474b0)), closes [#8294](https://github.com/trycua/cua/issues/8294)
* **hyprland-plugin:** allow foreground keys when target owns pointer constraint ([#10074](https://github.com/trycua/cua/issues/10074)) ([58dd648](https://github.com/trycua/cua/commit/58dd648227854db2053b035e2f1b855470b2082e))
* **hyprland-plugin:** keep agent wl_seat bindings inert for XWayland ([#10079](https://github.com/trycua/cua/issues/10079)) ([ee78c6a](https://github.com/trycua/cua/commit/ee78c6a96968b7eca6c5803b396b6a12220df84f)), closes [#10071](https://github.com/trycua/cua/issues/10071)


### Performance Improvements

* **cua-driver:** downscale Windows frames from raw pixels with faster Lanczos3 ([#10101](https://github.com/trycua/cua/issues/10101)) ([a409ee0](https://github.com/trycua/cua/commit/a409ee06f0caffe33fde93357f8f9ec0b34c1c29)), closes [#9897](https://github.com/trycua/cua/issues/9897)

## [0.84.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.84.0...cua-driver-rs-v0.84.1) (2026-12-22)


### Bug Fixes

* **cua-driver:** a borrowed focus loan's idle clock runs only between its workers ([#10038](https://github.com/trycua/cua/issues/10038)) ([4398f93](https://github.com/trycua/cua/commit/4398f93f1f7ab3df8ce835f6cbba8ae7fdd85357))
* **cua-driver:** accept a focused sheet as the macOS background menu context ([#10064](https://github.com/trycua/cua/issues/10064)) ([ce1e229](https://github.com/trycua/cua/commit/ce1e229ee67c8584b58af169c38a1a36d3492ee0))
* **cua-driver:** allow trusted browser clicks on uncovered text refs ([#10059](https://github.com/trycua/cua/issues/10059)) ([89d5402](https://github.com/trycua/cua/commit/89d540243fbd1a14570a3a4a852f0e61144da6ee)), closes [#9926](https://github.com/trycua/cua/issues/9926)
* **cua-driver:** avoid a second cursor glide for element-targeted Windows typing ([#10017](https://github.com/trycua/cua/issues/10017)) ([58a8d91](https://github.com/trycua/cua/commit/58a8d91a2b92b28654ce35eebb153f0fbc7c1902))
* **cua-driver:** build the Hyprland plugin against Hyprland main's namespaced managers ([#9742](https://github.com/trycua/cua/issues/9742)) ([05238c9](https://github.com/trycua/cua/commit/05238c96a9c8297d6eec91348bee2d5fe311c767))
* **cua-driver:** bump zip to 9.0.5 and rustls to 0.23.46 ([#10040](https://github.com/trycua/cua/issues/10040)) ([cd169a6](https://github.com/trycua/cua/commit/cd169a617ffad41afc63a2649300333898c7ec43))
* **cua-driver:** crop on-display macOS window captures via display filter ([#10016](https://github.com/trycua/cua/issues/10016)) ([9d4298a](https://github.com/trycua/cua/commit/9d4298a19a9da53f5a7d7cd817b4ba6ed595e768))
* **cua-driver:** deliver Windows SendInput drag moves to WinUI 3 content ([#10028](https://github.com/trycua/cua/issues/10028)) ([6e47ea0](https://github.com/trycua/cua/commit/6e47ea0c458401d0a9d4e94ae75d66ce75a4f68e))
* **cua-driver:** do not retype a batched macOS send into a native field that showed no change ([#9675](https://github.com/trycua/cua/issues/9675)) ([2cdba34](https://github.com/trycua/cua/commit/2cdba3416bcb8e633354535da6e9e27b34acd5e5))
* **cua-driver:** filter non-finite macOS AX frames before output serialization ([#9657](https://github.com/trycua/cua/issues/9657)) ([1523ff6](https://github.com/trycua/cua/commit/1523ff60f4ef0bae40e5683d9a9fa6db573afd1c))
* **cua-driver:** follow a background Save shortcut when AppKit adds an ellipsis ([#10020](https://github.com/trycua/cua/issues/10020)) ([dedf65b](https://github.com/trycua/cua/commit/dedf65b81fa808dcaff03c1a5c72120e7fed91aa))
* **cua-driver:** harden browser_type password readback and timeout ([#10032](https://github.com/trycua/cua/issues/10032)) ([297323e](https://github.com/trycua/cua/commit/297323ee10b0ecd3a548b0871e248f7c9b20d3b1))
* **cua-driver:** index Linux AT-SPI editable text inputs without EditableText ([#10060](https://github.com/trycua/cua/issues/10060)) ([8e1b2ba](https://github.com/trycua/cua/commit/8e1b2ba7100e0630ea6abe26c66ff700008e7c17)), closes [#9951](https://github.com/trycua/cua/issues/9951)
* **cua-driver:** keep background scroll near the visible rows in long pages on macOS ([#10012](https://github.com/trycua/cua/issues/10012)) ([160bdd9](https://github.com/trycua/cua/commit/160bdd9df2c6d7c415e9e14df96c064d44ea0f80))
* **cua-driver:** keep macOS agent displays extended ([#10030](https://github.com/trycua/cua/issues/10030)) ([00661f4](https://github.com/trycua/cua/commit/00661f4118e1c44036cdcf4f1eabc7182f6844df))
* **cua-driver:** let macOS launch helper deliver reopen events to running apps ([#10062](https://github.com/trycua/cua/issues/10062)) ([1ab42cd](https://github.com/trycua/cua/commit/1ab42cd31904e57aa0eda6172fb34cf8d5fada01)), closes [#9936](https://github.com/trycua/cua/issues/9936)
* **cua-driver:** place elements of windows with client-side shadows on KWin ([#10046](https://github.com/trycua/cua/issues/10046)) ([7cdec6d](https://github.com/trycua/cua/commit/7cdec6dc63430cefd1cb65eaf74d1d40ed39f3f2))
* **cua-driver:** preserve Wayland IPC settings and report niri window listing failures ([#10029](https://github.com/trycua/cua/issues/10029)) ([d1de6c6](https://github.com/trycua/cua/commit/d1de6c64464a4d347676dab8f2336ba3af6f0594))
* **cua-driver:** press page-drawn web dropdowns in the background on macOS ([#10043](https://github.com/trycua/cua/issues/10043)) ([c9fa8b6](https://github.com/trycua/cua/commit/c9fa8b6bae1ad3775935422c70fc8d324d3797c1))
* **cua-driver:** reject unreachable Windows foreground clicks before moving the cursor ([#9249](https://github.com/trycua/cua/issues/9249)) ([b83135e](https://github.com/trycua/cua/commit/b83135e05a9f1d81dd3e39927762c84725a32457))
* **cua-driver:** report correct element positions for native Wayland windows on KWin ([#10011](https://github.com/trycua/cua/issues/10011)) ([7a75010](https://github.com/trycua/cua/commit/7a75010ebe1259e42d756402aa45979dc7ec7dab))
* **cua-driver:** size Chromium page elements for the display scale on KWin ([#10066](https://github.com/trycua/cua/issues/10066)) ([af5e100](https://github.com/trycua/cua/commit/af5e100f12b4b45aac11f1deffed48c4e022e9f6))
* **cua-driver:** skip the host frame wait for directly owned windows ([#10022](https://github.com/trycua/cua/issues/10022)) ([d4bc416](https://github.com/trycua/cua/commit/d4bc4162fed62b28e0c6f46e3a8006f46dcd7959))
* **cua-driver:** stop semantic DOM fallback reads at the first timeout ([#9690](https://github.com/trycua/cua/issues/9690)) ([d754d3b](https://github.com/trycua/cua/commit/d754d3b683aaa1e58b4a93cbe718f80e3ef67955))
* **cua-driver:** stop the macOS fast path refusing clicks on live windows ([#10053](https://github.com/trycua/cua/issues/10053)) ([2ecc4f2](https://github.com/trycua/cua/commit/2ecc4f2319ac6b1f649041215a74436b933a163a))
* **cua-driver:** stop Windows telemetry workers from holding caller stdio pipes open ([#10013](https://github.com/trycua/cua/issues/10013)) ([40772f9](https://github.com/trycua/cua/commit/40772f9a274c514b84ae02d77a0f75a328c09fc2))
* **cua-driver:** suppress focus steal on macOS background pixel AXPress clicks ([#10061](https://github.com/trycua/cua/issues/10061)) ([5803d82](https://github.com/trycua/cua/commit/5803d82825da9129097f9fd05f07409476f2a432)), closes [#9931](https://github.com/trycua/cua/issues/9931)
* **cua-driver:** the real-pointer hover on Linux no longer links libXtst ([#10021](https://github.com/trycua/cua/issues/10021)) ([1fd7f73](https://github.com/trycua/cua/commit/1fd7f730b9f49e54c4469c88a50a76c65dca1c31)), closes [#9554](https://github.com/trycua/cua/issues/9554)
* **cua-driver:** turn on web content accessibility for new Microsoft Teams on macOS ([#9633](https://github.com/trycua/cua/issues/9633)) ([ccf0cf4](https://github.com/trycua/cua/commit/ccf0cf484d055f84f8e3f7ec6adc4b652aeef5c1))
* **cua-driver:** use tokio::time::Instant for async locator poll deadlines ([#10024](https://github.com/trycua/cua/issues/10024)) ([b2826ab](https://github.com/trycua/cua/commit/b2826ab36f8dcada6201390743ac9654341b5ea5))
* **cua-driver:** verify Windows cursor placement before sending a window click ([#9791](https://github.com/trycua/cua/issues/9791)) ([f677ee4](https://github.com/trycua/cua/commit/f677ee4d3dfbf35c777bd1ba369cccb4832c6783))
* **cua-driver:** zero macOS event suppression, tag driver events and report Secure Event Input ([#10044](https://github.com/trycua/cua/issues/10044)) ([2f8955c](https://github.com/trycua/cua/commit/2f8955cf0205b36ab1463ff14bc2ef143e0ccae4))


### Performance Improvements

* **cua-driver:** avoid PowerShell startup for Windows browser command lines ([#9764](https://github.com/trycua/cua/issues/9764)) ([0a43a07](https://github.com/trycua/cua/commit/0a43a0760e877100468aff8ddbcb5afb1c67cafe))

## [0.84.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.83.0...cua-driver-rs-v0.84.0) (2026-12-22)


### Features

* **cua-driver:** refuse input to Linux polkit and credential prompts ([#9976](https://github.com/trycua/cua/issues/9976)) ([1ada076](https://github.com/trycua/cua/commit/1ada07647c8b9491f63e1d37642c2673e2322b05))


### Bug Fixes

* **cua-driver:** keep Windows COM MTA alive across worker exits and run mta_lifetime in CI ([#9999](https://github.com/trycua/cua/issues/9999)) ([bcb6477](https://github.com/trycua/cua/commit/bcb6477696102d0be2aeb4a24d42ad4c16511782))
* **cua-driver:** Linux background handback skips its wait when the action closed the window that held the focus ([#9973](https://github.com/trycua/cua/issues/9973)) ([1045ed1](https://github.com/trycua/cua/commit/1045ed1b0114161ee0403ab57f40957b3e44dcac))
* **cua-driver:** recognize BrowserOS neo on Linux ([#9980](https://github.com/trycua/cua/issues/9980)) ([ca6b331](https://github.com/trycua/cua/commit/ca6b331865723fe4f8dca8a4ce5d759eed7ab431))
* **cua-driver:** refuse background set_value on occluded Chromium windows unless occlusion is disabled ([#9853](https://github.com/trycua/cua/issues/9853)) ([bb3d477](https://github.com/trycua/cua/commit/bb3d477a0939ef8b7717724803efbfa1669a73be))
* **cua-driver:** rescale DPI-virtualized PrintWindow captures with bounded dims and RAII GDI guard ([#9998](https://github.com/trycua/cua/issues/9998)) ([efe3c71](https://github.com/trycua/cua/commit/efe3c71383018a5b65ad5cf8404d7f84d7a1d77c))
* **cua-driver:** resolve Windows frame mappings in the named pipe server's session ([#9965](https://github.com/trycua/cua/issues/9965)) ([babc48d](https://github.com/trycua/cua/commit/babc48d7c663de1a9c1bd162d082a71cc499b3ae)), closes [#9898](https://github.com/trycua/cua/issues/9898)
* **cua-driver:** set a background pop-up after a click in the same app on macOS ([#9824](https://github.com/trycua/cua/issues/9824)) ([f5667ce](https://github.com/trycua/cua/commit/f5667ce77dbf74b7567471fece9ffb0b716c3074))
* **cua-driver:** support filesystem socket values on Windows ([#9884](https://github.com/trycua/cua/issues/9884)) ([001a81e](https://github.com/trycua/cua/commit/001a81ea24e39dbd27d626e155c51908c84993ec))
* **cua-driver:** type into the sole editor of an unfocused Windows window ([#9972](https://github.com/trycua/cua/issues/9972)) ([978cf22](https://github.com/trycua/cua/commit/978cf22a90b31adf59727a1d3c7bdaf4e7d055f5))
* **cua-driver:** verify explorer.exe image path for Windows File Explorer handoff ([#9994](https://github.com/trycua/cua/issues/9994)) ([64d9481](https://github.com/trycua/cua/commit/64d9481617108c1e92dc662e33dd00884ec1636e))

## [0.83.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.82.1...cua-driver-rs-v0.83.0) (2026-12-21)


### Features

* **cua-driver:** install the optional KWin helper per user on SteamOS ([#9949](https://github.com/trycua/cua/issues/9949)) ([5c1a1de](https://github.com/trycua/cua/commit/5c1a1de834d22779e8e06b878f1c08ead34b3780))
* **cua-driver:** list and gate KWin popups, and scope KWin AT-SPI trees to one window ([#9934](https://github.com/trycua/cua/issues/9934)) ([accb8d1](https://github.com/trycua/cua/commit/accb8d101eca30c232014d9b3e8c5d2618ea1b85))


### Bug Fixes

* **cua-driver:** allow title-bar drags on the armed KWin window ([#9933](https://github.com/trycua/cua/issues/9933)) ([5a345cf](https://github.com/trycua/cua/commit/5a345cf220248d37fb42f7bde61f7061b68f23f0))
* **cua-driver:** auto-proxy bare mcp from Windows Session 0 to running daemon ([#9923](https://github.com/trycua/cua/issues/9923)) ([ceb5a4b](https://github.com/trycua/cua/commit/ceb5a4b348d4492c4856949e3ec9a75c909fafa5))
* **cua-driver:** ignore passive macOS auxiliary popups on AXWindowCreated ([#9963](https://github.com/trycua/cua/issues/9963)) ([20dc264](https://github.com/trycua/cua/commit/20dc2643587c1da5ca0954c3bbc66ba6cfc1f77a))
* **cua-driver:** keep keys away from a GTK 3 app running an element action ([#9960](https://github.com/trycua/cua/issues/9960)) ([529ac31](https://github.com/trycua/cua/commit/529ac31dec92ceb11d49ed9892d6bbdb9d6e1c29))
* **cua-driver:** keep live session browsers when the implicit transport session idles out ([#9924](https://github.com/trycua/cua/issues/9924)) ([adcbf99](https://github.com/trycua/cua/commit/adcbf9947851fed6cc2b0a8b07e2ec85e4eacf26))
* **cua-driver:** refuse modifier keys into a GTK 3 app running an element action ([#9954](https://github.com/trycua/cua/issues/9954)) ([41b24a8](https://github.com/trycua/cua/commit/41b24a81f3308c1553c3a20814c830f7352c4efc))
* **cua-driver:** restore X11 focus after background launch_app across all paths ([#9959](https://github.com/trycua/cua/issues/9959)) ([ae18543](https://github.com/trycua/cua/commit/ae185435b38225dd8054de31bce815ddce5649ae))
* **cua-driver:** scope Wayland actions across AT-SPI registrations and reject stale KWin captures ([#9955](https://github.com/trycua/cua/issues/9955)) ([7a86c2e](https://github.com/trycua/cua/commit/7a86c2eb3e61f28b6db190006698540e537c4be3))
* **cua-driver:** skip click-through overlays when checking for macOS popups ([#9964](https://github.com/trycua/cua/issues/9964)) ([06c5d31](https://github.com/trycua/cua/commit/06c5d31a76b9f385a88f6fc60580767489436ae8))


### Performance Improvements

* **cua-driver:** skip discarded background input probes on macOS ([#9952](https://github.com/trycua/cua/issues/9952)) ([d96a321](https://github.com/trycua/cua/commit/d96a321d77f7948b0f1b602e1759a242ca050ea7))

## [0.82.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.82.0...cua-driver-rs-v0.82.1) (2026-12-21)


### Bug Fixes

* **cua-driver:** match the macOS Chromium consent sheet in any language ([#9909](https://github.com/trycua/cua/issues/9909)) ([472ceb6](https://github.com/trycua/cua/commit/472ceb69296065600488a8af78abf2636297419a))

## [0.82.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.81.2...cua-driver-rs-v0.82.0) (2026-12-21)


### ⚠ BREAKING CHANGES

* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903))

### Features

* **cua-driver:** attach to an approved existing Dia profile on macOS ([#8955](https://github.com/trycua/cua/issues/8955)) ([a7847fb](https://github.com/trycua/cua/commit/a7847fb4214f81a7b5645e74106cb0c2abe60579))
* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903)) ([cac33bb](https://github.com/trycua/cua/commit/cac33bb5539dcc09d25b077e517ff92372b89ab2))


### Bug Fixes

* **cua-driver:** guard GTK dialogs and deliver background drags on Xvfb ([#9902](https://github.com/trycua/cua/issues/9902)) ([5483df2](https://github.com/trycua/cua/commit/5483df23c857b504692ead8a023b436c9495803c))

## [0.81.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.81.1...cua-driver-rs-v0.81.2) (2026-12-20)


### Performance Improvements

* **cua-driver:** compact live receipts, trim tool prose, and guard batched X11 clicks ([#9890](https://github.com/trycua/cua/issues/9890)) ([1f091ef](https://github.com/trycua/cua/commit/1f091efd1d77708cdcd5af3f1bd338a4728761e4))

## [0.81.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.81.0...cua-driver-rs-v0.81.1) (2026-12-20)


### Bug Fixes

* **cua-driver:** allow Windows background double-click followup when WS_EX_NOACTIVATE keeps prior foreground ([#9883](https://github.com/trycua/cua/issues/9883)) ([fb41144](https://github.com/trycua/cua/commit/fb411446b189ff3e188f78892c146903069080d5))
* **cua-driver:** report a hosted Windows Store app's own pid from launch_app ([#9885](https://github.com/trycua/cua/issues/9885)) ([11679d2](https://github.com/trycua/cua/commit/11679d283afe61d12e902556f7594cf56a48b0da)), closes [#9427](https://github.com/trycua/cua/issues/9427)

## [0.81.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.80.1...cua-driver-rs-v0.81.0) (2026-12-20)


### Features

* **cua-driver:** ship slim single-arch CLI archives and split macOS SDK packages ([#9876](https://github.com/trycua/cua/issues/9876)) ([2d781c4](https://github.com/trycua/cua/commit/2d781c4b1d0f4d299a85b50c54242ae90517a2e4))


### Bug Fixes

* **cua-driver:** finish Windows background double-click after target self-activation ([#9867](https://github.com/trycua/cua/issues/9867)) ([5ff4814](https://github.com/trycua/cua/commit/5ff481475cb422eebbf53fe3c54c6582db478a39))

## [0.80.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.80.0...cua-driver-rs-v0.80.1) (2026-12-20)


### Bug Fixes

* **cua-driver:** a macOS desktop click waits for the warped cursor to read at the target, not a fixed 40 ms ([#9696](https://github.com/trycua/cua/issues/9696)) ([f8795a6](https://github.com/trycua/cua/commit/f8795a65eb39343f0ee6b3daadf0ee10883ae985))

## [0.80.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.79.3...cua-driver-rs-v0.80.0) (2026-12-20)


### Features

* **cua-driver:** unify event-driven DesktopState core and cross-OS focus leases ([#9838](https://github.com/trycua/cua/issues/9838)) ([d69e55f](https://github.com/trycua/cua/commit/d69e55fa5e059785edeaf2d5fbad2c88a0dcd551))

## [0.79.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.79.2...cua-driver-rs-v0.79.3) (2026-12-20)


### Bug Fixes

* **cua-driver:** activate Chromium radios and scroll page controls by element on Linux ([#9850](https://github.com/trycua/cua/issues/9850)) ([c099751](https://github.com/trycua/cua/commit/c09975187f107d689d60f28a45f023bca5736edd))

## [0.79.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.79.1...cua-driver-rs-v0.79.2) (2026-12-20)


### Bug Fixes

* **cua-driver:** project degraded Win32 dialog controls and read Edit values ([#9849](https://github.com/trycua/cua/issues/9849)) ([2d6f895](https://github.com/trycua/cua/commit/2d6f8959b9f5500d452c023c265fcbbc4c766a78))

## [0.79.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.79.0...cua-driver-rs-v0.79.1) (2026-12-20)


### Bug Fixes

* **platform-linux:** corroborate residual overlay pixels against earlier backdrops ([#9839](https://github.com/trycua/cua/issues/9839)) ([62cbf17](https://github.com/trycua/cua/commit/62cbf174d7d79b8fce8c684a7a80cadbe3a3b2fb))

## [0.79.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.78.1...cua-driver-rs-v0.79.0) (2026-12-19)


### Features

* **cua-driver:** unify local daemon transport with two-lane control stream and shared-memory frame ring ([#9829](https://github.com/trycua/cua/issues/9829)) ([00a34d0](https://github.com/trycua/cua/commit/00a34d0baf6a56c460b29d846f3fdcb7a6a5f2c5))

## [0.78.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.78.0...cua-driver-rs-v0.78.1) (2026-12-19)


### Bug Fixes

* **cua-driver:** fall back to GetRole when GetRoleName is unavailable ([#9803](https://github.com/trycua/cua/issues/9803)) ([3136fce](https://github.com/trycua/cua/commit/3136fce66b406ef71c8ec413abec2c6dd7426c64))

## [0.78.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.77.2...cua-driver-rs-v0.78.0) (2026-12-19)


### Features

* **cua-driver:** add native Umbriel Wayland IPC backend ([#9797](https://github.com/trycua/cua/issues/9797)) ([bda3263](https://github.com/trycua/cua/commit/bda32634a9df85edbc999293346068c464d41eab))

## [0.77.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.77.1...cua-driver-rs-v0.77.2) (2026-12-19)


### Bug Fixes

* **cua-driver:** let the display sleep after an MCP client connects or disconnects ([#9783](https://github.com/trycua/cua/issues/9783)) ([eb75eac](https://github.com/trycua/cua/commit/eb75eac9c3e21ed17f6fd1c0fe46e308a9fe24d3))
* **cua-driver:** report the rendered Windows cursor position after clicks ([#9793](https://github.com/trycua/cua/issues/9793)) ([2eff566](https://github.com/trycua/cua/commit/2eff566f1ead6d58931e24b78fa8125be1902391))

## [0.77.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.77.0...cua-driver-rs-v0.77.1) (2026-12-19)


### Bug Fixes

* **cua-driver:** stop background actions from closing macOS Electron apps ([#9792](https://github.com/trycua/cua/issues/9792)) ([2ccb46b](https://github.com/trycua/cua/commit/2ccb46b4acd91ca42ed809191d7228e456fa2819))


### Performance Improvements

* **cua-driver:** unify post-action observation across batches and live sessions, and add real-time agent docs ([#9785](https://github.com/trycua/cua/issues/9785)) ([6c50fff](https://github.com/trycua/cua/commit/6c50ffff18552610b693ec8f59d7173642fa7ab8))

## [0.77.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.76.8...cua-driver-rs-v0.77.0) (2026-12-18)


### Features

* **cua-driver:** pack desktop MCP with live window control across OSes ([#9647](https://github.com/trycua/cua/issues/9647)) ([c01fad7](https://github.com/trycua/cua/commit/c01fad777bb934856b3d6598b839a51da4395101))


### Performance Improvements

* **cua-driver:** make cursor motion non-blocking and adapt to interaction cadence ([#9746](https://github.com/trycua/cua/issues/9746)) ([099f41e](https://github.com/trycua/cua/commit/099f41ec251b9751ffad9eb1cc2ffab94501e5fb))

## [0.76.8](https://github.com/trycua/cua/compare/cua-driver-rs-v0.76.7...cua-driver-rs-v0.76.8) (2026-12-18)


### Bug Fixes

* **cua-driver:** close an app's first-run window instead of refusing keys for its other windows ([#9732](https://github.com/trycua/cua/issues/9732)) ([2f2105f](https://github.com/trycua/cua/commit/2f2105f1a7be1474a1ae682d04b987cf30290f57))

## [0.76.7](https://github.com/trycua/cua/compare/cua-driver-rs-v0.76.6...cua-driver-rs-v0.76.7) (2026-12-17)


### Bug Fixes

* **cua-driver:** apply batch pacing and a ceiling to the Windows cursor glide wait ([#9699](https://github.com/trycua/cua/issues/9699)) ([6ea2567](https://github.com/trycua/cua/commit/6ea2567dd346cce16d780e16a356cfdd543bf511))
* **cua-driver:** wake the Linux launch_app window wait on a client-list change ([#9692](https://github.com/trycua/cua/issues/9692)) ([ee2f897](https://github.com/trycua/cua/commit/ee2f897c5e1327d85219334321e18bff088e8fdc))

## [0.76.6](https://github.com/trycua/cua/compare/cua-driver-rs-v0.76.5...cua-driver-rs-v0.76.6) (2026-12-16)


### Performance Improvements

* **cua-driver:** remember each process's list_apps identity for manifest checks ([#9689](https://github.com/trycua/cua/issues/9689)) ([eb26c5c](https://github.com/trycua/cua/commit/eb26c5c8cb7ccb180d0fca2753669b62c95777a0))

## [0.76.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.76.4...cua-driver-rs-v0.76.5) (2026-12-16)


### Bug Fixes

* **cua-driver:** name both modes in get_browser_state argument errors ([#9652](https://github.com/trycua/cua/issues/9652)) ([02b37e9](https://github.com/trycua/cua/commit/02b37e98e2b91f7bcfc10554887e27cc96c6095f))
* **cua-driver:** retry the Computer History writer lease briefly while a spawned child holds the lock ([#9674](https://github.com/trycua/cua/issues/9674)) ([b821a2e](https://github.com/trycua/cua/commit/b821a2e0b55fb5a5861f2363bf44610711c06294))
* **cua-driver:** say when an update leaves the running copy unchanged ([#9679](https://github.com/trycua/cua/issues/9679)) ([0f5d71e](https://github.com/trycua/cua/commit/0f5d71e6e478c075e0bd948e935d28091fba168e))

## [0.76.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.76.3...cua-driver-rs-v0.76.4) (2026-12-15)


### Bug Fixes

* **cua-driver:** retry a missed lookup sooner before the fixed poll cadence ([#9649](https://github.com/trycua/cua/issues/9649)) ([f13e2ce](https://github.com/trycua/cua/commit/f13e2ceb93fee7db7e36971f7eaac1137d8e29bb)), closes [#9646](https://github.com/trycua/cua/issues/9646)

## [0.76.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.76.2...cua-driver-rs-v0.76.3) (2026-12-15)


### Bug Fixes

* **cua-driver:** send keys for an Open panel's fields to the process that draws it ([#9607](https://github.com/trycua/cua/issues/9607)) ([9362c94](https://github.com/trycua/cua/commit/9362c941432dd921ff8999d3e2ae4cc2a15c5b06))

## [0.76.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.76.1...cua-driver-rs-v0.76.2) (2026-12-14)


### Bug Fixes

* **cua-driver:** send keys for an Open or Save sheet to the service that draws it ([#9631](https://github.com/trycua/cua/issues/9631)) ([659d68a](https://github.com/trycua/cua/commit/659d68a99da4788c714a5e532cc0f2b91fa03f2f))

## [0.76.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.76.0...cua-driver-rs-v0.76.1) (2026-12-14)


### Bug Fixes

* **cua-driver:** launch_app starts apps from an SDK host that is not the cua-driver executable ([#9623](https://github.com/trycua/cua/issues/9623)) ([305f977](https://github.com/trycua/cua/commit/305f97741bd91ecf21deb7b3a9986710bf42c5f4)), closes [#9614](https://github.com/trycua/cua/issues/9614)
* **cua-driver:** set IsEnabled on Linux even when the status has no ScreenReaderEnabled property ([#9624](https://github.com/trycua/cua/issues/9624)) ([bac0d71](https://github.com/trycua/cua/commit/bac0d71efae44f92a06211c9e1b9dc19f9d7df6c)), closes [#9617](https://github.com/trycua/cua/issues/9617)
* **cua-driver:** the KWin harness passes keep-groups only to Podman ([#9626](https://github.com/trycua/cua/issues/9626)) ([7f0bde4](https://github.com/trycua/cua/commit/7f0bde49b3bcacd9a46021dce5c9975e2c443f84)), closes [#9555](https://github.com/trycua/cua/issues/9555)

## [0.76.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.75.4...cua-driver-rs-v0.76.0) (2026-12-14)


### Features

* **cua-driver:** persist the default get_window_state walk timeout ([#9450](https://github.com/trycua/cua/issues/9450)) ([52d0fe5](https://github.com/trycua/cua/commit/52d0fe52d496a80fa77b2936ec0e89ff8672a1cc))
* **cua-driver:** report automation_id on get_window_state elements and observations ([#9021](https://github.com/trycua/cua/issues/9021)) ([930545e](https://github.com/trycua/cua/commit/930545e3bf69e8d55ad78dc9a3544370b6b018d9))
* **cua-driver:** support Helium profile attachment on Linux and macOS ([#8901](https://github.com/trycua/cua/issues/8901)) ([271e003](https://github.com/trycua/cua/commit/271e0038ea09fa4d68dc0ee7c55c447f22265d7d))


### Bug Fixes

* **cua-driver/linux:** don't read a password field's mask back as its value ([#9543](https://github.com/trycua/cua/issues/9543)) ([1770fa3](https://github.com/trycua/cua/commit/1770fa33aab1e01076de8ec4d2a5f889d87406a5))
* **cua-driver:** a background Save whose scripted save reached the app but did not confirm is indeterminate, not refused ([#8666](https://github.com/trycua/cua/issues/8666)) ([7517a6a](https://github.com/trycua/cua/commit/7517a6a16d992c6e9708e6a0cc0edcebed88e54d))
* **cua-driver:** accept trusted local certificates and authorize new signing keys ([#9465](https://github.com/trycua/cua/issues/9465)) ([d44f355](https://github.com/trycua/cua/commit/d44f3550701f4dc04322dcee43ba3e53089396fc))
* **cua-driver:** add the required cache hints to modern skills/get results ([#9579](https://github.com/trycua/cua/issues/9579)) ([11538cd](https://github.com/trycua/cua/commit/11538cd4cc19902feae4697277502d9ee3b4d9a3))
* **cua-driver:** avoid duplicate Windows text after UIA write errors ([#9516](https://github.com/trycua/cua/issues/9516)) ([90a2d40](https://github.com/trycua/cua/commit/90a2d40cab37ef964dab7d182ac42209a97f0738))
* **cua-driver:** avoid replaying normalized macOS type_text replacements ([#9523](https://github.com/trycua/cua/issues/9523)) ([7185ced](https://github.com/trycua/cua/commit/7185cedca0cdbc228fe7282151ca9f434c9c0420))
* **cua-driver:** avoid reporting a locked PC during Windows UAC prompts ([#9459](https://github.com/trycua/cua/issues/9459)) ([111e0a4](https://github.com/trycua/cua/commit/111e0a4b70b2d4e511254357ae4083b8a768dc95))
* **cua-driver:** bound the background element click's UIA pattern calls on Windows ([#9434](https://github.com/trycua/cua/issues/9434)) ([1019d3f](https://github.com/trycua/cua/commit/1019d3f999ca3506cef11ef0961c35c62375032d))
* **cua-driver:** clarify that call never starts a missing daemon ([#9460](https://github.com/trycua/cua/issues/9460)) ([e3ef1fb](https://github.com/trycua/cua/commit/e3ef1fb338992698b2275ad57a5e7f1b9f13129d))
* **cua-driver:** clarify Windows per-user autostart elevation ([#9457](https://github.com/trycua/cua/issues/9457)) ([8631cb9](https://github.com/trycua/cua/commit/8631cb90b5bfe114b8d170f7f85dd74596723e4f))
* **cua-driver:** clean up the TextEdit self-test across locales ([#9521](https://github.com/trycua/cua/issues/9521)) ([a5b1db0](https://github.com/trycua/cua/commit/a5b1db01cb84568ce6b347892f58f4cc16ce9cbe))
* **cua-driver:** close the macOS permission guide on Not Now ([#9405](https://github.com/trycua/cua/issues/9405)) ([335e4e6](https://github.com/trycua/cua/commit/335e4e6be45bcabeab6109b8e4e342973f2828dc))
* **cua-driver:** compare semantic_v2 layout bounds in CSS pixels ([#9585](https://github.com/trycua/cua/issues/9585)) ([e5f9259](https://github.com/trycua/cua/commit/e5f92592959f5fe9e987cc0eed3c9cfb82c31d8c))
* **cua-driver:** confirm the Windows debugging prompt closes after Allow ([#9468](https://github.com/trycua/cua/issues/9468)) ([8b5ed63](https://github.com/trycua/cua/commit/8b5ed6392ee5dcd4f34d3584286eb4719ff154d4))
* **cua-driver:** deliver background right clicks to macOS Java AWT windows ([#9485](https://github.com/trycua/cua/issues/9485)) ([187abd0](https://github.com/trycua/cua/commit/187abd0fc2b649174a58aba1792d128fc4d619df))
* **cua-driver:** deliver macOS background clicks to Java AWT without the Chromium primer ([#9480](https://github.com/trycua/cua/issues/9480)) ([16a22f8](https://github.com/trycua/cua/commit/16a22f85dc48cd92d81c7c3b0c157bba938e422d))
* **cua-driver:** derive DOM scan exhaustion from the visited node count ([#9580](https://github.com/trycua/cua/issues/9580)) ([6a1ec8a](https://github.com/trycua/cua/commit/6a1ec8a86893da1d6d0916dcac2312d9175a7576))
* **cua-driver:** derive the recorder's retry count from its retry reasons ([#9569](https://github.com/trycua/cua/issues/9569)) ([67ee5fd](https://github.com/trycua/cua/commit/67ee5fd6f80e3226b64aa0fd7b8d49e2596cfee4))
* **cua-driver:** derive the semantic snapshot's selected count from its page ([#9581](https://github.com/trycua/cua/issues/9581)) ([49a002e](https://github.com/trycua/cua/commit/49a002e493f6b49a5e4e69f22e2a633442c91d8f))
* **cua-driver:** describe diagnose's report per platform in its help ([#9356](https://github.com/trycua/cua/issues/9356)) ([75fb541](https://github.com/trycua/cua/commit/75fb5410dd5b9264bf5fcedd66d75ad2ab806d66)), closes [#7768](https://github.com/trycua/cua/issues/7768)
* **cua-driver:** dismiss the macOS permission guide from the close button ([#9562](https://github.com/trycua/cua/issues/9562)) ([fb0a34d](https://github.com/trycua/cua/commit/fb0a34dba03be576363c2c94c08c272e3876343e))
* **cua-driver:** don't report a macOS press as failed when it opened a modal sheet ([#9582](https://github.com/trycua/cua/issues/9582)) ([ba1c17d](https://github.com/trycua/cua/commit/ba1c17de1e1798ced29c6efa0b3ece14e86ebbde))
* **cua-driver:** exclude the Windows cursor overlay from full-screen detection ([#9509](https://github.com/trycua/cua/issues/9509)) ([038143f](https://github.com/trycua/cua/commit/038143fb22025186d2c14a57c6571b1c99c15d10))
* **cua-driver:** flag a Windows get_window_state screen-region copy with screenshot_composited ([#9101](https://github.com/trycua/cua/issues/9101)) ([87631df](https://github.com/trycua/cua/commit/87631dff543b5acae0d478da420c37d8100e4117))
* **cua-driver:** give not-ready launch_app results a list_windows recovery step ([#9589](https://github.com/trycua/cua/issues/9589)) ([f236a81](https://github.com/trycua/cua/commit/f236a81cff4d9f78240e7a68aabf663902a218d4))
* **cua-driver:** give session inventories and telemetry one metadata spelling ([#9549](https://github.com/trycua/cua/issues/9549)) ([8d69a88](https://github.com/trycua/cua/commit/8d69a88927a306644d33bd290c0d051ca274b2e2))
* **cua-driver:** give standard-mode kill_app refusals a working recovery route ([#9574](https://github.com/trycua/cua/issues/9574)) ([7c9ae18](https://github.com/trycua/cua/commit/7c9ae18c674177c8b7e3f7ce05611d6a39520c68))
* **cua-driver:** hold one ext-image-copy frame outcome in the Wayland reader ([#9547](https://github.com/trycua/cua/issues/9547)) ([fae3758](https://github.com/trycua/cua/commit/fae3758d8c40d77a8f0e841a08cb18b33b014dba))
* **cua-driver:** include missing third-party notices in release archives ([#9529](https://github.com/trycua/cua/issues/9529)) ([f3f59af](https://github.com/trycua/cua/commit/f3f59afd140f6e4fd9731050055c9f964176863c))
* **cua-driver:** include tab IDs in get_browser_state bind text ([#9490](https://github.com/trycua/cua/issues/9490)) ([7744ce1](https://github.com/trycua/cua/commit/7744ce1ccb45326c7f7a70b7a327e65029f6cbac))
* **cua-driver:** keep macOS web hotkey focus in native window pixels ([#9531](https://github.com/trycua/cua/issues/9531)) ([0a3e0ce](https://github.com/trycua/cua/commit/0a3e0ced56500fd1d5ee0c0c21f975974eb41dbb))
* **cua-driver:** keep refreshed display-awake assertions held ([#8586](https://github.com/trycua/cua/issues/8586)) ([0e7f2f3](https://github.com/trycua/cua/commit/0e7f2f38edd69671455d572a57f0ae181b8bc171))
* **cua-driver:** keep the caret when typing into a macOS canvas with only window controls ([#9471](https://github.com/trycua/cua/issues/9471)) ([6cbc6fc](https://github.com/trycua/cua/commit/6cbc6fc3f235d57a46d7e1ab55bb7f4cfdc777ff))
* **cua-driver:** mark cloaked and zero-area windows off-screen on Windows ([#9444](https://github.com/trycua/cua/issues/9444)) ([bf0862c](https://github.com/trycua/cua/commit/bf0862cbeba01ed2927540ce8151a67de8117288))
* **cua-driver:** match a browser window by its elided tab title ([#9611](https://github.com/trycua/cua/issues/9611)) ([5f30d0c](https://github.com/trycua/cua/commit/5f30d0c832b17030a458a8517125e6a00de33ed6))
* **cua-driver:** move Stage Manager strip windows with set_window_frame ([#9445](https://github.com/trycua/cua/issues/9445)) ([809780c](https://github.com/trycua/cua/commit/809780c2b584dc4cbb4fff284110de2b490f86f3))
* **cua-driver:** name the host app when macOS denies Automation ([#9517](https://github.com/trycua/cua/issues/9517)) ([2135ee4](https://github.com/trycua/cua/commit/2135ee402774a4501ca2b3316a94173ffa19cdd6))
* **cua-driver:** name the terminal emulator in a type_text sent under the screen lock ([#9563](https://github.com/trycua/cua/issues/9563)) ([548ee75](https://github.com/trycua/cua/commit/548ee753a6ddabcb9bcd2e99a6ab73e7383dd123))
* **cua-driver:** note the KWin helper must match the running KWin process ([#9594](https://github.com/trycua/cua/issues/9594)) ([d85b929](https://github.com/trycua/cua/commit/d85b929014e605fa8b038b9d57949f1ecbfb3d60))
* **cua-driver:** point capture and screenshot refusals at the session label ([#9007](https://github.com/trycua/cua/issues/9007)) ([2b8abbe](https://github.com/trycua/cua/commit/2b8abbe5774121385724c5d6258a31118e4a2474))
* **cua-driver:** post a pointer move before macOS foreground clicks ([#9559](https://github.com/trycua/cua/issues/9559)) ([fb30fb8](https://github.com/trycua/cua/commit/fb30fb87eca9500013dbd8977be120a42f30f008))
* **cua-driver:** post element-addressed background text to the control's own HWND ([#8995](https://github.com/trycua/cua/issues/8995)) ([94b4501](https://github.com/trycua/cua/commit/94b4501426e99891c88f3f019b5231364bbfbbf8)), closes [#6104](https://github.com/trycua/cua/issues/6104)
* **cua-driver:** preserve macOS LaunchAgent settings across updates ([#9470](https://github.com/trycua/cua/issues/9470)) ([9772ca5](https://github.com/trycua/cua/commit/9772ca59e30673813386aeea6f8ed5568f02d90e))
* **cua-driver:** preserve Windows launch_app argument boundaries ([#9537](https://github.com/trycua/cua/issues/9537)) ([2518b99](https://github.com/trycua/cua/commit/2518b9956d736d3cf2c1fcb869d6841e35220413))
* **cua-driver:** read browser_type input back to set its effect ([#9605](https://github.com/trycua/cua/issues/9605)) ([d0266c3](https://github.com/trycua/cua/commit/d0266c33ba1cae746a7d06ffed39adaa8f284900))
* **cua-driver:** reconnect the stdio MCP proxy after daemon restarts ([#9472](https://github.com/trycua/cua/issues/9472)) ([2b59304](https://github.com/trycua/cua/commit/2b59304afb5c2b744b8c55ed31c1c154699b1f28))
* **cua-driver:** record a dispatch-click capture as one pending, captured or failed outcome ([#9568](https://github.com/trycua/cua/issues/9568)) ([38f3b05](https://github.com/trycua/cua/commit/38f3b05d693e6bbce39fe38ee5795965a82c29bf))
* **cua-driver:** refuse a non-string element_token instead of acting untargeted ([#9556](https://github.com/trycua/cua/issues/9556)) ([6cc942e](https://github.com/trycua/cua/commit/6cc942e8efb0df9a4da96ba4395cb62f5e95af8a))
* **cua-driver:** refuse background keys to unresponsive Windows targets ([#9522](https://github.com/trycua/cua/issues/9522)) ([3bdb287](https://github.com/trycua/cua/commit/3bdb2870f273368ac9b889d4220ffd5d7e05ce77))
* **cua-driver:** refuse disabled macOS menu shortcuts in background apps ([#9449](https://github.com/trycua/cua/issues/9449)) ([13d7cd2](https://github.com/trycua/cua/commit/13d7cd259e6ef3bfb04ad83bb4ba2629f4859466))
* **cua-driver:** replace text in email and number inputs ([#9593](https://github.com/trycua/cua/issues/9593)) ([35a52b1](https://github.com/trycua/cua/commit/35a52b1cc816f6b4f227ada223587ea7f91a4c53))
* **cua-driver:** report a text field's placeholder apart from its value ([#8996](https://github.com/trycua/cua/issues/8996)) ([6a03a2d](https://github.com/trycua/cua/commit/6a03a2d2e15e66ab8b19c5c515b13332766ca070))
* **cua-driver:** report stale macOS window PIDs and refresh exited targets ([#9484](https://github.com/trycua/cua/issues/9484)) ([60db2ea](https://github.com/trycua/cua/commit/60db2ea4b4a4db4611f10bb6427e987233a26bb7))
* **cua-driver:** report the AXWebArea document URL on macOS elements ([#9603](https://github.com/trycua/cua/issues/9603)) ([7c94e49](https://github.com/trycua/cua/commit/7c94e49274ab58c4187572f0d526bb66b127f29d))
* **cua-driver:** report the native Wayland backend in doctor ([#9557](https://github.com/trycua/cua/issues/9557)) ([37ec3d4](https://github.com/trycua/cua/commit/37ec3d44bcd3424c2980c311f4f02b2f63af9143))
* **cua-driver:** report unanswered Linux menu actions as timeouts ([#9464](https://github.com/trycua/cua/issues/9464)) ([ad2a9b7](https://github.com/trycua/cua/commit/ad2a9b73bb07b506a689bb765dbad50e97b76ab1))
* **cua-driver:** report unconfirmed Finder renames as indeterminate ([#9524](https://github.com/trycua/cua/issues/9524)) ([38cf213](https://github.com/trycua/cua/commit/38cf2139161407177524ec0daab0a7e101542e87))
* **cua-driver:** report Windows and Linux permissions in status JSON ([#9494](https://github.com/trycua/cua/issues/9494)) ([0cfd71a](https://github.com/trycua/cua/commit/0cfd71acfea0b0e2aae7aefbe5859397a0ce8cfa))
* **cua-driver:** resolve /usr/sbin/lsof directly on macOS ([#8676](https://github.com/trycua/cua/issues/8676)) ([cd18f6a](https://github.com/trycua/cua/commit/cd18f6afdc76f931b2a3caf264ffd176186adf71))
* **cua-driver:** resolve AX windows the same way for snapshots and input ([#9498](https://github.com/trycua/cua/issues/9498)) ([1c7c508](https://github.com/trycua/cua/commit/1c7c508301d2de271cae7664469c1db03ccac143))
* **cua-driver:** restore parked macOS windows when agent displays close ([#9515](https://github.com/trycua/cua/issues/9515)) ([d653ece](https://github.com/trycua/cua/commit/d653ece4b4c7183967b751119abfd923858b3b19))
* **cua-driver:** route macOS background press_key Command chords to menu equivalents ([#9539](https://github.com/trycua/cua/issues/9539)) ([c460d92](https://github.com/trycua/cua/commit/c460d9286af8864575cf55b5df5dda6b5a3a1def))
* **cua-driver:** route macOS Go to Folder text and retain enclosing sheet IDs ([#9505](https://github.com/trycua/cua/issues/9505)) ([6e08743](https://github.com/trycua/cua/commit/6e08743da792c869ba54fb3394bfcdf1dc6dbea2))
* **cua-driver:** scope Windows pointer focus restoration to the target window ([#9479](https://github.com/trycua/cua/issues/9479)) ([ad6e75f](https://github.com/trycua/cua/commit/ad6e75fc9fb2f69517f89455d23a7db15af8eea9))
* **cua-driver:** scope Windows UIA fallback to the requested window ([#9534](https://github.com/trycua/cua/issues/9534)) ([cdf7774](https://github.com/trycua/cua/commit/cdf77740f13ef9df1a910d509d1500b29dd2c95e))
* **cua-driver:** scroll background Chrome-family windows on macOS ([#9492](https://github.com/trycua/cua/issues/9492)) ([d2b99d9](https://github.com/trycua/cua/commit/d2b99d9c8675c4c0675ed03df631cba729b263f8))
* **cua-driver:** select a Windows list, tree or tab item before invoking it on click ([#9435](https://github.com/trycua/cua/issues/9435)) ([4a0f7b2](https://github.com/trycua/cua/commit/4a0f7b23a766972829219a552c6ce292e5dfaf3b))
* **cua-driver:** stop blaming a changed window when a browser binding is gone ([#9573](https://github.com/trycua/cua/issues/9573)) ([c5fbbf0](https://github.com/trycua/cua/commit/c5fbbf0fea64a9a02d494472628e1c0a37bb1b66))
* **cua-driver:** stop browser click readback when the page changes ([#9467](https://github.com/trycua/cua/issues/9467)) ([9076b1a](https://github.com/trycua/cua/commit/9076b1a911c3178d0c290615971a7761134829f1))

## [0.75.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.75.3...cua-driver-rs-v0.75.4) (2026-12-11)


### Bug Fixes

* **cua-driver:** type_text types into a background Chrome as real key codes ([#9420](https://github.com/trycua/cua/issues/9420)) ([cbbea26](https://github.com/trycua/cua/commit/cbbea2640c39a22e45a6ecf6b732f9fb48b0b735))

## [0.75.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.75.2...cua-driver-rs-v0.75.3) (2026-12-11)


### Bug Fixes

* **cua-driver:** correct stale 20-hour cache duration in --help ([#9423](https://github.com/trycua/cua/issues/9423)) ([a416169](https://github.com/trycua/cua/commit/a4161698baafc3ed2adc965d2304e66f8a482aa8))
* **cua-driver:** honor a run_steps step's typed window target ([#9425](https://github.com/trycua/cua/issues/9425)) ([81843c4](https://github.com/trycua/cua/commit/81843c46451edc200d0b4d8e1f846273fc59c330))

## [0.75.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.75.1...cua-driver-rs-v0.75.2) (2026-12-11)


### Bug Fixes

* **cua-driver:** reject invalid legacy screenshot dimensions ([#9411](https://github.com/trycua/cua/issues/9411)) ([9eca2fc](https://github.com/trycua/cua/commit/9eca2fccf89f129d9c016319a10e401eedefa2eb))

## [0.75.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.75.0...cua-driver-rs-v0.75.1) (2026-12-10)


### Bug Fixes

* **cua-driver:** correlate Sway windows with their AT-SPI top-level ([#9407](https://github.com/trycua/cua/issues/9407)) ([8ebb091](https://github.com/trycua/cua/commit/8ebb0917008fc8a857d65aab31d6368b13aa49f8))

## [0.75.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.74.10...cua-driver-rs-v0.75.0) (2026-12-10)


### Features

* **cua-driver:** dock the macOS permission guide under System Settings ([#9393](https://github.com/trycua/cua/issues/9393)) ([de250c5](https://github.com/trycua/cua/commit/de250c5a246ef3f92d1971db31a0ad25bdbd66e1))


### Bug Fixes

* **cua-driver:** report session owner conflicts on start_session ([#9400](https://github.com/trycua/cua/issues/9400)) ([cc2a28d](https://github.com/trycua/cua/commit/cc2a28d096bf4ab8cb3f187dc5d56ddfc9de2e80))

## [0.74.10](https://github.com/trycua/cua/compare/cua-driver-rs-v0.74.9...cua-driver-rs-v0.74.10) (2026-12-10)


### Bug Fixes

* **cua-driver:** deliver desktop input on the empty cua-compositor desktop ([#9381](https://github.com/trycua/cua/issues/9381)) ([ce4afa6](https://github.com/trycua/cua/commit/ce4afa6b90ff7a9360ff28aaa98f4367232c7ca9))
* **cua-driver:** do not count an unapplied AX insert as typed when the field already holds the text ([#9380](https://github.com/trycua/cua/issues/9380)) ([80ad95f](https://github.com/trycua/cua/commit/80ad95ff29567a2669006f2e8ac374b70ea2514d))

## [0.74.9](https://github.com/trycua/cua/compare/cua-driver-rs-v0.74.8...cua-driver-rs-v0.74.9) (2026-12-10)


### Bug Fixes

* **cua-driver:** add a native Hyprland check for user-admitted Qt 6 apps ([#9371](https://github.com/trycua/cua/issues/9371)) ([07a9dc0](https://github.com/trycua/cua/commit/07a9dc0f3c5ee3b38cd1129e6753e830517d8f00)), closes [#7870](https://github.com/trycua/cua/issues/7870)

## [0.74.8](https://github.com/trycua/cua/compare/cua-driver-rs-v0.74.7...cua-driver-rs-v0.74.8) (2026-12-10)


### Bug Fixes

* **cua-driver:** give the macOS app icon transparent corners ([#9360](https://github.com/trycua/cua/issues/9360)) ([b708cf1](https://github.com/trycua/cua/commit/b708cf11e72d9222d00b795e7fb1965790e613c6))
* **cua-driver:** reject invalid delegated CLI arguments ([#9362](https://github.com/trycua/cua/issues/9362)) ([528177e](https://github.com/trycua/cua/commit/528177e4d61238f3b0a6df21c9dc5c2c961f10c2))

## [0.74.7](https://github.com/trycua/cua/compare/cua-driver-rs-v0.74.6...cua-driver-rs-v0.74.7) (2026-12-10)


### Bug Fixes

* **cua-driver:** name the cause when a browser window's geometry correlation is lost ([#9354](https://github.com/trycua/cua/issues/9354)) ([451c87b](https://github.com/trycua/cua/commit/451c87b17bbd02010ed3f964e2167e563a92baac))
* **cua-driver:** skip UIA SetFocus on an already focused element before Windows foreground keyboard input ([#9355](https://github.com/trycua/cua/issues/9355)) ([7d42fbf](https://github.com/trycua/cua/commit/7d42fbff476184405c93d0beef1b125f57297613)), closes [#8722](https://github.com/trycua/cua/issues/8722)

## [0.74.6](https://github.com/trycua/cua/compare/cua-driver-rs-v0.74.5...cua-driver-rs-v0.74.6) (2026-12-09)


### Bug Fixes

* **cua-driver:** release Command before the PID-routed no-auth key-up on macOS ([#9347](https://github.com/trycua/cua/issues/9347)) ([be07890](https://github.com/trycua/cua/commit/be07890d11d526652e44af0c9a71884e8613b4e8)), closes [#7758](https://github.com/trycua/cua/issues/7758)

## [0.74.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.74.4...cua-driver-rs-v0.74.5) (2026-12-09)


### Bug Fixes

* **cua-driver:** accept Brave's setup page on Linux and run Brave in the standalone browser E2E ([#9342](https://github.com/trycua/cua/issues/9342)) ([956891d](https://github.com/trycua/cua/commit/956891d6c8b976e7bed6c5402c01c0d5dc3a93e5))

## [0.74.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.74.3...cua-driver-rs-v0.74.4) (2026-12-09)


### Bug Fixes

* **cua-driver:** on Windows, set_value writes native edit controls the way typing does ([#9336](https://github.com/trycua/cua/issues/9336)) ([96892e6](https://github.com/trycua/cua/commit/96892e6c6fe8e81a76be1de9444a324f8f3fefb2))
* **cua-driver:** publish custom actions on an unlabeled group on macOS ([#9337](https://github.com/trycua/cua/issues/9337)) ([5d732ef](https://github.com/trycua/cua/commit/5d732ef5a681277b53a40c64ff95eaff57b34b12)), closes [#7714](https://github.com/trycua/cua/issues/7714)
* **cua-driver:** refuse background key chords that would land as the bare key on Windows ([#9333](https://github.com/trycua/cua/issues/9333)) ([ea743be](https://github.com/trycua/cua/commit/ea743be5fa4fac828c1e481cf8cbccd558538c56))

## [0.74.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.74.2...cua-driver-rs-v0.74.3) (2026-12-09)


### Bug Fixes

* **cua-driver:** keep checking for a slow Chrome page tree on macOS ([#9327](https://github.com/trycua/cua/issues/9327)) ([9c2a599](https://github.com/trycua/cua/commit/9c2a599c911f55197d9937f1d9fb846cd768daf8))
* **cua-driver:** press web popup items under a background pixel click ([#9325](https://github.com/trycua/cua/issues/9325)) ([8eecfa3](https://github.com/trycua/cua/commit/8eecfa362e6211a515c766b99ca93724b9841230)), closes [#7696](https://github.com/trycua/cua/issues/7696)
* **cua-driver:** replace a Windows field's selection when type_text writes through ValuePattern ([#9323](https://github.com/trycua/cua/issues/9323)) ([2b77a1e](https://github.com/trycua/cua/commit/2b77a1e383dbe747e1e3ae1224c971c7eaaeacca)), closes [#7695](https://github.com/trycua/cua/issues/7695)

## [0.74.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.74.1...cua-driver-rs-v0.74.2) (2026-12-09)


### Bug Fixes

* **cua-driver:** a background press on a SwiftUI menu button opens the menu again ([#9311](https://github.com/trycua/cua/issues/9311)) ([32fa345](https://github.com/trycua/cua/commit/32fa345b41ffbcef72592cabe0fb54828912a57e))
* **cua-driver:** report a declined browser prompt as browser_consent_revoked ([#7678](https://github.com/trycua/cua/issues/7678)) ([5d2948e](https://github.com/trycua/cua/commit/5d2948e2e948593dfb46b52324bfe4d17d1406cb))
* **cua-driver:** scroll Chromium and Electron windows in the background on Windows ([#9304](https://github.com/trycua/cua/issues/9304)) ([026dcb0](https://github.com/trycua/cua/commit/026dcb0e494f5c2bf3fb54e76aeb39769451562d))
* **cua-driver:** wait out a brief app freeze before refusing background input on macOS ([#9305](https://github.com/trycua/cua/issues/9305)) ([550e14b](https://github.com/trycua/cua/commit/550e14b6754146e6f18773c346a27c4ccd055e05))

## [0.74.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.74.0...cua-driver-rs-v0.74.1) (2026-12-08)


### Bug Fixes

* **cua-driver:** launched apps never inherit the driver's environment on macOS ([#9300](https://github.com/trycua/cua/issues/9300)) ([a8434d4](https://github.com/trycua/cua/commit/a8434d43eb2ae51cdad73212455b7bd5c144c860)), closes [#9299](https://github.com/trycua/cua/issues/9299)

## [0.74.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.73.7...cua-driver-rs-v0.74.0) (2026-12-08)


### Features

* **cua-driver:** atomic background hover on X11 and element bounds in the Linux text tree ([#9279](https://github.com/trycua/cua/issues/9279)) ([7a25631](https://github.com/trycua/cua/commit/7a2563171b3ffc56c40cca1ffbf7a75ac555cdb3))


### Bug Fixes

* **cua-driver:** background popup set_value no longer flashes its menu over the user's window on macOS ([#9263](https://github.com/trycua/cua/issues/9263)) ([fcdf5e0](https://github.com/trycua/cua/commit/fcdf5e0fc6755e5edbba4d203352b6df566a8b50))

## [0.73.7](https://github.com/trycua/cua/compare/cua-driver-rs-v0.73.6...cua-driver-rs-v0.73.7) (2026-12-08)


### Bug Fixes

* **cua-driver:** accept an owned dialog's window_id with its owner's element tokens ([#9277](https://github.com/trycua/cua/issues/9277)) ([3452f55](https://github.com/trycua/cua/commit/3452f5566281911e77ae01d3ac6168d33db136c2))

## [0.73.6](https://github.com/trycua/cua/compare/cua-driver-rs-v0.73.5...cua-driver-rs-v0.73.6) (2026-12-08)


### Bug Fixes

* **cua-driver:** a dropped private-worker shutdown future still kills by its deadline ([#9268](https://github.com/trycua/cua/issues/9268)) ([c5a20c2](https://github.com/trycua/cua/commit/c5a20c25d0e019df31cdeead3d0e5e825f444fc8))
* **cua-driver:** get_guide puts the guide text in its structured result ([#9269](https://github.com/trycua/cua/issues/9269)) ([39f0f9c](https://github.com/trycua/cua/commit/39f0f9cb5501448b916bc8244787975964de88ee))
* **cua-driver:** name the window whose AX tree holds an app's own popup ([#9271](https://github.com/trycua/cua/issues/9271)) ([31040a8](https://github.com/trycua/cua/commit/31040a874b522f4e1de29d39cdbd1bd6ad9402aa))

## [0.73.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.73.4...cua-driver-rs-v0.73.5) (2026-12-08)


### Bug Fixes

* **cua-driver/macos:** never open closed menus in read-only AX walks; report app_unresponsive ([#9255](https://github.com/trycua/cua/issues/9255)) ([041195c](https://github.com/trycua/cua/commit/041195c4ff9c9b193e5b356d111bb417018d3b36))

## [0.73.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.73.3...cua-driver-rs-v0.73.4) (2026-12-08)


### Bug Fixes

* **cua-driver:** accept CDP frames within the message budget ([#9252](https://github.com/trycua/cua/issues/9252)) ([438b9f0](https://github.com/trycua/cua/commit/438b9f038728bd4631c667ae8283731b2d913f65))

## [0.73.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.73.2...cua-driver-rs-v0.73.3) (2026-12-06)


### Bug Fixes

* **cua-driver:** bound the macOS capture consent read so get_window_state cannot hang ([#9143](https://github.com/trycua/cua/issues/9143)) ([043f13c](https://github.com/trycua/cua/commit/043f13c29d1dd501f59e678696ab408d76ecd3e3))

## [0.73.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.73.1...cua-driver-rs-v0.73.2) (2026-12-06)


### Bug Fixes

* **cua-driver/macos:** read capture approvals from the account home, not HOME ([#9238](https://github.com/trycua/cua/issues/9238)) ([a2be24d](https://github.com/trycua/cua/commit/a2be24d913387fe247ff3230a53889346831f185))

## [0.73.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.73.0...cua-driver-rs-v0.73.1) (2026-12-04)


### Bug Fixes

* **cua-driver/macos:** launch apps with the user's environment, not the driver's ([#9196](https://github.com/trycua/cua/issues/9196)) ([cb4ddad](https://github.com/trycua/cua/commit/cb4ddadb919cfc8634b3d3b6d30bd0c4aa33fa41))

## [0.73.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.72.0...cua-driver-rs-v0.73.0) (2026-12-02)


### Features

* **cua-driver:** add screenshot compression, screenshot-only mode, and screenshot_clip crop to get_browser_state ([#7731](https://github.com/trycua/cua/issues/7731)) ([b91e2bd](https://github.com/trycua/cua/commit/b91e2bd820368d8940d4b9883d8eae9a7d4a3740))
* **cua-driver:** print an OpenCode V2 MCP config ([#9095](https://github.com/trycua/cua/issues/9095)) ([e8744b6](https://github.com/trycua/cua/commit/e8744b69106dbbb6cc9ddb7f748cf386bd74dc90))
* **cua-driver:** support tiled niri windows and multi-output capture ([#9096](https://github.com/trycua/cua/issues/9096)) ([25d7374](https://github.com/trycua/cua/commit/25d7374280170e69024139538de7fc2394218801))


### Bug Fixes

* **cua-driver:** a macOS terminal confirms typed text only by a copy its scrollback did not already hold ([#9106](https://github.com/trycua/cua/issues/9106)) ([6d21696](https://github.com/trycua/cua/commit/6d216968fb23583eb105fcb1170b77e0db3b4449))
* **cua-driver:** add --video to `recording start` so `recording render` has a video ([#9113](https://github.com/trycua/cua/issues/9113)) ([dccaa7f](https://github.com/trycua/cua/commit/dccaa7f48ca4434028b49bdd2db88259acb4944a))
* **cua-driver:** declare libxkbcommon ourselves so no linker adds a 1.0 requirement ([#9139](https://github.com/trycua/cua/issues/9139)) ([ec1f848](https://github.com/trycua/cua/commit/ec1f848c85207e44ccca271a2d4394b29e54a7be))
* **cua-driver:** disambiguate same-bounds browser windows ([#9121](https://github.com/trycua/cua/issues/9121)) ([ced2d67](https://github.com/trycua/cua/commit/ced2d67bade126b544f6d2b75b2f77db7db558a7))
* **cua-driver:** don't report a macOS press as failed when it closed its own window ([#8432](https://github.com/trycua/cua/issues/8432)) ([3f6372c](https://github.com/trycua/cua/commit/3f6372c9f55eb7531ff535d096f541ccc33ecb90))
* **cua-driver:** Hermes mcp-config snippet no longer repeats mcp_servers ([#9107](https://github.com/trycua/cua/issues/9107)) ([f1aaad1](https://github.com/trycua/cua/commit/f1aaad1a373016e7c8187ac07a58be1aa8b44b4a))
* **cua-driver:** keep async workers free during recording captures and consent presses (CUA-4943) ([#9108](https://github.com/trycua/cua/issues/9108)) ([c79b453](https://github.com/trycua/cua/commit/c79b4532469b6c1a9e5ae5331b0c8077b9a52104))
* **cua-driver:** keep the daemon answering while browser cleanup runs ([#9099](https://github.com/trycua/cua/issues/9099)) ([a34d795](https://github.com/trycua/cua/commit/a34d795356a634a8b8f32ef2027ea3a3c74512ce))
* **cua-driver:** Linux CUA_DRIVER_RS_REMOVE_MPX_MASTERS=1 removes the master pairs the driver takes instead of pooling them ([#9126](https://github.com/trycua/cua/issues/9126)) ([32e91eb](https://github.com/trycua/cua/commit/32e91eb06381fb645b2a3ac8dd300d4f4a77ac24))
* **cua-driver:** list macOS modal panels in list_windows without a pid ([#9093](https://github.com/trycua/cua/issues/9093)) ([33006d2](https://github.com/trycua/cua/commit/33006d2b1c80839ffc639fac0a87e50cca5a5348))
* **cua-driver:** make set_value on a native text field reach the app ([#8085](https://github.com/trycua/cua/issues/8085)) ([6572b62](https://github.com/trycua/cua/commit/6572b6209d88bbb5c58e09948258f6bff460ae5b))
* **cua-driver:** never advise a foreground retry for an unconfirmed macOS terminal insert ([#8396](https://github.com/trycua/cua/issues/8396)) ([554928a](https://github.com/trycua/cua/commit/554928accd6be8b3dd802f0ebd3691b162d9bbb2))
* **cua-driver:** never AX-insert text into LibreOffice on macOS ([#9135](https://github.com/trycua/cua/issues/9135)) ([715cb06](https://github.com/trycua/cua/commit/715cb06c70789896d4f06310d61aa93bcdd405d0))
* **cua-driver:** read Linux terminal buffers as the row value ([#9137](https://github.com/trycua/cua/issues/9137)) ([08dfe83](https://github.com/trycua/cua/commit/08dfe838816c0adb3bad664611c0c2a8244f5b37))
* **cua-driver:** say when a Linux desktop capture has X11 windows only ([#9142](https://github.com/trycua/cua/issues/9142)) ([7b1fe35](https://github.com/trycua/cua/commit/7b1fe35a90d32d59b51a037d484bc4fbc541ea33))
* **cua-driver:** tell agents to redo an action a dialog interrupted ([#9130](https://github.com/trycua/cua/issues/9130)) ([1b7fd18](https://github.com/trycua/cua/commit/1b7fd1818c59614a1cbc0475debb2347724881a1))
* **cua-driver:** treat a modal opened over the prior X11 window as the click's effect ([#9131](https://github.com/trycua/cua/issues/9131)) ([a29b3e5](https://github.com/trycua/cua/commit/a29b3e5844eec654561e10342d4c970e400cf1e5))

## [0.72.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.71.1...cua-driver-rs-v0.72.0) (2026-12-02)


### Features

* **cua-driver:** bind KDE foreground input to the target window ([#9088](https://github.com/trycua/cua/issues/9088)) ([48e83f3](https://github.com/trycua/cua/commit/48e83f3c92e21e418985640b9f6197c306f90d1d))
* **cua-driver:** count get_window_state query matches during the walk ([#9049](https://github.com/trycua/cua/issues/9049)) ([ebc4ff7](https://github.com/trycua/cua/commit/ebc4ff72b3c4d87af8359548a1b18a70b42c00e8))
* **cua-driver:** type_text takes literal, which types the text without stripping trailing agent-protocol tags ([#9076](https://github.com/trycua/cua/issues/9076)) ([8ee028c](https://github.com/trycua/cua/commit/8ee028ce4462de7f1a3bef6d74c12e1c99257c3b))


### Bug Fixes

* **cua-driver:** browser_download takes timeout_ms ([#9090](https://github.com/trycua/cua/issues/9090)) ([15a5aec](https://github.com/trycua/cua/commit/15a5aec97f6bd165ef2acc496abddfc1e40ffa59))
* **cua-driver:** capture fullscreen Direct3D windows through DXGI Desktop Duplication ([#9089](https://github.com/trycua/cua/issues/9089)) ([ed80a50](https://github.com/trycua/cua/commit/ed80a509617dd96b68e11003f280562223749421))
* **cua-driver:** click web content that does not advertise AXPress ([#9063](https://github.com/trycua/cua/issues/9063)) ([5387d62](https://github.com/trycua/cua/commit/5387d6295d2cdfb5e11ea0dc3a3aa477d902176c))
* **cua-driver:** deliver deep CDP replies instead of timing out ([#8340](https://github.com/trycua/cua/issues/8340)) ([a7c3046](https://github.com/trycua/cua/commit/a7c30462ce72c2aed0ebbea2524a89f96fca133d))
* **cua-driver:** document how to start a Windows program that needs admin rights ([#9057](https://github.com/trycua/cua/issues/9057)) ([0e488b6](https://github.com/trycua/cua/commit/0e488b6c2f7eb3cc189e48026ff9ff660635d8c4))
* **cua-driver:** find localized Chrome setup controls without English names ([#9069](https://github.com/trycua/cua/issues/9069)) ([f753037](https://github.com/trycua/cua/commit/f753037e8e23bc8a02a71dce2f951fed2c170401))
* **cua-driver:** find Windows DevTools listeners without trusting TCP row state ([#8356](https://github.com/trycua/cua/issues/8356)) ([acf6829](https://github.com/trycua/cua/commit/acf682959d07f4ec8ae535ad9cbc7342d39d4f31))
* **cua-driver:** Linux XTest typing keeps the text's case while Caps Lock is on ([#9074](https://github.com/trycua/cua/issues/9074)) ([61beb2f](https://github.com/trycua/cua/commit/61beb2fd7bec7ddbd9b05bf672443c369f439aa6))
* **cua-driver:** refuse web value writes as background typing ([#9064](https://github.com/trycua/cua/issues/9064)) ([59978df](https://github.com/trycua/cua/commit/59978df0e1fb527429c73e374d62f944adbee2e3))
* **cua-driver:** resolve an exact Linux frame match among cascaded windows of one size ([#9075](https://github.com/trycua/cua/issues/9075)) ([3c4bef0](https://github.com/trycua/cua/commit/3c4bef0d967f22796e84f64af258c7541cbe958c))
* **cua-driver:** resolve cursor-theme helper through symlinks ([#9071](https://github.com/trycua/cua/issues/9071)) ([7a6a762](https://github.com/trycua/cua/commit/7a6a7627e671fa979102e0dfad65db535944324e))
* **cua-driver:** show toggle and selection state in the Windows Markdown tree ([#9055](https://github.com/trycua/cua/issues/9055)) ([ab24c1e](https://github.com/trycua/cua/commit/ab24c1e4f271477fdbf77d0b4637940ae01d3857)), closes [#6385](https://github.com/trycua/cua/issues/6385)
* **cua-driver:** stop cua-driver test from failing Linux and Windows on macOS grants ([#9082](https://github.com/trycua/cua/issues/9082)) ([50a4cff](https://github.com/trycua/cua/commit/50a4cff806aa12f82c90bed0e62cd6a1de77ca6f)), closes [#6998](https://github.com/trycua/cua/issues/6998)
* **cua-driver:** Windows type_text no longer retypes text that replaced a selection ([#9087](https://github.com/trycua/cua/issues/9087)) ([be9f66c](https://github.com/trycua/cua/commit/be9f66c8f877fecd16bc2493ea1a4147bcc56ed5))
* **cua-driver:** Windows type_text waits out a slow focused-document probe and sends no keys after it ([#9081](https://github.com/trycua/cua/issues/9081)) ([44f715b](https://github.com/trycua/cua/commit/44f715b119c089c08a40fd75c0607f2d9f654540))

## [0.71.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.71.0...cua-driver-rs-v0.71.1) (2026-12-01)


### Bug Fixes

* **cua-driver:** guard isolated macOS browser launches against focus steal ([#9048](https://github.com/trycua/cua/issues/9048)) ([3beaec8](https://github.com/trycua/cua/commit/3beaec8c5bd4aa614662242cde0c7222f34db1de))

## [0.71.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.70.7...cua-driver-rs-v0.71.0) (2026-12-01)


### Features

* **cua-driver:** add Move to the GNOME Wayland helper ([#9034](https://github.com/trycua/cua/issues/9034)) ([8e3e24e](https://github.com/trycua/cua/commit/8e3e24e488dfd03eb249263483a78b930fbb3306))
* **cua-driver:** fast-forward idle time in recording render ([#9031](https://github.com/trycua/cua/issues/9031)) ([73fe8c4](https://github.com/trycua/cua/commit/73fe8c4fc39df20ba89e2963775b271344248ffa))
* **cua-driver:** macOS background type_text and press_key take an opt-in locked_input flag that sends the keys while the screen is locked ([#9020](https://github.com/trycua/cua/issues/9020)) ([087a908](https://github.com/trycua/cua/commit/087a908e25cfdf6a6312c8b4841d4ac890c3b249))


### Bug Fixes

* **cua-driver:** a macOS display capture wakes a display that is off, or refuses with display_asleep ([#9019](https://github.com/trycua/cua/issues/9019)) ([6f187a7](https://github.com/trycua/cua/commit/6f187a7ef0311e83f241527065e7d4edfb2235e4))
* **cua-driver:** honor CUA_DRIVER_RS_HOME in doctor and replace an empty bin dir on Windows install ([#9045](https://github.com/trycua/cua/issues/9045)) ([f3f28ae](https://github.com/trycua/cua/commit/f3f28aedcda78963049a11d39b67450117f1d2e8))
* **cua-driver:** keep idle macOS overlays out of window cycling ([#9030](https://github.com/trycua/cua/issues/9030)) ([5be24c0](https://github.com/trycua/cua/commit/5be24c0a94c7e5c27ff56cd66117d541f88462f8))
* **cua-driver:** measure Windows pointer injection from the virtual desktop origin ([#9041](https://github.com/trycua/cua/issues/9041)) ([74b578a](https://github.com/trycua/cua/commit/74b578af9c8bd263e6b86ed76072129921dc0d23)), closes [#1981](https://github.com/trycua/cua/issues/1981)
* **cua-driver:** the macOS key-window records never defocus the window they make key ([#9015](https://github.com/trycua/cua/issues/9015)) ([c88726d](https://github.com/trycua/cua/commit/c88726dcd054a119c4a6b3b579c3de47327bc31b))
* **cua-driver:** update Wayland helper safety test for API 13 (CUA-4953) ([#9052](https://github.com/trycua/cua/issues/9052)) ([3b566a9](https://github.com/trycua/cua/commit/3b566a9822dab09132e0df0812ac66b40e1657d4))

## [0.70.7](https://github.com/trycua/cua/compare/cua-driver-rs-v0.70.6...cua-driver-rs-v0.70.7) (2026-12-01)


### Bug Fixes

* **cua-driver:** a Linux launch settles on a window of a process its launcher forked ([#9004](https://github.com/trycua/cua/issues/9004)) ([2b8403a](https://github.com/trycua/cua/commit/2b8403ab2b3bd22f4ba1a8967633d75e88e4776e))
* **cua-driver:** print AutomationId on display-only Windows get_window_state rows ([#9009](https://github.com/trycua/cua/issues/9009)) ([76b73d8](https://github.com/trycua/cua/commit/76b73d890af0f5214d54e728ee2f143b401faf91))
* **cua-driver:** stamp the window-local point on macOS background clicks before macOS 27 ([#9008](https://github.com/trycua/cua/issues/9008)) ([acca6cd](https://github.com/trycua/cua/commit/acca6cd2ebc02b1e97f0f46a7803c91ac0a53ed9))

## [0.70.6](https://github.com/trycua/cua/compare/cua-driver-rs-v0.70.5...cua-driver-rs-v0.70.6) (2026-12-01)


### Bug Fixes

* **cua-driver:** macOS skill opens a new Chrome window, not a tab ([#8994](https://github.com/trycua/cua/issues/8994)) ([d89a425](https://github.com/trycua/cua/commit/d89a4258ee3ba448be4430a4e67aa457b478aeca))
* **cua-driver:** report foreground middle-click delivery accurately ([#6038](https://github.com/trycua/cua/issues/6038)) ([8def3ce](https://github.com/trycua/cua/commit/8def3ceddef64a936443bd6e476c31c5df92d906))

## [0.70.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.70.4...cua-driver-rs-v0.70.5) (2026-12-01)


### Bug Fixes

* **cua-driver:** corroborate ambiguous XAML-host exe basenames with window evidence ([#8986](https://github.com/trycua/cua/issues/8986)) ([7110ba3](https://github.com/trycua/cua/commit/7110ba36fba46a8dc3a2986ce550af8843d060bc))

## [0.70.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.70.3...cua-driver-rs-v0.70.4) (2026-12-01)


### Bug Fixes

* **cua-driver:** find a macOS window on another Space through the app's focused and main window ([#8980](https://github.com/trycua/cua/issues/8980)) ([3fef5ad](https://github.com/trycua/cua/commit/3fef5ad472d5fc2cc1fe60939658ebad71ae2201))
* **cua-driver:** type background text into kitty through AXValue on macOS ([#8977](https://github.com/trycua/cua/issues/8977)) ([50be07f](https://github.com/trycua/cua/commit/50be07fcf715842b49f9b15d1f102fc90c758aa3))

## [0.70.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.70.2...cua-driver-rs-v0.70.3) (2026-12-01)


### Bug Fixes

* **ci:** retry installer release downloads on non-standard HTTP statuses ([#8973](https://github.com/trycua/cua/issues/8973)) ([32a0202](https://github.com/trycua/cua/commit/32a0202ddf16de95ef80f04733b1c0f66282d25d))
* **cua-driver:** handle layered overlay windows in Windows capture, UIA and desktop drag ([#8963](https://github.com/trycua/cua/issues/8963)) ([1864fd7](https://github.com/trycua/cua/commit/1864fd7e00e4b131cf70a908f293146aadc1546f))
* **cua-driver:** keep the agent cursor below the user's front window when its target closes ([#8956](https://github.com/trycua/cua/issues/8956)) ([3198115](https://github.com/trycua/cua/commit/31981152443de69c9f67f534b5b5db9b98b3f136))
* **cua-driver:** run background macOS menu commands that need the key window ([#8957](https://github.com/trycua/cua/issues/8957)) ([0663cc0](https://github.com/trycua/cua/commit/0663cc06330092e49fc02d12b736959320035e23))
* **cua-driver:** run screencapture by absolute path and let hosts turn it off ([#8972](https://github.com/trycua/cua/issues/8972)) ([073c106](https://github.com/trycua/cua/commit/073c10649fbac2b64d23fbe2a636b9c9a25c120b))
* **cua-driver:** start the macOS LaunchAgent instead of a second daemon ([#8968](https://github.com/trycua/cua/issues/8968)) ([e350869](https://github.com/trycua/cua/commit/e3508699555f06900ab155432a978ef8a4c32b55))

## [0.70.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.70.1...cua-driver-rs-v0.70.2) (2026-12-01)


### Bug Fixes

* **cua-driver:** keep window ids above 2^53 exact over MCP ([#8942](https://github.com/trycua/cua/issues/8942)) ([5b66639](https://github.com/trycua/cua/commit/5b66639230c5d7680707ec24b8515ed272aeb12d))

## [0.70.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.70.0...cua-driver-rs-v0.70.1) (2026-11-30)


### Bug Fixes

* **cua-driver:** refuse X11 foreground keys while another client holds a keyboard grab ([#8946](https://github.com/trycua/cua/issues/8946)) ([43e2eff](https://github.com/trycua/cua/commit/43e2effd3cb20b5d4075a9a67613592f172ba346))

## [0.70.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.69.2...cua-driver-rs-v0.70.0) (2026-11-30)


### Features

* **cua-driver:** add `mcp --text-only` so text-only models never receive images ([#8933](https://github.com/trycua/cua/issues/8933)) ([6dd4278](https://github.com/trycua/cua/commit/6dd427892a9e716efb8efb7fe270ab9fed92f700))
* **cua-driver:** attach to a logged-in Brave profile and launch Brave isolated ([#8932](https://github.com/trycua/cua/issues/8932)) ([d3bd087](https://github.com/trycua/cua/commit/d3bd0879ea95d82b9fdbf4477d99400fde480b7d))


### Bug Fixes

* **cua-driver:** add files.deny prefixes and a declarable clipboard resource to capability manifests ([#8918](https://github.com/trycua/cua/issues/8918)) ([6af174f](https://github.com/trycua/cua/commit/6af174fc6a03b0da6d88a2e8a3bb3c2bea2336d2))
* **cua-driver:** bind Brave installed web apps to their AT-SPI root on Hyprland ([#8920](https://github.com/trycua/cua/issues/8920)) ([5c82e75](https://github.com/trycua/cua/commit/5c82e756d1f2cc1e1cd17e3510a3281e48ef02d3)), closes [#4239](https://github.com/trycua/cua/issues/4239)
* **cua-driver:** forget session tombstones once their owner transport is gone ([#8940](https://github.com/trycua/cua/issues/8940)) ([85e63a1](https://github.com/trycua/cua/commit/85e63a19e98109ab7b14c6eb371db0398de7bffe))
* **cua-driver:** refuse background delivery for desktop-target scroll ([#8928](https://github.com/trycua/cua/issues/8928)) ([9f9ba53](https://github.com/trycua/cua/commit/9f9ba533ecfdbefe22cfaae6fdf7011c6aa3c4e5))
* **cua-driver:** wait for the E2E sentinel accessibility tree before recording ([#8935](https://github.com/trycua/cua/issues/8935)) ([e007667](https://github.com/trycua/cua/commit/e0076672947d24761fe713f3d2ff491dc408ef37))

## [0.69.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.69.1...cua-driver-rs-v0.69.2) (2026-11-30)


### Bug Fixes

* **cua-driver:** launch Windows autostart daemon under headless conhost ([#8913](https://github.com/trycua/cua/issues/8913)) ([c919f5f](https://github.com/trycua/cua/commit/c919f5f4a20274e55e6d0b8762d371dee80c198e))

## [0.69.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.69.0...cua-driver-rs-v0.69.1) (2026-11-30)


### Bug Fixes

* **cua-driver:** build browser action records in their producers ([#8903](https://github.com/trycua/cua/issues/8903)) ([a60d473](https://github.com/trycua/cua/commit/a60d4734e661745e35f9bb2f2d87c13a35a76efb))
* **cua-driver:** send XAML hotkeys through SendInput in foreground mode ([#8909](https://github.com/trycua/cua/issues/8909)) ([3a8f860](https://github.com/trycua/cua/commit/3a8f860bff72f77b00de873cc1667034b23a3532))
* **cua-driver:** stop reporting an off-Space macOS cursor as visible ([#8266](https://github.com/trycua/cua/issues/8266)) ([0991bac](https://github.com/trycua/cua/commit/0991bacf89061386710680bf7fad84f07a72603d))
* **cua-driver:** tag the macOS window-sharing indicator in list_windows ([#8910](https://github.com/trycua/cua/issues/8910)) ([a44a4c0](https://github.com/trycua/cua/commit/a44a4c0d5cca6369fa7f01f93b0c6d3c8e642f7e))
* **cua-driver:** tell Windows window reads which frame x/y click in ([#8902](https://github.com/trycua/cua/issues/8902)) ([013917a](https://github.com/trycua/cua/commit/013917ac4e954c414a60acaf6ed48c39d5cd1f04))

## [0.69.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.68.1...cua-driver-rs-v0.69.0) (2026-11-29)


### Features

* **cua-driver:** route Linux desktop pointer input through LinuxRoutes ([#8473](https://github.com/trycua/cua/issues/8473)) ([2221501](https://github.com/trycua/cua/commit/2221501f3c315253f9cab0114aad49f0dce98bad))
* **cua-driver:** route Linux overlay and cursor readout through LinuxRoutes ([#8476](https://github.com/trycua/cua/issues/8476)) ([1e798ab](https://github.com/trycua/cua/commit/1e798abd6b4ba7ba8f56916f6e73e1190d63f513))


### Bug Fixes

* **cua-driver:** drain Windows daemon connections and release proxy sessions on shutdown ([#8426](https://github.com/trycua/cua/issues/8426)) ([7f4ed6c](https://github.com/trycua/cua/commit/7f4ed6c6e1ae8b2cce2a3d6bfdac9c1191cad6ab))
* **cua-driver:** drop dead type_text_chars structs and platform stubs ([#8443](https://github.com/trycua/cua/issues/8443)) ([29759af](https://github.com/trycua/cua/commit/29759af59d93d10bddbebb3cab875edfb9abbce9))
* **cua-driver:** keep browser attachment state on the grant ([#8298](https://github.com/trycua/cua/issues/8298)) ([d4e3264](https://github.com/trycua/cua/commit/d4e32645aee9d84d5cf3f62c4916909a68cd7651))
* **cua-driver:** post background element keys to the exact control HWND ([#7951](https://github.com/trycua/cua/issues/7951)) ([393f51a](https://github.com/trycua/cua/commit/393f51a48630ea8db8007af71ba5f7e8e230dbb7))

## [0.68.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.68.0...cua-driver-rs-v0.68.1) (2026-11-29)


### Bug Fixes

* **cua-driver:** focus a macOS text role on click instead of pressing it ([#8723](https://github.com/trycua/cua/issues/8723)) ([55e1a4b](https://github.com/trycua/cua/commit/55e1a4bd9892d2867fb59639579eafe5d599fbcf))

## [0.68.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.67.0...cua-driver-rs-v0.68.0) (2026-11-28)


### Features

* **cua-driver:** route Linux keyboard through LinuxRoutes ([#8474](https://github.com/trycua/cua/issues/8474)) ([0232eb6](https://github.com/trycua/cua/commit/0232eb61d54741790db57ab6f338c5ba5e160ad1))


### Bug Fixes

* **cua-driver:** run every OS through one main with platform hooks ([#8457](https://github.com/trycua/cua/issues/8457)) ([196de75](https://github.com/trycua/cua/commit/196de759126f16fe6ecfd5e2222574f94993eda2))

## [0.67.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.66.0...cua-driver-rs-v0.67.0) (2026-11-28)


### Features

* **cua-driver:** route Linux capture through LinuxRoutes ([#8470](https://github.com/trycua/cua/issues/8470)) ([a662b36](https://github.com/trycua/cua/commit/a662b36fc611cbe3629d559e0ae7fad2ec9efe93))

## [0.66.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.65.0...cua-driver-rs-v0.66.0) (2026-11-28)


### Features

* **cua-driver:** resolve app paths in one place ([#8453](https://github.com/trycua/cua/issues/8453)) ([b1cb4d9](https://github.com/trycua/cua/commit/b1cb4d9ba54b8a358e38d4659f3e29da7b95c181))
* **cua-driver:** spawn owned child processes through ManagedChild ([#8456](https://github.com/trycua/cua/issues/8456)) ([416a7c7](https://github.com/trycua/cua/commit/416a7c72d0e7031e06465067581409dc8ef7a7e5))

## [0.65.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.64.4...cua-driver-rs-v0.65.0) (2026-11-28)


### Features

* **cua-driver:** share one local IPC client ([#8448](https://github.com/trycua/cua/issues/8448)) ([03176f4](https://github.com/trycua/cua/commit/03176f41cb60c0bec4a6f4f4cc499b7f88e1937c))


### Bug Fixes

* **cua-driver:** accept prompt on Windows, classify refusals, log MCP launch reason ([#8819](https://github.com/trycua/cua/issues/8819)) ([fb24365](https://github.com/trycua/cua/commit/fb24365905cdee0b705241f6846212625e0d7dca))

## [0.64.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.64.3...cua-driver-rs-v0.64.4) (2026-11-28)


### Bug Fixes

* **cua-driver:** keep answering the browser's remote-debugging prompt while the connection is pending ([#8817](https://github.com/trycua/cua/issues/8817)) ([89b6b39](https://github.com/trycua/cua/commit/89b6b3980db457786abd0fe36d76de11ae43bdc5))

## [0.64.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.64.2...cua-driver-rs-v0.64.3) (2026-11-27)


### Bug Fixes

* **cua-driver:** keep consent grants inside the session episode that approved them ([#8287](https://github.com/trycua/cua/issues/8287)) ([a34ea05](https://github.com/trycua/cua/commit/a34ea05032cf49c9e27c6cf5d7e2710cbaa4d2d4))

## [0.64.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.64.1...cua-driver-rs-v0.64.2) (2026-11-27)


### Bug Fixes

* **cua-driver:** give authorization one AuthorizationPhase clock ([#8304](https://github.com/trycua/cua/issues/8304)) ([49633b0](https://github.com/trycua/cua/commit/49633b0fc8f1581d0ba7384e321d6370c96fd3a0))

## [0.64.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.64.0...cua-driver-rs-v0.64.1) (2026-11-27)


### Bug Fixes

* **cua-driver:** carry call identity as a typed DispatchIdentity ([#8348](https://github.com/trycua/cua/issues/8348)) ([975fe73](https://github.com/trycua/cua/commit/975fe736349c6d8da2618b8219631aefa1882925))

## [0.64.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.63.3...cua-driver-rs-v0.64.0) (2026-11-27)


### Features

* **cua-driver:** persist get_window_state max_elements and max_depth defaults ([#8563](https://github.com/trycua/cua/issues/8563)) ([b7ff2e9](https://github.com/trycua/cua/commit/b7ff2e9cb80718ce1f215b4d2b0ab6258dec2388))

## [0.63.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.63.2...cua-driver-rs-v0.63.3) (2026-11-27)


### Bug Fixes

* **cua-driver:** pin input lane order and keep browser tools off the desktop lane ([#8450](https://github.com/trycua/cua/issues/8450)) ([85737f1](https://github.com/trycua/cua/commit/85737f1646e464e7e28b42ee6c205d6626ce9f26))

## [0.63.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.63.1...cua-driver-rs-v0.63.2) (2026-11-26)


### Bug Fixes

* **cua-driver:** give browser_prepare E2E calls room for the driver's setup bounds ([#8750](https://github.com/trycua/cua/issues/8750)) ([79014f1](https://github.com/trycua/cua/commit/79014f184602b30235c2752e6a4d99a00bad047a)), closes [#8748](https://github.com/trycua/cua/issues/8748)

## [0.63.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.63.0...cua-driver-rs-v0.63.1) (2026-11-26)


### Bug Fixes

* **hyprland-plugin:** reviewed Omarchy edge profile for Hyprland 0.57.2-7 ([#8738](https://github.com/trycua/cua/issues/8738)) ([f14b456](https://github.com/trycua/cua/commit/f14b456de30abbf8b17ffd1c7bea6f95a286222b))

## [0.63.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.62.1...cua-driver-rs-v0.63.0) (2026-11-26)


### Features

* **cua-driver:** hide a cursor's session label with set_agent_cursor_badge ([#8680](https://github.com/trycua/cua/issues/8680)) ([e71e5c3](https://github.com/trycua/cua/commit/e71e5c39847bc23a2c92fddb3f4bb8ae997007d0))

## [0.62.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.62.0...cua-driver-rs-v0.62.1) (2026-11-24)


### Bug Fixes

* **cua-driver:** pump the driver thread's own queue while attached to a Windows target ([#8693](https://github.com/trycua/cua/issues/8693)) ([89d4bf5](https://github.com/trycua/cua/commit/89d4bf53495dda1f243d050d78cdfcb9750892a3))

## [0.62.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.61.4...cua-driver-rs-v0.62.0) (2026-11-24)


### Features

* **cua-driver:** expose link url in get_window_state elements ([#8674](https://github.com/trycua/cua/issues/8674)) ([dbbb4f9](https://github.com/trycua/cua/commit/dbbb4f9b4c64dea3c8fdb7ff7e23548011aaa5b7))


### Bug Fixes

* **cua-driver:** map DIP element frames onto X11 window screenshots ([#8373](https://github.com/trycua/cua/issues/8373)) ([a898f21](https://github.com/trycua/cua/commit/a898f21ba53a78ddcdef3f95e0f2c17b595a08d7))
* **cua-driver:** refuse page query_dom selectors the macOS AX fallback cannot apply ([#7801](https://github.com/trycua/cua/issues/7801)) ([17846fe](https://github.com/trycua/cua/commit/17846fe4d9ca1f1c97107bf80afc42227a56d050))

## [0.61.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.61.3...cua-driver-rs-v0.61.4) (2026-11-24)


### Bug Fixes

* **hyprland-plugin:** stop Hyprland refocus passes from cancelling foreground typing ([#8660](https://github.com/trycua/cua/issues/8660)) ([40152f7](https://github.com/trycua/cua/commit/40152f79323bf46fcae2afe9fbaede7d08792dbb))

## [0.61.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.61.2...cua-driver-rs-v0.61.3) (2026-11-24)


### Bug Fixes

* **cua-driver:** keep the Windows agent cursor overlay in its z-slot while idle ([#8642](https://github.com/trycua/cua/issues/8642)) ([c8fcf63](https://github.com/trycua/cua/commit/c8fcf6376ba8d0d1700d5bd2139aeea3d59741b3)), closes [#8566](https://github.com/trycua/cua/issues/8566)

## [0.61.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.61.1...cua-driver-rs-v0.61.2) (2026-11-24)


### Bug Fixes

* **cua-driver:** report why a Windows key press stalled, and what the doctor's form read ([#8627](https://github.com/trycua/cua/issues/8627)) ([3151ed0](https://github.com/trycua/cua/commit/3151ed03b798aa88bf22cf5b8e578be6a6352f69))

## [0.61.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.61.0...cua-driver-rs-v0.61.1) (2026-11-24)


### Bug Fixes

* **cua-driver:** aim element scroll at the part inside the window ([#8142](https://github.com/trycua/cua/issues/8142)) ([6a9370c](https://github.com/trycua/cua/commit/6a9370c37e272038b12c7a127c1714a30b270121))
* **cua-driver:** honor x,y for background pixel clicks on macOS web content ([#8099](https://github.com/trycua/cua/issues/8099)) ([1342577](https://github.com/trycua/cua/commit/134257785ca712e7c7594691485a4d154235962b))
* **cua-driver:** refuse GNOME window screenshots from helpers below API 9 ([#8170](https://github.com/trycua/cua/issues/8170)) ([08d0352](https://github.com/trycua/cua/commit/08d0352df6fc0001bfc0e22950755ae049e3bedd))
* **cua-driver:** refuse macOS type_text keys when the target can't hold keyboard focus ([#8410](https://github.com/trycua/cua/issues/8410)) ([776383a](https://github.com/trycua/cua/commit/776383af61073e136f11e238943c604b5ce49620))
* **cua-driver:** slow the macOS permission gate's probe processes when nothing changes ([#8512](https://github.com/trycua/cua/issues/8512)) ([8c56dd3](https://github.com/trycua/cua/commit/8c56dd3820f0ec2b7271513783627423b6d905bc)), closes [#3523](https://github.com/trycua/cua/issues/3523)
* **cua-driver:** wait for Edge's quiet permission indicator instead of one 250 ms look ([#8620](https://github.com/trycua/cua/issues/8620)) ([b18defe](https://github.com/trycua/cua/commit/b18defe259841675ac031d09d463aa78fa2db9b0))

## [0.61.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.60.0...cua-driver-rs-v0.61.0) (2026-11-23)


### Features

* **cua-driver:** add ui_tree_revision and refuse actions with a stale one ([#8611](https://github.com/trycua/cua/issues/8611)) ([ec9c6e9](https://github.com/trycua/cua/commit/ec9c6e97fbc3c506970585df232891c4bd05e449))

## [0.60.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.59.5...cua-driver-rs-v0.60.0) (2026-11-23)


### Features

* **cua-driver:** end the macOS hover reveal wait at the window's first repaint ([#8592](https://github.com/trycua/cua/issues/8592)) ([495e946](https://github.com/trycua/cua/commit/495e946406c45c6560b51e44e6ee48f427f63fdc))

## [0.59.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.59.4...cua-driver-rs-v0.59.5) (2026-11-23)


### Bug Fixes

* **cua-driver,spaces-macos:** give the + route in the macOS permission guides ([#8572](https://github.com/trycua/cua/issues/8572)) ([c7ed4ad](https://github.com/trycua/cua/commit/c7ed4ad7e3ae949123090c71869c097ba1daf6e3))
* **cua-driver:** draw no agent cursor for a human viewer's desktop click on Wayland ([#8581](https://github.com/trycua/cua/issues/8581)) ([7632aad](https://github.com/trycua/cua/commit/7632aadee849a54239bf832ec4881010a27d991a))
* **cua-driver:** match executable grants only on the attested process image ([#8584](https://github.com/trycua/cua/issues/8584)) ([7ab934f](https://github.com/trycua/cua/commit/7ab934f82f92a55b46e973aa3447a46dab872531)), closes [#8565](https://github.com/trycua/cua/issues/8565)

## [0.59.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.59.3...cua-driver-rs-v0.59.4) (2026-11-23)


### Bug Fixes

* **cua-driver:** isolate semantic AX lookups by renderer target ([#8153](https://github.com/trycua/cua/issues/8153)) ([f78bd08](https://github.com/trycua/cua/commit/f78bd08cde7b8c52857c3802233b3d023549dfed))

## [0.59.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.59.2...cua-driver-rs-v0.59.3) (2026-11-22)


### Bug Fixes

* **cua-driver:** attach to the Windows input queue only after the target processed its activation ([#8550](https://github.com/trycua/cua/issues/8550)) ([1491dec](https://github.com/trycua/cua/commit/1491deca00862100cfaa8e87d1229e8389a32393))
* **cua-driver:** confirm dom_event browser clicks from the page changes their handlers cause ([#8138](https://github.com/trycua/cua/issues/8138)) ([03f73fb](https://github.com/trycua/cua/commit/03f73fbaf8b8e4a593ca7a3d52801d19666c90d7))
* **cua-driver:** do not retype a Gecko web write whose AXValue is unreadable ([#8557](https://github.com/trycua/cua/issues/8557)) ([102af6e](https://github.com/trycua/cua/commit/102af6e9513171d89324350681fa528a5b5aec14)), closes [#6269](https://github.com/trycua/cua/issues/6269)
* **cua-driver:** report foregrounded_window when Chrome comes forward during existing-profile attach ([#7884](https://github.com/trycua/cua/issues/7884)) ([04b60ea](https://github.com/trycua/cua/commit/04b60eafc3d278190e4b0e583e0e0d9ea8fb9c9a))

## [0.59.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.59.1...cua-driver-rs-v0.59.2) (2026-11-22)


### Bug Fixes

* **cua-driver:** refuse macOS clicks on controls behind an attached sheet ([#7798](https://github.com/trycua/cua/issues/7798)) ([0240a51](https://github.com/trycua/cua/commit/0240a510b3e3917a21135cfdebb2dfef7cba50d1))
* **cua-driver:** wait for a woken Chromium AT-SPI tree before the first Linux walk ([#7886](https://github.com/trycua/cua/issues/7886)) ([da8fbb9](https://github.com/trycua/cua/commit/da8fbb9f32a3049c2b1d033649f045a5afec5944))

## [0.59.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.59.0...cua-driver-rs-v0.59.1) (2026-11-22)


### Bug Fixes

* **cua-driver:** answer sent messages while attached to the target input queue on Windows ([#8522](https://github.com/trycua/cua/issues/8522)) ([e2dcfbd](https://github.com/trycua/cua/commit/e2dcfbdd36b0da1adf84c07bae51a58c82076279))
* **cua-driver:** tell apps how many wheel clicks a Hyprland scroll was ([#8351](https://github.com/trycua/cua/issues/8351)) ([0a70e8e](https://github.com/trycua/cua/commit/0a70e8ee20cb801fe3f56289300536cf6e484a0a))

## [0.59.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.58.2...cua-driver-rs-v0.59.0) (2026-11-22)


### Features

* **cua-driver:** add metadata-only RuntimeWitnessV0 contract ([#7952](https://github.com/trycua/cua/issues/7952)) ([d4408c5](https://github.com/trycua/cua/commit/d4408c55de191e850dde7d68dabb9050ec0df375))

## [0.58.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.58.1...cua-driver-rs-v0.58.2) (2026-11-22)


### Bug Fixes

* **cua-driver:** keep foreground type_text out of sibling windows ([#8515](https://github.com/trycua/cua/issues/8515)) ([3d43490](https://github.com/trycua/cua/commit/3d434907b732cfcbd6f70ad2fcdb9cc4e4b26bf0))
* **cua-driver:** raise the agent cursor after an untargeted move that follows a click ([#8521](https://github.com/trycua/cua/issues/8521)) ([7a96d50](https://github.com/trycua/cua/commit/7a96d50efe6389c31747a03635faf4f4dfb5b1a8)), closes [#2993](https://github.com/trycua/cua/issues/2993)

## [0.58.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.58.0...cua-driver-rs-v0.58.1) (2026-11-22)


### Bug Fixes

* **cua-driver:** keep the macOS agent cursor under a window covering its background target ([#8511](https://github.com/trycua/cua/issues/8511)) ([ff020d1](https://github.com/trycua/cua/commit/ff020d192b86e18ed9a90f963103a6a3a9a95bf3)), closes [#3332](https://github.com/trycua/cua/issues/3332)

## [0.58.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.57.0...cua-driver-rs-v0.58.0) (2026-11-22)


### Features

* **cua-driver:** add agent_display, a session-owned virtual display on macOS ([#8146](https://github.com/trycua/cua/issues/8146)) ([f4b3a18](https://github.com/trycua/cua/commit/f4b3a18fcc062e406fb107fbeac8f016e59429f8))
* **cua-driver:** approve macOS permission prompts over Screen Sharing with `permissions vnc` ([#8141](https://github.com/trycua/cua/issues/8141)) ([8fac005](https://github.com/trycua/cua/commit/8fac005bb14de0b8749af91e36e07d7457945bb5))


### Bug Fixes

* **cua-driver:** capture ext-listed Wayland windows by their toplevel ([#8144](https://github.com/trycua/cua/issues/8144)) ([4ca7c40](https://github.com/trycua/cua/commit/4ca7c405865b857ea92a8f9e6edc1ba60a4a0e0a))

## [0.57.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.56.9...cua-driver-rs-v0.57.0) (2026-11-21)


### Features

* **cua-driver:** sample the Hyprland cursor during recording ([#8084](https://github.com/trycua/cua/issues/8084)) ([e7fbec3](https://github.com/trycua/cua/commit/e7fbec35bf6db7d8771a5b8bccc01516ee58f63f))


### Bug Fixes

* **cua-driver:** export EmbeddedDriverDiagnostics from the embedded subpath ([#8068](https://github.com/trycua/cua/issues/8068)) ([69b8f4e](https://github.com/trycua/cua/commit/69b8f4e9b943bdd185deba7963a53f01bea50263))
* **cua-driver:** label macOS controls through AXTitleUIElement ([#8114](https://github.com/trycua/cua/issues/8114)) ([53430b5](https://github.com/trycua/cua/commit/53430b5b59e33eaeac4c6597d217702d8f39006a))
* **cua-driver:** print get_guide text from the call command ([#8106](https://github.com/trycua/cua/issues/8106)) ([34217ee](https://github.com/trycua/cua/commit/34217eeb29e2b33215d44379906ad407cdf75430))

## [0.56.9](https://github.com/trycua/cua/compare/cua-driver-rs-v0.56.8...cua-driver-rs-v0.56.9) (2026-11-21)


### Bug Fixes

* **cua-driver:** attribute macOS permissions to the responsible process, not the parent pid ([#7880](https://github.com/trycua/cua/issues/7880)) ([0adc9a8](https://github.com/trycua/cua/commit/0adc9a8d19fd94681c1ad4f7aa1b57b96c79c37f))

## [0.56.8](https://github.com/trycua/cua/compare/cua-driver-rs-v0.56.7...cua-driver-rs-v0.56.8) (2026-11-21)


### Bug Fixes

* **cua-driver:** press a real Enter for a trailing newline in browser_type ([#7732](https://github.com/trycua/cua/issues/7732)) ([6e883fc](https://github.com/trycua/cua/commit/6e883fcaeb108fbe2e7690ffeb11ecdeb7e98b2d))
* **cua-driver:** re-pin the macOS agent cursor overlay when the active app changes ([#8478](https://github.com/trycua/cua/issues/8478)) ([ba06efa](https://github.com/trycua/cua/commit/ba06efa4a56bb5da99a39e17b97f9f12cca1254c))
* **cua-driver:** report the PID of the daemon serving the selected socket ([#7626](https://github.com/trycua/cua/issues/7626)) ([daf0908](https://github.com/trycua/cua/commit/daf0908c3c60536727c3c74e883d9d7e8a66fc5d))

## [0.56.7](https://github.com/trycua/cua/compare/cua-driver-rs-v0.56.6...cua-driver-rs-v0.56.7) (2026-11-21)


### Bug Fixes

* **cua-driver:** make accepted HTTP sockets non-inheritable on Windows ([#8469](https://github.com/trycua/cua/issues/8469)) ([6fc8742](https://github.com/trycua/cua/commit/6fc874292d599c555472842f00c98268c80d1ec4))

## [0.56.6](https://github.com/trycua/cua/compare/cua-driver-rs-v0.56.5...cua-driver-rs-v0.56.6) (2026-11-21)


### Bug Fixes

* **cua-driver:** build every Windows crate against windows 0.61 ([#8444](https://github.com/trycua/cua/issues/8444)) ([d0e4f4d](https://github.com/trycua/cua/commit/d0e4f4dc4e734affa6a1aca1464deddf55a71763))
* **cua-driver:** build move_cursor action records in its producers ([#8080](https://github.com/trycua/cua/issues/8080)) ([c50d638](https://github.com/trycua/cua/commit/c50d638310f4d56c69789707f2d4b79cbee3dadb))
* **cua-driver:** match list_windows app filter against unlocalized bundle names ([#8358](https://github.com/trycua/cua/issues/8358)) ([20ddc59](https://github.com/trycua/cua/commit/20ddc5942fc2100825eb719acc03bf74a07de03b)), closes [#6687](https://github.com/trycua/cua/issues/6687)
* **cua-driver:** report the window covering a verified bring_to_front target ([#8093](https://github.com/trycua/cua/issues/8093)) ([45f5a41](https://github.com/trycua/cua/commit/45f5a417d5b6d68d62af12e0f0a0e247179f63f9))
* **cua-driver:** send a background pixel click past an element without AXPress ([#8159](https://github.com/trycua/cua/issues/8159)) ([5118278](https://github.com/trycua/cua/commit/5118278c546c1e3e4f19844d144b56228cd30808))

## [0.56.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.56.4...cua-driver-rs-v0.56.5) (2026-11-21)


### Bug Fixes

* **cua-driver:** add GNOME/Mutter notes to the skill ([#8303](https://github.com/trycua/cua/issues/8303)) ([5b8a2b4](https://github.com/trycua/cua/commit/5b8a2b47f374e441019db7562423f7e8f5af4cd8))
* **cua-driver:** wait for the Save sheet's Save button to report enabled in the AppKit E2E ([#8446](https://github.com/trycua/cua/issues/8446)) ([c657f8c](https://github.com/trycua/cua/commit/c657f8c002fead6946bf16c7d1ac3a3e0c3d61df))

## [0.56.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.56.3...cua-driver-rs-v0.56.4) (2026-11-21)


### Bug Fixes

* **cua-driver:** restore macOS web type_text keys and unhide reopened apps ([#8434](https://github.com/trycua/cua/issues/8434)) ([ebe3d86](https://github.com/trycua/cua/commit/ebe3d867784de608adee2def1930313a8a449e80))

## [0.56.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.56.2...cua-driver-rs-v0.56.3) (2026-11-21)


### Bug Fixes

* **cua-driver:** keep fast-path guard state per runtime and session ([#8416](https://github.com/trycua/cua/issues/8416)) ([b7f3630](https://github.com/trycua/cua/commit/b7f363051d5ab4c17d3bae54d6c9bc5b93848172))

## [0.56.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.56.1...cua-driver-rs-v0.56.2) (2026-11-21)


### Bug Fixes

* **cua-driver:** admit input lanes after consent, with explicit lane and gate state ([#8344](https://github.com/trycua/cua/issues/8344)) ([d6e4876](https://github.com/trycua/cua/commit/d6e48769dfb04e69d0bf83a472a2b048b32ad9bd))
* **cua-driver:** refuse removed --session-policy and Claude Code compat flags ([#8339](https://github.com/trycua/cua/issues/8339)) ([cac2c10](https://github.com/trycua/cua/commit/cac2c10af703be40f719a2f9eb8c7f938f8a9bfe))

## [0.56.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.56.0...cua-driver-rs-v0.56.1) (2026-11-21)


### Bug Fixes

* **cua-driver:** refuse a zoom made against a screenshot frame a refresh replaced ([#8415](https://github.com/trycua/cua/issues/8415)) ([314cdaa](https://github.com/trycua/cua/commit/314cdaa49cae49d6faebaab73426b05c17150926))

## [0.56.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.55.5...cua-driver-rs-v0.56.0) (2026-11-20)


### Features

* **cua-driver:** add optional and items constraints to YAML policies ([#8365](https://github.com/trycua/cua/issues/8365)) ([cda5d03](https://github.com/trycua/cua/commit/cda5d037171f60872286aa539a52cc2ed07d4874))


### Bug Fixes

* **cua-driver:** recommend foreground for unverifiable background keys to Chromium and Electron apps ([#8377](https://github.com/trycua/cua/issues/8377)) ([7539bdd](https://github.com/trycua/cua/commit/7539bddaf817c367203dc06ef25a3eebfa04574f))
* **cua-driver:** release content-only UIA references after get_window_state ([#8370](https://github.com/trycua/cua/issues/8370)) ([d57af67](https://github.com/trycua/cua/commit/d57af67155738c28d4e5d5795eb370af09b2b65c)), closes [#6867](https://github.com/trycua/cua/issues/6867)
* **cua-driver:** return app_unresponsive at once for a Linux app while its GetState probe is pending ([#8380](https://github.com/trycua/cua/issues/8380)) ([e91d313](https://github.com/trycua/cua/commit/e91d313db7ec23a1589b923796e07a44fdb86b9b))

## [0.55.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.55.4...cua-driver-rs-v0.55.5) (2026-11-20)


### Bug Fixes

* **cua-driver:** let nightly builds satisfy extension Driver requirements ([#8361](https://github.com/trycua/cua/issues/8361)) ([a7307c2](https://github.com/trycua/cua/commit/a7307c2e8ac6df2d12b4cc10b76a8c852f58598d)), closes [#6692](https://github.com/trycua/cua/issues/6692)

## [0.55.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.55.3...cua-driver-rs-v0.55.4) (2026-11-20)


### Bug Fixes

* **cua-driver:** stop only serve daemons on Linux update and append PATH once ([#8343](https://github.com/trycua/cua/issues/8343)) ([2dae431](https://github.com/trycua/cua/commit/2dae4316b9c3e49362ac89e558a316c40372a9cd))

## [0.55.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.55.2...cua-driver-rs-v0.55.3) (2026-11-20)


### Bug Fixes

* **cua-driver:** fall back on what a run_steps step last sent ([#8282](https://github.com/trycua/cua/issues/8282)) ([a367c3b](https://github.com/trycua/cua/commit/a367c3bfc673fee66f62e4e49423eb07b89bd1ba))

## [0.55.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.55.1...cua-driver-rs-v0.55.2) (2026-11-20)


### Bug Fixes

* **cua-driver:** match running Windows Store apps to their bundle_id grant ([#8127](https://github.com/trycua/cua/issues/8127)) ([3aefd3b](https://github.com/trycua/cua/commit/3aefd3b5790c0f51bad08d0d1230485e8fc5b9d7))

## [0.55.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.55.0...cua-driver-rs-v0.55.1) (2026-11-20)


### Bug Fixes

* **cua-driver:** do not retype a macOS web AX write as keys when AXValue lags ([#8089](https://github.com/trycua/cua/issues/8089)) ([d975b18](https://github.com/trycua/cua/commit/d975b18d45fd2db6571a32664f56c6df3cddb9cf)), closes [#5383](https://github.com/trycua/cua/issues/5383)
* **cua-driver:** focus the field under a macOS background pixel type_text in Firefox ([#8092](https://github.com/trycua/cua/issues/8092)) ([58f9d9c](https://github.com/trycua/cua/commit/58f9d9ceccd3a232995ccbeaab91d0575a087d22))
* **cua-driver:** honor the permissions grant verification in the macOS capture consent gate ([#8119](https://github.com/trycua/cua/issues/8119)) ([b3ddc70](https://github.com/trycua/cua/commit/b3ddc70cc85295124ce3059db0176a2e4076999d))
* **cua-driver:** never retype a batched macOS send into a terminal ([#8128](https://github.com/trycua/cua/issues/8128)) ([e2468d8](https://github.com/trycua/cua/commit/e2468d8acf6882378ad634f8da99c3539860d1f7))
* **cua-driver:** refuse background type_text into the iOS Simulator ([#8112](https://github.com/trycua/cua/issues/8112)) ([30a3571](https://github.com/trycua/cua/commit/30a35712479c0c53c84d97271e7328b27114430d))
* **cua-driver:** reopen running apps with launch_app ([#8220](https://github.com/trycua/cua/issues/8220)) ([f492b0a](https://github.com/trycua/cua/commit/f492b0a14d8f173c862cd091a8997eba977b9ec6))
* **cua-driver:** verify existing-profile CDP readiness ([#8168](https://github.com/trycua/cua/issues/8168)) ([b5b0b29](https://github.com/trycua/cua/commit/b5b0b298640c7e2cefdd12e5c730e61d0bef4e62))
* **cua-driver:** wait for the menu a macOS menu-button press opens ([#8103](https://github.com/trycua/cua/issues/8103)) ([010b729](https://github.com/trycua/cua/commit/010b729b959c92be1006b7b08b5bc7f552f32401))

## [0.55.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.54.0...cua-driver-rs-v0.55.0) (2026-11-19)


### Features

* **cua-driver:** download installer release assets from a mirror ([#8136](https://github.com/trycua/cua/issues/8136)) ([291025a](https://github.com/trycua/cua/commit/291025a519d99f7e637511a90349a55b96893dcf))
* **cua-driver:** keep policy-forced extensions in isolated browser launches ([#8101](https://github.com/trycua/cua/issues/8101)) ([905757e](https://github.com/trycua/cua/commit/905757e76c5fd3b10e870becf4bfb26b54929e95))


### Bug Fixes

* **cua-driver-sdk:** stop graceful-shutdown test racing the 100 ms budget ([#8208](https://github.com/trycua/cua/issues/8208)) ([135fd2d](https://github.com/trycua/cua/commit/135fd2debfeb0cc17f04c3fd3852c030f6af2b12))
* **cua-driver:** accept a Windows click that closes or hides an unowned target window ([#8166](https://github.com/trycua/cua/issues/8166)) ([acd108f](https://github.com/trycua/cua/commit/acd108fb1ac2fce3f224251d0669202c00c32be7))
* **cua-driver:** admit background AX actions on Catalyst pop-up menu items ([#8064](https://github.com/trycua/cua/issues/8064)) ([66c4d1d](https://github.com/trycua/cua/commit/66c4d1d81566b7b9a0fc2eaa299942f26fefc2cd))
* **cua-driver:** cover Hyprland cursor overlay focus isolation with a live test ([#8222](https://github.com/trycua/cua/issues/8222)) ([2a0db8b](https://github.com/trycua/cua/commit/2a0db8b991e953aa3a634b7edb6cfe6c3cd9c6c6))
* **cua-driver:** emit Windows agent cursor hook updates ([#8120](https://github.com/trycua/cua/issues/8120)) ([c951943](https://github.com/trycua/cua/commit/c951943ac8490d936e0f737dc0b63ad497dbd047))
* **cua-driver:** let callers perform an app's own macOS element actions ([#7637](https://github.com/trycua/cua/issues/7637)) ([b6b6ddd](https://github.com/trycua/cua/commit/b6b6ddd5ddf2eccbae9a17d7f8a5e4d34f152d30))
* **cua-driver:** match packaged-app frames to their app in capability manifests ([#8129](https://github.com/trycua/cua/issues/8129)) ([2dfcf96](https://github.com/trycua/cua/commit/2dfcf96570394210c9eea420cb3c74a0605d9d07))
* **cua-driver:** open the macOS permission guide at the left of the screen, clear of System Settings' list ([#8219](https://github.com/trycua/cua/issues/8219)) ([bf39f0f](https://github.com/trycua/cua/commit/bf39f0fc85f4e0c3b27a8bf8225153d0afeba29f))
* **cua-driver:** preserve physical pixels in the embedded Windows SDK ([#8224](https://github.com/trycua/cua/issues/8224)) ([bfa521f](https://github.com/trycua/cua/commit/bfa521fbb28ee1bfc9c5a17ec10d4a97fdc21cb9))
* **cua-driver:** preserve Windows right-click modifiers ([#8113](https://github.com/trycua/cua/issues/8113)) ([26d98af](https://github.com/trycua/cua/commit/26d98afb5937b60045fcc061130fd69b34a478cb))
* **cua-driver:** put Hyprland browser bounds in Chromium's output space ([#8108](https://github.com/trycua/cua/issues/8108)) ([ba69e04](https://github.com/trycua/cua/commit/ba69e045bceed65ae1c22767b575f85cc6a6b80b)), closes [#4944](https://github.com/trycua/cua/issues/4944)
* **cua-driver:** rank macOS list_windows z_index by live stacking ([#8158](https://github.com/trycua/cua/issues/8158)) ([9d8bb07](https://github.com/trycua/cua/commit/9d8bb07cef136d8d0add2f6282b05d76a7fbd9b1))
* **cua-driver:** read Chrome's page content on macOS on the first read and while polling ([#8133](https://github.com/trycua/cua/issues/8133)) ([5e26149](https://github.com/trycua/cua/commit/5e26149031d58a80c92240ee914897f1d5c83f3a))
* **cua-driver:** rebase Chromium screen extents only from a frame the size of the target window ([#8167](https://github.com/trycua/cua/issues/8167)) ([2046499](https://github.com/trycua/cua/commit/2046499edf4c5910e3c0c43c19f4f04c727998ba))
* **cua-driver:** record background-unavailable refusals as refused and reject action truth that contradicts E2E oracles ([#8105](https://github.com/trycua/cua/issues/8105)) ([3843bef](https://github.com/trycua/cua/commit/3843befc191081122c9364caa42e2bfcadb75ebe))
* **cua-driver:** return at once from macOS bring_to_front when the exact window is already front ([#8163](https://github.com/trycua/cua/issues/8163)) ([26dfcba](https://github.com/trycua/cua/commit/26dfcba1c524ba646b01d08546d9a897d82e6924))
* **cua-driver:** the macOS permission guide names the app the driver runs in ([#8123](https://github.com/trycua/cua/issues/8123)) ([b4e3f2d](https://github.com/trycua/cua/commit/b4e3f2dd2849238d6ce40bc440265f58de799665))
* **cua-driver:** warn when pruning referenced release dirs ([#8182](https://github.com/trycua/cua/issues/8182)) ([7495940](https://github.com/trycua/cua/commit/74959406954bd2d7268a71a0dadf3f046cb5df07))

## [0.54.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.53.2...cua-driver-rs-v0.54.0) (2026-11-18)


### Features

* **cua-driver:** report is_password for Windows Edit elements ([#8124](https://github.com/trycua/cua/issues/8124)) ([959260d](https://github.com/trycua/cua/commit/959260deaed8872abab92efad2ad806b69408b3a))


### Bug Fixes

* **cua-driver:** exit the macOS daemon when an update replaces its app ([#8135](https://github.com/trycua/cua/issues/8135)) ([6c17951](https://github.com/trycua/cua/commit/6c17951c22e715836d8f2049f59f3e3dbf71608e))
* **cua-driver:** fall back to WARP for unusable Windows captures ([#8131](https://github.com/trycua/cua/issues/8131)) ([d6938ef](https://github.com/trycua/cua/commit/d6938ef0e1017716f61c907f15764d1958934f90))
* **cua-driver:** wait 40 ms after a foreground Windows desktop click and accept a hidden owned dialog ([#8160](https://github.com/trycua/cua/issues/8160)) ([8140722](https://github.com/trycua/cua/commit/814072286ccf5a8b602e2d5b842b8c9d40152cbf))

## [0.53.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.53.1...cua-driver-rs-v0.53.2) (2026-11-18)


### Bug Fixes

* **cua-driver:** add started_at_unix_ms to recording session.json ([#8118](https://github.com/trycua/cua/issues/8118)) ([7737d7d](https://github.com/trycua/cua/commit/7737d7db7139cbd2687de6f2d8581bfaa16758aa))

## [0.53.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.53.0...cua-driver-rs-v0.53.1) (2026-11-18)


### Bug Fixes

* **cua-driver:** explain session-scoped snapshots in the stale token error ([#8110](https://github.com/trycua/cua/issues/8110)) ([6b36d0e](https://github.com/trycua/cua/commit/6b36d0e3338d0fa602dc03b020f03d5bc8383dcb))
* **cua-driver:** publish display-only rows as observations so verify_state can read them ([#7566](https://github.com/trycua/cua/issues/7566)) ([89ad3f4](https://github.com/trycua/cua/commit/89ad3f47deec09b572558da88bc3c903cddda91b))
* **cua-driver:** report macOS AX enumeration counts in ax_window_unresolved ([#8096](https://github.com/trycua/cua/issues/8096)) ([31fb47e](https://github.com/trycua/cua/commit/31fb47e1c1e126e8046c53f17bfbba1cdaf258c8))
* **cua-driver:** run a background pixel-targeted menu key equivalent on macOS ([#8081](https://github.com/trycua/cua/issues/8081)) ([d4e9acf](https://github.com/trycua/cua/commit/d4e9acf7b2e819bf5ed206d8636b25838030c8dd)), closes [#5355](https://github.com/trycua/cua/issues/5355)

## [0.53.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.13...cua-driver-rs-v0.53.0) (2026-11-17)


### Features

* **cua-driver:** background input for GTK 3 apps on macOS through the AppKit activation event ([#7950](https://github.com/trycua/cua/issues/7950)) ([3676074](https://github.com/trycua/cua/commit/36760748305fef4ea25cf4b89df811d13a685cda))


### Bug Fixes

* **cua-driver:** keep the agent pointer and badge visible and require them in the recorded video ([#7569](https://github.com/trycua/cua/issues/7569)) ([e2c2cc8](https://github.com/trycua/cua/commit/e2c2cc81f7ce8900d30ccaec1c9333cfd5c8d8e9))

## [0.52.13](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.12...cua-driver-rs-v0.52.13) (2026-11-17)


### Bug Fixes

* **cua-driver:** refuse trusted browser ref clicks whose point misses the ref ([#7512](https://github.com/trycua/cua/issues/7512)) ([d4828ba](https://github.com/trycua/cua/commit/d4828ba823ebee34731777d74121171e4dd6ca14)), closes [#2882](https://github.com/trycua/cua/issues/2882)

## [0.52.12](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.11...cua-driver-rs-v0.52.12) (2026-11-17)


### Bug Fixes

* **cua-driver:** bind driver and testkit test sockets under a short /tmp dir ([#7064](https://github.com/trycua/cua/issues/7064)) ([1e37800](https://github.com/trycua/cua/commit/1e378009d2ca26dc1ac8bd1dff11909ffc3ccac4))
* **cua-driver:** run one macOS AppKit E2E cell alone from appkit-cells.tsv ([#7229](https://github.com/trycua/cua/issues/7229)) ([26cfef1](https://github.com/trycua/cua/commit/26cfef1c8b31eedf60da7e29e4b815da20480e64))

## [0.52.11](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.10...cua-driver-rs-v0.52.11) (2026-11-17)


### Bug Fixes

* **cua-driver:** attach existing Chrome profiles after one consent, honestly ([#7999](https://github.com/trycua/cua/issues/7999)) ([4f023d7](https://github.com/trycua/cua/commit/4f023d72b4cb9acad4f1ad5fe9d853f6ae33871d))

## [0.52.10](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.9...cua-driver-rs-v0.52.10) (2026-11-17)


### Bug Fixes

* **cua-driver:** document macOS background Save Automation consent ([#5776](https://github.com/trycua/cua/issues/5776)) ([70117cc](https://github.com/trycua/cua/commit/70117cca32f1a1176cefbb973c43e61eae14902c))
* **cua-driver:** name the failed Hyprland input availability predicate ([#7983](https://github.com/trycua/cua/issues/7983)) ([3fca227](https://github.com/trycua/cua/commit/3fca227046f850648f6a1b60daa8fe0a6d4fb476))
* **cua-driver:** re-land the exit wait and browser_type Enter fixes from [#4488](https://github.com/trycua/cua/issues/4488) and [#4499](https://github.com/trycua/cua/issues/4499) ([#7857](https://github.com/trycua/cua/issues/7857)) ([81423fc](https://github.com/trycua/cua/commit/81423fc06fca78f07c94176a497aeef9bef750bd))
* **cua-driver:** stop re-sending input that may already have landed ([#5574](https://github.com/trycua/cua/issues/5574)) ([abc5c46](https://github.com/trycua/cua/commit/abc5c46ca7028100b2760190ab436c82688f5284))

## [0.52.9](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.8...cua-driver-rs-v0.52.9) (2026-11-16)


### Bug Fixes

* **cua-driver:** list Windows windows without UI Automation ([#7963](https://github.com/trycua/cua/issues/7963)) ([fb14e14](https://github.com/trycua/cua/commit/fb14e147baed6921f6a83b6791fb3864af0d6146))

## [0.52.8](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.7...cua-driver-rs-v0.52.8) (2026-11-16)


### Bug Fixes

* **cua-driver:** join the AT-SPI bus AT_SPI_BUS_ADDRESS names on Linux ([#7943](https://github.com/trycua/cua/issues/7943)) ([91b39fb](https://github.com/trycua/cua/commit/91b39fb16c6241539697cabc16377236b271bd23))
* **cua-driver:** scale shared Electron PX points by the capture's frame_scale ([#7941](https://github.com/trycua/cua/issues/7941)) ([27de17c](https://github.com/trycua/cua/commit/27de17c945ca0a9221a2a3a26e90d99205021abd))

## [0.52.7](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.6...cua-driver-rs-v0.52.7) (2026-11-16)


### Bug Fixes

* **cua-driver:** map PX keyboard focus points on the nested cua-compositor ([#7937](https://github.com/trycua/cua/issues/7937)) ([c0a22bf](https://github.com/trycua/cua/commit/c0a22bf102e0c3b375f60638dbb962334fbb7289))

## [0.52.6](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.5...cua-driver-rs-v0.52.6) (2026-11-16)


### Bug Fixes

* **cua-driver:** deliver desktop click and scroll on the nested cua-compositor ([#7926](https://github.com/trycua/cua/issues/7926)) ([d88757e](https://github.com/trycua/cua/commit/d88757e613c6a5f60508533bd3bb71fb383140cf))

## [0.52.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.4...cua-driver-rs-v0.52.5) (2026-11-16)


### Bug Fixes

* **cua-driver:** capture occluded windows on the nested cua-compositor ([#7918](https://github.com/trycua/cua/issues/7918)) ([a1cd154](https://github.com/trycua/cua/commit/a1cd1542f3a42043a5e56b546045608ebbfb98f9))


### Performance Improvements

* **cua-driver:** replace fixed settles with read-backs and name shared pacing values ([#7032](https://github.com/trycua/cua/issues/7032)) ([5d7340a](https://github.com/trycua/cua/commit/5d7340a6605c851931beadb25b2273be79bbfb99))

## [0.52.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.3...cua-driver-rs-v0.52.4) (2026-11-16)


### Bug Fixes

* **cua-driver:** bound private-worker shutdown from admission through exit ([#7646](https://github.com/trycua/cua/issues/7646)) ([5bc00e5](https://github.com/trycua/cua/commit/5bc00e554e3e8a2f4feaba92524547492a6e4161))
* **cua-driver:** keep a native sheet's buttons in a budget-limited macOS read ([#7614](https://github.com/trycua/cua/issues/7614)) ([bc6e85d](https://github.com/trycua/cua/commit/bc6e85dae4fc94740b85c890a707d90399721482))

## [0.52.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.2...cua-driver-rs-v0.52.3) (2026-11-16)


### Bug Fixes

* **cua-driver:** bind window screenshots on the nested cua-compositor ([#7890](https://github.com/trycua/cua/issues/7890)) ([5fa8992](https://github.com/trycua/cua/commit/5fa899214e263835c90bd1b1850b590639e57345))

## [0.52.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.1...cua-driver-rs-v0.52.2) (2026-11-15)


### Bug Fixes

* **cua-driver:** let users admit apps past Hyprland background input quirks ([#7867](https://github.com/trycua/cua/issues/7867)) ([cee9e81](https://github.com/trycua/cua/commit/cee9e81613149b96c85362803f63ad6d4882cc66))
* **cua-driver:** return a native set_value once its field settles ([#7874](https://github.com/trycua/cua/issues/7874)) ([9dc5dc7](https://github.com/trycua/cua/commit/9dc5dc7e3543f44f234e2db6635749903e82a511))

## [0.52.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.52.0...cua-driver-rs-v0.52.1) (2026-11-15)


### Bug Fixes

* **cua-driver:** await Wayland cursor arrival before desktop clicks ([#5613](https://github.com/trycua/cua/issues/5613)) ([3797d53](https://github.com/trycua/cua/commit/3797d538fbd7d4bf43fe32d3843b5e2ce8ca04c6))
* **cua-driver:** batch the macOS identity and window-scope string reads ([#7854](https://github.com/trycua/cua/issues/7854)) ([907bbaf](https://github.com/trycua/cua/commit/907bbaf79c450ab149b50823184c2c2e228b59c1))
* **cua-driver:** cursor overlay no longer takes the front app (re-land of [#7268](https://github.com/trycua/cua/issues/7268)) ([#7645](https://github.com/trycua/cua/issues/7645)) ([55e1ae9](https://github.com/trycua/cua/commit/55e1ae9c6a1b88b9c5e2a078020e9a966c0a78d8))
* **cua-driver:** expose snapshot identity in full window-state text ([#7844](https://github.com/trycua/cua/issues/7844)) ([9e5e151](https://github.com/trycua/cua/commit/9e5e15130c8058d9421af7baa9e2639ea59470c2))
* **cua-driver:** pin that the desktop lane frees before the detached window watch ([#7858](https://github.com/trycua/cua/issues/7858)) ([1f9b318](https://github.com/trycua/cua/commit/1f9b3184d3978c11ca06b121aee27e4b284275f9)), closes [#4771](https://github.com/trycua/cua/issues/4771)
* **cua-driver:** skip the glide wait for a cursor turned off at runtime ([#7860](https://github.com/trycua/cua/issues/7860)) ([9780148](https://github.com/trycua/cua/commit/9780148ff4c5413645a5e41f7bbff39d86928809))

## [0.52.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.51.6...cua-driver-rs-v0.52.0) (2026-11-15)


### Features

* **cua-driver:** add deepseek-harness to mcp-config and skills install ([#7826](https://github.com/trycua/cua/issues/7826)) ([b99b2bf](https://github.com/trycua/cua/commit/b99b2bf2c078ff794e2dd31381c4b16b6a839c40)), closes [#4727](https://github.com/trycua/cua/issues/4727)


### Bug Fixes

* **cua-driver-rs:** refuse the stale-transform probes from a client that never read the window ([#7831](https://github.com/trycua/cua/issues/7831)) ([a21cc64](https://github.com/trycua/cua/commit/a21cc640c57340321b891017edd98c2bd971295b))
* **cua-driver:** bind Electron apps by their runtime and name the isolated launch ([#7818](https://github.com/trycua/cua/issues/7818)) ([dbd817a](https://github.com/trycua/cua/commit/dbd817a617ddfb7342f32dfd907daa84f8ef8550))
* **cua-driver:** revive an idle-reaped named session on its owner's next call ([#7832](https://github.com/trycua/cua/issues/7832)) ([e3a1e11](https://github.com/trycua/cua/commit/e3a1e1158183cbf2c87332f1910d7e84b74be532))
* **cua-driver:** state zero-match get_window_state queries and match a|b alternatives ([#7819](https://github.com/trycua/cua/issues/7819)) ([8551265](https://github.com/trycua/cua/commit/8551265453ae1851a4cdbafc8338800d0f00e79f))

## [0.51.6](https://github.com/trycua/cua/compare/cua-driver-rs-v0.51.5...cua-driver-rs-v0.51.6) (2026-11-15)


### Bug Fixes

* **cua-driver-core:** keep each session's own snapshot of a shared window ([#7809](https://github.com/trycua/cua/issues/7809)) ([8f94138](https://github.com/trycua/cua/commit/8f94138cde273d07f8a645f6424dd4f8f0d605b1))

## [0.51.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.51.4...cua-driver-rs-v0.51.5) (2026-11-15)


### Bug Fixes

* **cua-driver:** refuse a live label held by another transport with session_owned_by_other_transport ([#7811](https://github.com/trycua/cua/issues/7811)) ([ac9c092](https://github.com/trycua/cua/commit/ac9c092abfc29517ec6e63513ad675a73f019b77))

## [0.51.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.51.3...cua-driver-rs-v0.51.4) (2026-11-15)


### Bug Fixes

* **cua-driver:** drop the success glyph from unconfirmed action text ([#7806](https://github.com/trycua/cua/issues/7806)) ([0aab127](https://github.com/trycua/cua/commit/0aab1279811edba59d8ff95e41a0ebe1b4aaa107)), closes [#4723](https://github.com/trycua/cua/issues/4723)

## [0.51.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.51.2...cua-driver-rs-v0.51.3) (2026-11-15)


### Bug Fixes

* **cua-driver-core:** advise only the retry that lifts each PARTIAL TREE cut ([#7800](https://github.com/trycua/cua/issues/7800)) ([7bb1254](https://github.com/trycua/cua/commit/7bb125461ed442e7e95eeb265fef5435c4c29f51))

## [0.51.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.51.1...cua-driver-rs-v0.51.2) (2026-11-15)


### Bug Fixes

* **cua-driver:** accept --socket on permissions again so the hosted macOS gate can read daemon permissions ([#7796](https://github.com/trycua/cua/issues/7796)) ([1107fe5](https://github.com/trycua/cua/commit/1107fe5cd0af2b938eab2f855e3d9e4b76a2c2c5))
* **cua-driver:** drop the nonexistent render --output from the recording usage error ([#7795](https://github.com/trycua/cua/issues/7795)) ([971c9ee](https://github.com/trycua/cua/commit/971c9eedd87ad433262915c3a7997dd3939b6600))
* **cua-driver:** refuse macOS clicks when the observed control has changed ([#7789](https://github.com/trycua/cua/issues/7789)) ([edd51fa](https://github.com/trycua/cua/commit/edd51fa38d29ecb5f6e19ee6765351b4ef6650d1))


### Reverts

* **cua-driver:** put each tool description's first sentence on its own line ([#7790](https://github.com/trycua/cua/issues/7790)) ([193c2df](https://github.com/trycua/cua/commit/193c2df466d6f3f643892be0f081cb3c2481a480))

## [0.51.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.51.0...cua-driver-rs-v0.51.1) (2026-11-15)


### Bug Fixes

* **cua-driver:** exit 64 when a command gets an option it does not take ([#7782](https://github.com/trycua/cua/issues/7782)) ([7995bc0](https://github.com/trycua/cua/commit/7995bc0c32bffacdb650d27548f02d72a175b75f))

## [0.51.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.50.0...cua-driver-rs-v0.51.0) (2026-11-15)


### Features

* **cua-driver:** put each tool description's first sentence on its own line ([#7764](https://github.com/trycua/cua/issues/7764)) ([0147fb8](https://github.com/trycua/cua/commit/0147fb8d42c332a492c2154804069134f4e25e9c))
* **cua-driver:** shorter shared parameter descriptions ([#7765](https://github.com/trycua/cua/issues/7765)) ([efec141](https://github.com/trycua/cua/commit/efec1417472f1cfd72ad5d83fe0d57e20aeedea9))


### Bug Fixes

* **cua-driver:** keep a text row that repeats an unindexed group's name in the macOS tree ([#7780](https://github.com/trycua/cua/issues/7780)) ([f460651](https://github.com/trycua/cua/commit/f46065190ac5d0a16583f7f74ea1155762276b86))
* **cua-driver:** refuse an ended session on the daemon socket with session_ended ([#7775](https://github.com/trycua/cua/issues/7775)) ([f7cbc7e](https://github.com/trycua/cua/commit/f7cbc7e965589e2e1dd4ab633259f7221d67f9a5))

## [0.50.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.12...cua-driver-rs-v0.50.0) (2026-11-14)


### Features

* **cua-driver:** add browser_motion_policy for driver-owned tabs ([#7734](https://github.com/trycua/cua/issues/7734)) ([c9b1eb7](https://github.com/trycua/cua/commit/c9b1eb760073826154d217d00fc178274b83e778))
* **cua-driver:** background drag-and-drop on macOS ([#7730](https://github.com/trycua/cua/issues/7730)) ([361bc24](https://github.com/trycua/cua/commit/361bc2440ecfaf3882a035c7eeae868c04faf742))
* **cua-driver:** set_value on LibreOffice Calc cells through the Name Box ([#7744](https://github.com/trycua/cua/issues/7744)) ([cf7642e](https://github.com/trycua/cua/commit/cf7642e231e9fbfacf0c8dfd4908be8335a35349))


### Bug Fixes

* **cua-driver:** capture the app's main window when an action closes its target window ([#7760](https://github.com/trycua/cua/issues/7760)) ([f41a0c5](https://github.com/trycua/cua/commit/f41a0c50a448bd3843f2167db4fa928d2bcbbcbe))
* **cua-driver:** count a macOS AXOpen that replaced its own element ([#7757](https://github.com/trycua/cua/issues/7757)) ([b4e764f](https://github.com/trycua/cua/commit/b4e764f2fbe40884d99ee03195e39f781fa0241d))
* **cua-driver:** keep a macOS menu command's window key within its app ([#7761](https://github.com/trycua/cua/issues/7761)) ([bb7e850](https://github.com/trycua/cua/commit/bb7e850cadddba0a25e6d7c46f4bb29441b1cea0))
* **cua-driver:** keep named macOS accessibility groups in the tree ([#7762](https://github.com/trycua/cua/issues/7762)) ([555dac4](https://github.com/trycua/cua/commit/555dac439e61e89b1370e0d3cd75f9b6a84e434a))
* **cua-driver:** release a background Command chord's base key without Command ([#7755](https://github.com/trycua/cua/issues/7755)) ([7af608b](https://github.com/trycua/cua/commit/7af608b205eb84c468e6d6978c7568703b3606d4))
* **cua-driver:** report macOS 27 browser profile denials ([#7745](https://github.com/trycua/cua/issues/7745)) ([7893549](https://github.com/trycua/cua/commit/78935496488ffe3eef11999d50405481d79f1b0f))
* **cua-driver:** report native Windows diagnostics ([#7763](https://github.com/trycua/cua/issues/7763)) ([8b2228a](https://github.com/trycua/cua/commit/8b2228a2d7608b3da8d5b416413016dcd11347a1))
* **cua-driver:** run invoke_menu on a macOS window on another Space without raising it ([#7756](https://github.com/trycua/cua/issues/7756)) ([25dad98](https://github.com/trycua/cua/commit/25dad981a7599ba20ec09e5b9abab689c7d58dbd))
* **cua-driver:** say when a refused Catalyst menu item leaves its menu open ([#7746](https://github.com/trycua/cua/issues/7746)) ([e97749d](https://github.com/trycua/cua/commit/e97749d219d771b0106ce6eaa892912f5f44202c))
* **cua-driver:** send AXEnhancedUserInterface only to Chromium and Electron apps ([#7751](https://github.com/trycua/cua/issues/7751)) ([e02cf9f](https://github.com/trycua/cua/commit/e02cf9f9c71a36b8829c077a770b4c1919be6be7))

## [0.49.12](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.11...cua-driver-rs-v0.49.12) (2026-11-14)


### Bug Fixes

* **cua-driver:** count focus in a window's inline rename field as focus on that window ([#7725](https://github.com/trycua/cua/issues/7725)) ([3026079](https://github.com/trycua/cua/commit/302607951843a2bab88efd5dd21799170e147357))

## [0.49.11](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.10...cua-driver-rs-v0.49.11) (2026-11-14)


### Bug Fixes

* **cua-driver:** resolve Brave's default profile root on Linux and macOS ([#7717](https://github.com/trycua/cua/issues/7717)) ([e4d8c41](https://github.com/trycua/cua/commit/e4d8c411934aa89a4174bdd809915a66dd422377))

## [0.49.10](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.9...cua-driver-rs-v0.49.10) (2026-11-14)


### Bug Fixes

* **cua-driver:** report a background web press the page ignored ([#7694](https://github.com/trycua/cua/issues/7694)) ([a486f93](https://github.com/trycua/cua/commit/a486f930ad4597e961828d00cff467b89ba3f711))

## [0.49.9](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.8...cua-driver-rs-v0.49.9) (2026-11-14)


### Bug Fixes

* **cua-driver:** use GNOME Mutter's logical frame for capture and input ([#7687](https://github.com/trycua/cua/issues/7687)) ([ba9f119](https://github.com/trycua/cua/commit/ba9f119846168fb6d8bf69906d165475e26d0a78))

## [0.49.8](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.7...cua-driver-rs-v0.49.8) (2026-11-14)


### Bug Fixes

* **cua-driver:** refuse macOS background clicks under the app's own popup ([#7669](https://github.com/trycua/cua/issues/7669)) ([12fe80c](https://github.com/trycua/cua/commit/12fe80c84c9a5e76ac317f6386d48a693a1e9d54))

## [0.49.7](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.6...cua-driver-rs-v0.49.7) (2026-11-13)


### Bug Fixes

* **cua-driver:** pin before AX double-click pulse ([#7659](https://github.com/trycua/cua/issues/7659)) ([d6a5c4f](https://github.com/trycua/cua/commit/d6a5c4f9efab5607c7c5632066be9054c84769d5))

## [0.49.6](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.5...cua-driver-rs-v0.49.6) (2026-11-13)


### Bug Fixes

* **cua-driver:** report the macOS keyboard route as window-addressed keys are gated ([#7653](https://github.com/trycua/cua/issues/7653)) ([892bfdc](https://github.com/trycua/cua/commit/892bfdc1481de87d381a9eb0fbb178e158261133))

## [0.49.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.4...cua-driver-rs-v0.49.5) (2026-11-13)


### Bug Fixes

* **cua-driver:** do not move Windows windows off their virtual desktop (re-land of [#5782](https://github.com/trycua/cua/issues/5782)) ([#7644](https://github.com/trycua/cua/issues/7644)) ([4665ba1](https://github.com/trycua/cua/commit/4665ba1e5549e36278ed36741eaf778ff64466cc))
* **cua-driver:** list no tools when a policy layer fails to load ([#7647](https://github.com/trycua/cua/issues/7647)) ([33767af](https://github.com/trycua/cua/commit/33767af439575a41a2a23e30acfdf33311c4a843))
* **cua-driver:** release the memory of every macOS screenshot ([#7549](https://github.com/trycua/cua/issues/7549)) ([1f037e4](https://github.com/trycua/cua/commit/1f037e43972dc7b1ff1935bd9f3f4eaa63532e25))
* **cua-driver:** start the Windows daemon's PowerShell and cmd children without a console window ([#6757](https://github.com/trycua/cua/issues/6757)) ([6742beb](https://github.com/trycua/cua/commit/6742beb38fdb9aed27bf2616532d393d01610088))
* **cua-driver:** Windows consent matcher skips other native bubbles ([#7378](https://github.com/trycua/cua/issues/7378)) ([d55e5e4](https://github.com/trycua/cua/commit/d55e5e4f91cfef741a7dd1c6f8b2f854732670d5))

## [0.49.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.3...cua-driver-rs-v0.49.4) (2026-11-13)


### Bug Fixes

* **cua-driver:** let Windows ffmpeg finish shutdown and stop shimmed encoders ([#7628](https://github.com/trycua/cua/issues/7628)) ([6380b25](https://github.com/trycua/cua/commit/6380b253745b3eef976c57e6bc283943f4487086))

## [0.49.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.2...cua-driver-rs-v0.49.3) (2026-11-13)


### Bug Fixes

* **cua-driver:** uninstall-local stops app-bundle daemons and removes release markers ([#7615](https://github.com/trycua/cua/issues/7615)) ([b9ed6ae](https://github.com/trycua/cua/commit/b9ed6ae9f755ce69ac24be35b04be869ae5ad259))

## [0.49.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.1...cua-driver-rs-v0.49.2) (2026-11-13)


### Bug Fixes

* **cua-driver:** cover foreground typing into a minimized Screen Sharing window ([#7594](https://github.com/trycua/cua/issues/7594)) ([670e6fc](https://github.com/trycua/cua/commit/670e6fc01797bddc5a19c9a414e8585446fc2e28)), closes [#3201](https://github.com/trycua/cua/issues/3201)
* **cua-driver:** make Linux browser prepare language independent ([#7587](https://github.com/trycua/cua/issues/7587)) ([f95ca03](https://github.com/trycua/cua/commit/f95ca03fa24251c0ad7699145dab4d46ba226246))

## [0.49.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.49.0...cua-driver-rs-v0.49.1) (2026-11-13)


### Bug Fixes

* **cua-driver:** capture the Linux desktop on rootless Xwayland instead of failing with GetImage BadMatch ([#7580](https://github.com/trycua/cua/issues/7580)) ([606a66e](https://github.com/trycua/cua/commit/606a66ed13710e19a55798e2c66906c1e34b3592))

## [0.49.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.48.0...cua-driver-rs-v0.49.0) (2026-11-13)


### Features

* **cua-driver:** refusals say what will work instead ([#7539](https://github.com/trycua/cua/issues/7539)) ([63c5eca](https://github.com/trycua/cua/commit/63c5eca8b4d05cf40f7c039c75d760f8fcddc9de))


### Bug Fixes

* **cua-driver:** place the session cursor for desktop-scope keyboard actions ([#7527](https://github.com/trycua/cua/issues/7527)) ([a16e8b6](https://github.com/trycua/cua/commit/a16e8b6a1471085462350ccce02919fcff24bab8))
* **cua-driver:** read hidden Chromium windows as they are now ([#7561](https://github.com/trycua/cua/issues/7561)) ([5debb0d](https://github.com/trycua/cua/commit/5debb0dc570ca8f3002da53c602e4bafa083bf51))

## [0.48.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.24...cua-driver-rs-v0.48.0) (2026-11-13)


### ⚠ BREAKING CHANGES

* **cua-driver:** removed the `escalate_session` and `get_session_state` MCP tools and SDK methods, the `EscalateSessionInput`, `GetSessionStateInput` and `EscalationReason` types, the `escalation_reason` and `escalation_detail` fields of the `start_session` result, the `experimental_pip` and `experimental_pip_geometry` config keys, and the picture-in-picture preview window.

### Features

* **cua-driver:** remove picture-in-picture preview and deprecated session tools ([#7481](https://github.com/trycua/cua/issues/7481)) ([d2fb9e2](https://github.com/trycua/cua/commit/d2fb9e24f0fdf2673aa89911b859bd2661311c14))


### Bug Fixes

* **cua-driver:** do not strip proc-macro dylibs in release builds ([#7540](https://github.com/trycua/cua/issues/7540)) ([8837363](https://github.com/trycua/cua/commit/8837363d65a36292c7692b5c9c37e77d44e9326d))
* **cua-driver:** restore Windows web harness e2e coverage ([#7537](https://github.com/trycua/cua/issues/7537)) ([362d4b7](https://github.com/trycua/cua/commit/362d4b77d18096051e7ed9d033cecb0a3b9bff2a))
* **cua-driver:** run_steps takes its window from element tokens and accepts flat step arguments ([#7553](https://github.com/trycua/cua/issues/7553)) ([782ace9](https://github.com/trycua/cua/commit/782ace90be1d58e8de31249c48a821742c8588fa))

## [0.47.24](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.23...cua-driver-rs-v0.47.24) (2026-11-12)


### Bug Fixes

* **cua-driver:** require every native input tool to publish the action result ([#7507](https://github.com/trycua/cua/issues/7507)) ([01596ff](https://github.com/trycua/cua/commit/01596ffcbac5335013480da62ed317411c5a2ce3)), closes [#2885](https://github.com/trycua/cua/issues/2885)

## [0.47.23](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.22...cua-driver-rs-v0.47.23) (2026-11-12)


### Bug Fixes

* **cua-driver:** classify trusted browser_click effects with target readback ([#7499](https://github.com/trycua/cua/issues/7499)) ([d17e70f](https://github.com/trycua/cua/commit/d17e70f5fb79385f03e02165042e22b1c2b08090))
* **cua-driver:** declare each platform's accepted browser defaults ([#7504](https://github.com/trycua/cua/issues/7504)) ([52306ab](https://github.com/trycua/cua/commit/52306ab4517bba9eb3c2a2edb258471eedd69d46)), closes [#2884](https://github.com/trycua/cua/issues/2884)

## [0.47.22](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.21...cua-driver-rs-v0.47.22) (2026-11-12)


### Bug Fixes

* **cua-driver:** start the GTK3 disabled-control case's behavioral video ([#7498](https://github.com/trycua/cua/issues/7498)) ([c5a3022](https://github.com/trycua/cua/commit/c5a3022e4ba3298a2801bd59befc3d5fc532e8ee)), closes [#7487](https://github.com/trycua/cua/issues/7487)

## [0.47.21](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.20...cua-driver-rs-v0.47.21) (2026-11-12)


### Bug Fixes

* **cua-driver:** retry release downloads for two minutes past a CDN outage ([#7490](https://github.com/trycua/cua/issues/7490)) ([f14e6cc](https://github.com/trycua/cua/commit/f14e6cc2a137c65376eb10565cedca28083c17ed))

## [0.47.20](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.19...cua-driver-rs-v0.47.20) (2026-11-12)


### Bug Fixes

* **cua-driver:** deprecate Computer History, removal after 26 Nov 2026 ([#7478](https://github.com/trycua/cua/issues/7478)) ([0b6922b](https://github.com/trycua/cua/commit/0b6922bad2363be5215c9e527307c2ff6657b3be))
* **cua-driver:** index disabled Linux and Windows controls and report enabled: false ([#7469](https://github.com/trycua/cua/issues/7469)) ([8419740](https://github.com/trycua/cua/commit/841974073db20f11b259166e81aa5c2509e6b423))
* **cua-driver:** render macOS cursors on every display and remove all action marks ([#7458](https://github.com/trycua/cua/issues/7458)) ([8fb8d67](https://github.com/trycua/cua/commit/8fb8d67e3bdecd3b030298c945929efe4f02cb77))
* **cua-driver:** show when direct capture was last verified in permissions status ([#7480](https://github.com/trycua/cua/issues/7480)) ([8dba7a5](https://github.com/trycua/cua/commit/8dba7a5d1bd031ef3e313f9855aba2637b37d9cf)), closes [#2881](https://github.com/trycua/cua/issues/2881)

## [0.47.19](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.18...cua-driver-rs-v0.47.19) (2026-11-12)


### Bug Fixes

* **cua-driver:** load libxkbcommon's 1.0 text functions at run time so the driver starts on Ubuntu 20.04 ([#6498](https://github.com/trycua/cua/issues/6498)) ([b9e38d1](https://github.com/trycua/cua/commit/b9e38d1ac1eb9e5683e0b7394ecf50b360da2881))

## [0.47.18](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.17...cua-driver-rs-v0.47.18) (2026-11-12)


### Bug Fixes

* **hyprland-plugin:** list [omarchy] first in the omarchy-edge requalify channel ([#7442](https://github.com/trycua/cua/issues/7442)) ([377b0fe](https://github.com/trycua/cua/commit/377b0fee21559d770bbb7fe6a772de2a7611a371))

## [0.47.17](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.16...cua-driver-rs-v0.47.17) (2026-11-12)


### Bug Fixes

* **cua-driver:** accept delivery_mode on invoke_menu so foreground menus work on Linux ([#7423](https://github.com/trycua/cua/issues/7423)) ([ac72070](https://github.com/trycua/cua/commit/ac720702eb9790eee69188490b54a4175494040d))

## [0.47.16](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.15...cua-driver-rs-v0.47.16) (2026-11-12)


### Bug Fixes

* **cua-driver:** Linux hit test picks the GTK3 overlay drawn on top ([#7400](https://github.com/trycua/cua/issues/7400)) ([7dbc78d](https://github.com/trycua/cua/commit/7dbc78d1e7d70e86befa45a2f09e33cc3c9b9b59))

## [0.47.15](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.14...cua-driver-rs-v0.47.15) (2026-11-12)


### Bug Fixes

* **cua-driver:** pass delivery_mode foreground in the GTK3 invoke_menu foreground harness ([#7401](https://github.com/trycua/cua/issues/7401)) ([36351a6](https://github.com/trycua/cua/commit/36351a6648d33d14c8b80b9814f911d5e9206a8c))
* **cua-driver:** submit a macOS single-line field with its own Return on background type_text ([#7352](https://github.com/trycua/cua/issues/7352)) ([3310229](https://github.com/trycua/cua/commit/33102290344d40c8d30bebf5100aac609bee030b))

## [0.47.14](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.13...cua-driver-rs-v0.47.14) (2026-11-11)


### Bug Fixes

* **cua-driver:** Hyprland plugin kit for 0.57 (Omarchy edge) ([#7390](https://github.com/trycua/cua/issues/7390)) ([9e7256b](https://github.com/trycua/cua/commit/9e7256bfbb5ded8dc800484e43846b2df938af6d))
* **cua-driver:** keep isolated macOS browsers off the login keychain and stop launch loops ([#7383](https://github.com/trycua/cua/issues/7383)) ([64d8739](https://github.com/trycua/cua/commit/64d873975f68382cdcc5829819fbbd15ac45d159))
* **cua-driver:** Linux background invoke_menu never opens a menu, so the user's typing is kept ([#7371](https://github.com/trycua/cua/issues/7371)) ([#7386](https://github.com/trycua/cua/issues/7386)) ([267f492](https://github.com/trycua/cua/commit/267f49229381b099e53253411435a1a84682a15c))
* **cua-driver:** Linux X11 background hotkey to an inactive Qt window fires or refuses ([#7370](https://github.com/trycua/cua/issues/7370)) ([#7388](https://github.com/trycua/cua/issues/7388)) ([a2a2fd6](https://github.com/trycua/cua/commit/a2a2fd648faf1cf2d9e9f1f461e629a1741c182c))
* **cua-driver:** Linux X11 background scroll on Qt moves the list or refuses ([#7369](https://github.com/trycua/cua/issues/7369)) ([#7387](https://github.com/trycua/cua/issues/7387)) ([21da4d1](https://github.com/trycua/cua/commit/21da4d18b501f4d4782b79c0a65e6fd56f8eabb6))
* **cua-driver:** release actions at the native arrival under floor cursor timings ([#7373](https://github.com/trycua/cua/issues/7373)) ([18781e2](https://github.com/trycua/cua/commit/18781e212f6076e2a00d692528376df18883418c))

## [0.47.13](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.12...cua-driver-rs-v0.47.13) (2026-11-11)


### Bug Fixes

* **hyprland-plugin:** record released sources pinned to another Hyprland as unsupported ([#6561](https://github.com/trycua/cua/issues/6561)) ([c0d3b91](https://github.com/trycua/cua/commit/c0d3b919fc4621b494353e5a594cd36cd4e125f0))

## [0.47.12](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.11...cua-driver-rs-v0.47.12) (2026-11-11)


### Bug Fixes

* **cua-driver:** keep trusting GNOME Shell and KWin after an update replaces their binary ([#5370](https://github.com/trycua/cua/issues/5370)) ([f9a2768](https://github.com/trycua/cua/commit/f9a2768c3d7eda97dc9a6e462415759e84d8a61e))

## [0.47.11](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.10...cua-driver-rs-v0.47.11) (2026-11-11)


### Bug Fixes

* **cua-driver:** stamp the window-local point on macOS 27 background drags ([#7372](https://github.com/trycua/cua/issues/7372)) ([a00a44b](https://github.com/trycua/cua/commit/a00a44bb04a7777cd0c65cf0f722e23b1b1790ad))

## [0.47.10](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.9...cua-driver-rs-v0.47.10) (2026-11-11)


### Bug Fixes

* **cua-driver/linux:** never remove XI2 master pairs; pool them instead ([#7358](https://github.com/trycua/cua/issues/7358)) ([e1c2a08](https://github.com/trycua/cua/commit/e1c2a0851a4a41fcae2e359ec5f8f956d3f5f950)), closes [#7325](https://github.com/trycua/cua/issues/7325)

## [0.47.9](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.8...cua-driver-rs-v0.47.9) (2026-11-11)


### Bug Fixes

* **cua-driver:** refuse input to macOS security and consent prompts ([#7338](https://github.com/trycua/cua/issues/7338)) ([e13f432](https://github.com/trycua/cua/commit/e13f4321350c9114eaff0d34e2fb88b6afd5f3e0))

## [0.47.8](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.7...cua-driver-rs-v0.47.8) (2026-11-11)


### Bug Fixes

* **cua-driver:** on Linux, set_value refuses an option on a combo box that lists none ([#7345](https://github.com/trycua/cua/issues/7345)) ([642c6d9](https://github.com/trycua/cua/commit/642c6d9ac9fad0568a1fb12a64dcee4daa4559c7))


### Performance Improvements

* **cua-driver:** strip symbols and fat LTO for release builds ([#7316](https://github.com/trycua/cua/issues/7316)) ([865c7bc](https://github.com/trycua/cua/commit/865c7bcd63488e7fdbbd31809065004ae9da1f49))

## [0.47.7](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.6...cua-driver-rs-v0.47.7) (2026-11-11)


### Bug Fixes

* **cua-driver:** hover background Hyprland apps through the agent seat ([#7319](https://github.com/trycua/cua/issues/7319)) ([252bdbf](https://github.com/trycua/cua/commit/252bdbf8011c97adfa08ebbdf5fd05a796ad81bb))

## [0.47.6](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.5...cua-driver-rs-v0.47.6) (2026-11-11)


### Bug Fixes

* **hyprland-plugin:** upstream Omarchy's IME popup guard and text-chord typing check ([#7320](https://github.com/trycua/cua/issues/7320)) ([1a39968](https://github.com/trycua/cua/commit/1a39968f433e49cefcf8f69fd8c35b25d412a54a))

## [0.47.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.4...cua-driver-rs-v0.47.5) (2026-11-10)


### Bug Fixes

* **cua-driver:** list windows when Hyprland omits a workspace id (from [#6268](https://github.com/trycua/cua/issues/6268)) ([#7305](https://github.com/trycua/cua/issues/7305)) ([caaa8ac](https://github.com/trycua/cua/commit/caaa8acb5817c613d24b2beca9abe20b5f9253e8))

## [0.47.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.3...cua-driver-rs-v0.47.4) (2026-11-10)


### Bug Fixes

* **cua-driver:** unblock Cua Driver and cua SDK releases (X11 pixel click, SDK feed checkout, installer bump) ([#7265](https://github.com/trycua/cua/issues/7265)) ([d9d430b](https://github.com/trycua/cua/commit/d9d430bf52ef17c34adb081e42d7684ee739dc88))

## [0.47.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.2...cua-driver-rs-v0.47.3) (2026-11-10)


### Bug Fixes

* **cua-driver:** Linux X11 foreground gestures, right_click and set_value give the focus back ([#7254](https://github.com/trycua/cua/issues/7254)) ([802cf58](https://github.com/trycua/cua/commit/802cf587ebb5412fed6f69838df8c4adadfee6a5))
* **cua-driver:** tell a live macOS app AppKit has not reported yet from an exited one in bring_to_front (CUA-3617) ([#7260](https://github.com/trycua/cua/issues/7260)) ([7ab7fe8](https://github.com/trycua/cua/commit/7ab7fe8bc1cd0e0801622077077d5ca119a2378a))

## [0.47.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.1...cua-driver-rs-v0.47.2) (2026-11-10)


### Bug Fixes

* **cua-driver:** rebuild the X11 overlay window when a compositor starts or stops ([#7217](https://github.com/trycua/cua/issues/7217)) ([78c6ecd](https://github.com/trycua/cua/commit/78c6ecd296abbc5d49814e5338fdb86efd5b3e7c))

## [0.47.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.47.0...cua-driver-rs-v0.47.1) (2026-11-10)


### Bug Fixes

* **cua-driver:** keep one fake WM in the Linux own-dialog focus test ([#7204](https://github.com/trycua/cua/issues/7204)) ([70ee3f5](https://github.com/trycua/cua/commit/70ee3f58cda0e8316dbdbfc9bbb3e6d3970abc43))
* **hyprland-plugin:** smoke-test the released Cua Driver in the requalification session (CUA-3992) ([#7206](https://github.com/trycua/cua/issues/7206)) ([91d5f41](https://github.com/trycua/cua/commit/91d5f4134ec63b74adff4b61310c28eca826513c))

## [0.47.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.46.3...cua-driver-rs-v0.47.0) (2026-11-10)


### Features

* **cua-driver:** connect --replace switches an agent from another Cua Driver ([#7190](https://github.com/trycua/cua/issues/7190)) ([e15e9dd](https://github.com/trycua/cua/commit/e15e9dd47cdc970e7cbed5fec87e377c28ddae0f))


### Bug Fixes

* **cua-driver:** name the AXWindows read error in ax_window_unresolved ([#7192](https://github.com/trycua/cua/issues/7192)) ([0365501](https://github.com/trycua/cua/commit/0365501c94dd325bec93c3b40c51150d311ea1bf))

## [0.46.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.46.2...cua-driver-rs-v0.46.3) (2026-11-10)


### Bug Fixes

* **cua-driver:** release session labels when their owner transport closes ([#7083](https://github.com/trycua/cua/issues/7083)) ([a42beba](https://github.com/trycua/cua/commit/a42bebad9750217a059d849c691972baf2ec7a51))

## [0.46.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.46.1...cua-driver-rs-v0.46.2) (2026-11-10)


### Bug Fixes

* **cua-driver:** connect says when an agent uses another Cua Driver ([#7165](https://github.com/trycua/cua/issues/7165)) ([18daa98](https://github.com/trycua/cua/commit/18daa98ad304a35802981281adc55a82bb4c3d77))
* **cua-driver:** deliver a background left click on a Chromium control on Linux X11 ([#7157](https://github.com/trycua/cua/issues/7157)) ([7ce38f7](https://github.com/trycua/cua/commit/7ce38f70bb2d60fd173561f45895172662e13dc8))
* **cua-driver:** Linux foreground press_key, hotkey and click give the focus back ([#7164](https://github.com/trycua/cua/issues/7164)) ([7bdd2b4](https://github.com/trycua/cua/commit/7bdd2b44a7cc7adde73e076540f53d926a5bb3c4))

## [0.46.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.46.0...cua-driver-rs-v0.46.1) (2026-11-10)


### Bug Fixes

* **cua-driver:** the driver inside Cua Spaces leaves updates to the app ([#7153](https://github.com/trycua/cua/issues/7153)) ([0f39fa3](https://github.com/trycua/cua/commit/0f39fa3f63b0536ec6fcf952875f8e8dc0030744))

## [0.46.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.45.4...cua-driver-rs-v0.46.0) (2026-11-09)


### Features

* **cua-driver:** formally-verify-cua-driver skill and TLA+ models for the driver's state machines ([#7035](https://github.com/trycua/cua/issues/7035)) ([a6b4b30](https://github.com/trycua/cua/commit/a6b4b307e5524d4d0c695712ea038c19e8273638))


### Bug Fixes

* **cua-driver:** an invoke_menu worker keeps its pid lease and the desktop lane until it returns ([#7039](https://github.com/trycua/cua/issues/7039)) ([02e4aa0](https://github.com/trycua/cua/commit/02e4aa0bb947d04b9806d1b9a595c593069dafea))

## [0.45.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.45.3...cua-driver-rs-v0.45.4) (2026-11-09)


### Bug Fixes

* **cua-driver:** route macOS element-token middle clicks to the target window ([#7074](https://github.com/trycua/cua/issues/7074)) ([4c5793f](https://github.com/trycua/cua/commit/4c5793faf8d83d52a2a33b82fba21908453dd25a))

## [0.45.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.45.2...cua-driver-rs-v0.45.3) (2026-11-09)


### Bug Fixes

* **cua-driver:** wait for the child's exec in the NO_AT_BRIDGE test ([#7080](https://github.com/trycua/cua/issues/7080)) ([5cd6bd5](https://github.com/trycua/cua/commit/5cd6bd5d2d6a24b46bd61a30103a6133a6c932a7))

## [0.45.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.45.1...cua-driver-rs-v0.45.2) (2026-11-09)


### Bug Fixes

* **cua-driver:** report the KWin capture switch and desktop entry as KWin reads them ([#7042](https://github.com/trycua/cua/issues/7042)) ([566df43](https://github.com/trycua/cua/commit/566df437c5d833b51d9b1940f2e6e31ffcca2946))
* **cua-driver:** wait for a foreground-activated macOS control to report enabled ([#7041](https://github.com/trycua/cua/issues/7041)) ([29a630e](https://github.com/trycua/cua/commit/29a630ec84f1e3eb70d3d9c3b29a03309309000c))
* **platform-macos:** spawn owned-discovery fixture with only its named listeners ([#7048](https://github.com/trycua/cua/issues/7048)) ([29d881e](https://github.com/trycua/cua/commit/29d881e99e676dcd5932a8893e5ca691d597b735))

## [0.45.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.45.0...cua-driver-rs-v0.45.1) (2026-11-08)


### Bug Fixes

* **cua-driver:** classify the Linux desktop once and read foreground restore from one table ([#6982](https://github.com/trycua/cua/issues/6982)) ([2506d9d](https://github.com/trycua/cua/commit/2506d9dd25e784389f15fcda6739c2b87c04fb19))

## [0.45.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.44.2...cua-driver-rs-v0.45.0) (2026-11-08)


### Features

* **cua-driver:** nudge to batch after the second action, with a ready run_steps call ([#6921](https://github.com/trycua/cua/issues/6921)) ([7f81b8b](https://github.com/trycua/cua/commit/7f81b8b270e0742432689764a08efaba051e4fbe))

## [0.44.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.44.1...cua-driver-rs-v0.44.2) (2026-11-08)


### Bug Fixes

* **cua-driver:** stop Windows stub registry panicking off Windows ([#7011](https://github.com/trycua/cua/issues/7011)) ([e142191](https://github.com/trycua/cua/commit/e142191254c9871ca8f29ba24eb4294829223c4c))

## [0.44.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.44.0...cua-driver-rs-v0.44.1) (2026-11-08)


### Bug Fixes

* **cua-driver:** keep Linux action abandonment in one ActionPhase ([#6968](https://github.com/trycua/cua/issues/6968)) ([da8e73b](https://github.com/trycua/cua/commit/da8e73b9cea4f5e4c34bbc37b40005c78161632b))
* **cua-driver:** skip a background invoke_menu press after its call is cancelled ([#6953](https://github.com/trycua/cua/issues/6953)) ([6a0b069](https://github.com/trycua/cua/commit/6a0b069a7301eebee0a86876287c949ab0d260c9))
* **platform-macos:** run bring_to_front activation off the async worker ([#6980](https://github.com/trycua/cua/issues/6980)) ([1252201](https://github.com/trycua/cua/commit/12522016d0a94f5c84f4081cfdfdc233900efa64))

## [0.44.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.43.2...cua-driver-rs-v0.44.0) (2026-11-08)


### Features

* **cua-driver:** capture the KWin desktop through ScreenShot2 behind kwin-capture ([#6890](https://github.com/trycua/cua/issues/6890)) ([5399b7b](https://github.com/trycua/cua/commit/5399b7b83de61e91fcf9183393f72ca93d238f05))
* **cua-driver:** write the KWin desktop entry for the install that owns the CLI ([#6836](https://github.com/trycua/cua/issues/6836)) ([c91446f](https://github.com/trycua/cua/commit/c91446ff5c8bc9478a1e7e65e8fbb5bbadd6a244))


### Bug Fixes

* **cua-driver:** call Text Input Sources only with the thread affinity macOS requires (CUA-3763) ([#6939](https://github.com/trycua/cua/issues/6939)) ([76bad3c](https://github.com/trycua/cua/commit/76bad3ce512f1ff8123d1b0cbca6ad630cf9993d))
* **cua-driver:** clear portal-input clippy lints in platform-linux ([#6940](https://github.com/trycua/cua/issues/6940)) ([4d148ba](https://github.com/trycua/cua/commit/4d148ba45fa30629e7e41139252649fe208efe30))
* **cua-driver:** cover foreground activation enabling a macOS AppKit control ([#6947](https://github.com/trycua/cua/issues/6947)) ([a90b916](https://github.com/trycua/cua/commit/a90b916a5f136eafdc6cf314326768b1587567c1))
* **cua-driver:** name the dialog that blocks keys and how to reach a spreadsheet cell (CUA-3763) ([#6937](https://github.com/trycua/cua/issues/6937)) ([33116fc](https://github.com/trycua/cua/commit/33116fccee2520d410385f372057cf2bf9988a69))
* **cua-driver:** renumber Linux list_windows z_index after its filters ([#6938](https://github.com/trycua/cua/issues/6938)) ([5eafcfd](https://github.com/trycua/cua/commit/5eafcfd14179d66a365decbbd2291275ed32065e))
* **cua-driver:** report macOS opened-window identity per action ([#6928](https://github.com/trycua/cua/issues/6928)) ([62530d9](https://github.com/trycua/cua/commit/62530d915b2e7c191f88a8555643621b25d93b25))
* **cua-driver:** type exact text on the active keyboard layout or refuse it ([#6827](https://github.com/trycua/cua/issues/6827)) ([8edcf3a](https://github.com/trycua/cua/commit/8edcf3a50c84da1c20697e79b575e3a3eeb59c67))

## [0.43.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.43.1...cua-driver-rs-v0.43.2) (2026-11-08)


### Bug Fixes

* **cua-driver:** name the no-window case in turn evidence (fixes Linux release gate) ([#6839](https://github.com/trycua/cua/issues/6839)) ([f365b53](https://github.com/trycua/cua/commit/f365b53b0a14c3995b0a00d2ae63f204ead7d531))
* **cua-driver:** retry perception resolve after extension lock contention ([#6844](https://github.com/trycua/cua/issues/6844)) ([3c29dc5](https://github.com/trycua/cua/commit/3c29dc5870b880d208ea3bdc2457e253416717fa))
* **cua-driver:** sweep orphaned extension staging and clean it on every refusal ([#6845](https://github.com/trycua/cua/issues/6845)) ([85d75c1](https://github.com/trycua/cua/commit/85d75c16899c5da49a4f54de39e26eb5058dc709))


### Performance Improvements

* **cua-driver:** batch macOS type_text key events and stop polling a field that never changes ([#6884](https://github.com/trycua/cua/issues/6884)) ([7d4d5a0](https://github.com/trycua/cua/commit/7d4d5a0407ebbcda20696f6c82035dab391e2d14))
* **cua-driver:** batch type_text key events on Windows and Linux ([#6892](https://github.com/trycua/cua/issues/6892)) ([64aec78](https://github.com/trycua/cua/commit/64aec785908dbe83f46ea8a8e775c47f4765b5db))

## [0.43.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.43.0...cua-driver-rs-v0.43.1) (2026-11-07)


### Bug Fixes

* **cua-driver:** an AX press on a web textarea now takes DOM focus (CUA-3763) ([#6909](https://github.com/trycua/cua/issues/6909)) ([eefa210](https://github.com/trycua/cua/commit/eefa2104df2b0757b80b57599997a74d4fa7d50b))

## [0.43.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.42.4...cua-driver-rs-v0.43.0) (2026-11-07)


### Features

* **cua-driver:** expose macOS search field identity attributes ([#6893](https://github.com/trycua/cua/issues/6893)) ([e298a4f](https://github.com/trycua/cua/commit/e298a4f0bc0f339665946401b24004d124591dbe))

## [0.42.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.42.3...cua-driver-rs-v0.42.4) (2026-11-07)


### Bug Fixes

* **cua-driver:** give KWin windows exact bounds, stacking, capture and bring_to_front ([#6820](https://github.com/trycua/cua/issues/6820)) ([5ee57ab](https://github.com/trycua/cua/commit/5ee57ab5bba333f33e48df787b77d997cc1e8019))
* **cua-driver:** refuse an ambiguous AT-SPI editable pick on Linux ([#6887](https://github.com/trycua/cua/issues/6887)) ([16616ba](https://github.com/trycua/cua/commit/16616bacc0477cd8884d49272623b3da9f6c22ee))


### Performance Improvements

* **cua-driver:** capture PiP frames off the request path ([#6885](https://github.com/trycua/cua/issues/6885)) ([7feb9ee](https://github.com/trycua/cua/commit/7feb9ee4e4ce9702b872f64fe77ef9825e191b7a))
* **cua-driver:** capture the macOS desktop with captureImage(in:) when there is no overlay to leave out ([#6881](https://github.com/trycua/cua/issues/6881)) ([d58e7aa](https://github.com/trycua/cua/commit/d58e7aaed0f6c6a4c363124bdfba9fa3aba2e4aa))
* **cua-driver:** identify apps without spawning ps or listing every process ([#6879](https://github.com/trycua/cua/issues/6879)) ([1759af2](https://github.com/trycua/cua/commit/1759af24ec84685269529425ac42e5de964adf85))
* **cua-driver:** look up one window by id instead of enumerating all ([#6882](https://github.com/trycua/cua/issues/6882)) ([02df6a0](https://github.com/trycua/cua/commit/02df6a000ff6edc7f04c3ba424489769d181aab3))
* **cua-driver:** memoize the installed-app scan behind a root-mtime key ([#6883](https://github.com/trycua/cua/issues/6883)) ([7a221f6](https://github.com/trycua/cua/commit/7a221f618ab2d9428559ed23d17a7b8770aa4216))
* **cua-driver:** poll AXWebArea stabilization instead of sleeping 500ms on Chromium AX wake ([#6880](https://github.com/trycua/cua/issues/6880)) ([5a95301](https://github.com/trycua/cua/commit/5a9530166836300cca8b4813de95ca61d0a85adf))
* **cua-driver:** read each AX node in one batched round trip ([#6878](https://github.com/trycua/cua/issues/6878)) ([6054a72](https://github.com/trycua/cua/commit/6054a728d83accff23cf7034d1ac567e715d5b71))
* **cua-driver:** run health checks concurrently ([#6886](https://github.com/trycua/cua/issues/6886)) ([78a962b](https://github.com/trycua/cua/commit/78a962bf6087522471129845b603c9d8b289b8c3))
* **cua-driver:** wait for web focus instead of a fixed 800 ms, and add mouse pacing knobs ([#6889](https://github.com/trycua/cua/issues/6889)) ([03139f5](https://github.com/trycua/cua/commit/03139f54a10e61e1c3d7ed4f2885584faca8b24a))

## [0.42.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.42.2...cua-driver-rs-v0.42.3) (2026-11-07)


### Bug Fixes

* **cua-driver:** leave time for non-ASCII text after a walk in a big app ([#6851](https://github.com/trycua/cua/issues/6851)) ([9f8c7cd](https://github.com/trycua/cua/commit/9f8c7cdfa24c9ed93192f41cabd00d7546eba150))
* **cua-driver:** say which toolkits read InsertText's length as bytes ([#6848](https://github.com/trycua/cua/issues/6848)) ([781af7d](https://github.com/trycua/cua/commit/781af7d800232ca12d2d6b13fde1864309b1f5e8))

## [0.42.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.42.1...cua-driver-rs-v0.42.2) (2026-11-07)


### Bug Fixes

* **spaces:** every agent message is appended to the thread, child Spaces work from inside a Space, and child agents show in the chat ([#6733](https://github.com/trycua/cua/issues/6733)) ([515371a](https://github.com/trycua/cua/commit/515371a48a616aea3bba5f0ea13e0863c8a26041))

## [0.42.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.42.0...cua-driver-rs-v0.42.1) (2026-11-07)


### Bug Fixes

* **cua-driver:** read backup publisher trust when its commit was interrupted ([#6835](https://github.com/trycua/cua/issues/6835)) ([96f7f52](https://github.com/trycua/cua/commit/96f7f522b3d668d238f142358a6041181d858421))

## [0.42.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.41.5...cua-driver-rs-v0.42.0) (2026-11-07)


### Features

* **cua-driver:** connect Claude Code, Codex and Cursor during install (CUA-3660) ([#6763](https://github.com/trycua/cua/issues/6763)) ([1b0ecb8](https://github.com/trycua/cua/commit/1b0ecb8f26d4428ec5cad4d8007eb9a0efc299ff))

## [0.41.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.41.4...cua-driver-rs-v0.41.5) (2026-11-07)


### Bug Fixes

* **cua-driver:** stop cutting off non-ASCII text typed into GTK3 and Qt fields ([#6829](https://github.com/trycua/cua/issues/6829)) ([6957956](https://github.com/trycua/cua/commit/69579562351a7b8c047fce4be06de0872eb4c8ba))

## [0.41.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.41.3...cua-driver-rs-v0.41.4) (2026-11-07)


### Bug Fixes

* **cua-driver:** accept RPC_E_CHANGED_MODE when UIA walks initialise COM ([#6812](https://github.com/trycua/cua/issues/6812)) ([56d7f12](https://github.com/trycua/cua/commit/56d7f12f273e3383e30db30e90a20fb8ec8dade8))
* **cua-driver:** drop needless return in selftest permissions fallback ([#6813](https://github.com/trycua/cua/issues/6813)) ([440c3bf](https://github.com/trycua/cua/commit/440c3bf10cabaf67b4f65058ae3939785bada44d))
* **cua-driver:** find a pid's window on Wayland and name NO_AT_BRIDGE when it hides one ([#6822](https://github.com/trycua/cua/issues/6822)) ([83a60bd](https://github.com/trycua/cua/commit/83a60bd1dd9165f822f89a2ec6a8847832ac0a10))
* **cua-driver:** use KWin's logical desktop frame for capture and input ([#6821](https://github.com/trycua/cua/issues/6821)) ([17ec649](https://github.com/trycua/cua/commit/17ec6492109166ebe7f7b38b02b333648c98d3eb))

## [0.41.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.41.2...cua-driver-rs-v0.41.3) (2026-11-07)


### Bug Fixes

* **cua-driver:** admit per-pid state-capture workers in one critical section ([#6807](https://github.com/trycua/cua/issues/6807)) ([59c2fa6](https://github.com/trycua/cua/commit/59c2fa67f96bc76e05d1bf9f550f5cfc45519a1e))
* **cua-driver:** commit or roll back browser setup explicitly ([#6808](https://github.com/trycua/cua/issues/6808)) ([169a6c6](https://github.com/trycua/cua/commit/169a6c6c5ffdfb8d5d9a3f58d392240de9590708))
* **cua-driver:** hold every tool route on runtime admission while permissions are pending ([#6802](https://github.com/trycua/cua/issues/6802)) ([62806db](https://github.com/trycua/cua/commit/62806db62d1886787f7b4133d64d33b641fc26f1))
* **cua-driver:** one macOS focus arbiter decides every activation undo ([#6803](https://github.com/trycua/cua/issues/6803)) ([14ae717](https://github.com/trycua/cua/commit/14ae717630ae3fb12eed3be3da0755d1fbb04f0e))
* **cua-driver:** report a timed-out capture worker to the next caller ([#6809](https://github.com/trycua/cua/issues/6809)) ([85f9187](https://github.com/trycua/cua/commit/85f9187d0c04c9cc82ff805eb0c753714e069c31))

## [0.41.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.41.1...cua-driver-rs-v0.41.2) (2026-11-07)


### Bug Fixes

* **cua-driver:** finalize the previous recording when a new one starts ([#6794](https://github.com/trycua/cua/issues/6794)) ([5e2cb47](https://github.com/trycua/cua/commit/5e2cb4714749e123de5f23300ef27183642df4b0))

## [0.41.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.41.0...cua-driver-rs-v0.41.1) (2026-11-07)


### Bug Fixes

* **cua-driver:** keep a session's last use on its lifecycle record ([#6773](https://github.com/trycua/cua/issues/6773)) ([94e3d18](https://github.com/trycua/cua/commit/94e3d186262431c30cdf0891231eeee55909398e))
* **cua-driver:** restore the Windows foreground only after typed input drained ([#6779](https://github.com/trycua/cua/issues/6779)) ([886c9ce](https://github.com/trycua/cua/commit/886c9ce30e02a337f2047d11ac8618cca4001a19))

## [0.41.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.40.6...cua-driver-rs-v0.41.0) (2026-11-06)


### Features

* **cua-driver:** add cua-driver test to check a new install end to end (CUA-3660) ([#6765](https://github.com/trycua/cua/issues/6765)) ([afffae2](https://github.com/trycua/cua/commit/afffae21a76a7ffb56e5c536cdfa2e062d58caa8))


### Bug Fixes

* **cua-driver:** keep a macOS sheet's own id for focus and snapshot scope ([#6758](https://github.com/trycua/cua/issues/6758)) ([ab1d654](https://github.com/trycua/cua/commit/ab1d654a953df77a80583498f5515c2ddae16b4c))
* **cua-driver:** restore the prior X11 foreground after foreground type_text ([#6768](https://github.com/trycua/cua/issues/6768)) ([0358eb2](https://github.com/trycua/cua/commit/0358eb27237ae9a27d3b375268cf129d7926980f))

## [0.40.6](https://github.com/trycua/cua/compare/cua-driver-rs-v0.40.5...cua-driver-rs-v0.40.6) (2026-11-06)


### Bug Fixes

* **cua-driver:** keep idle-end launch ownership only until a terminal end ([#6738](https://github.com/trycua/cua/issues/6738)) ([ec4d973](https://github.com/trycua/cua/commit/ec4d973dbd7eb04d85cde0f157b43c05e1204948))

## [0.40.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.40.4...cua-driver-rs-v0.40.5) (2026-11-06)


### Bug Fixes

* **cua-driver:** keep polling macOS grants after the permissions gate times out ([#6739](https://github.com/trycua/cua/issues/6739)) ([f54add4](https://github.com/trycua/cua/commit/f54add4681c070e81d73982cfae8cd4a10ec61ac))
* **cua-driver:** refuse MCP requests before initialize on HTTP and envelope transports ([#6743](https://github.com/trycua/cua/issues/6743)) ([989941f](https://github.com/trycua/cua/commit/989941fde8a993f286dfbbd72f2a3030b2562983))

## [0.40.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.40.3...cua-driver-rs-v0.40.4) (2026-11-06)


### Bug Fixes

* **cua-driver:** admit any native Wayland app to Hyprland background input ([#6706](https://github.com/trycua/cua/issues/6706)) ([895aec7](https://github.com/trycua/cua/commit/895aec7e51b0409b2b22c958920d52c22b0d2b03))
* **hyprland-plugin:** keep background popups and drags off the user's seat (CUA-3582) ([#6705](https://github.com/trycua/cua/issues/6705)) ([354ed93](https://github.com/trycua/cua/commit/354ed93a5cb0d19dfb41dd01d5d1f91b11726ce4))

## [0.40.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.40.2...cua-driver-rs-v0.40.3) (2026-11-06)


### Bug Fixes

* **cua-driver:** clear platform-linux test-target clippy lints ([#6695](https://github.com/trycua/cua/issues/6695)) ([8232555](https://github.com/trycua/cua/commit/823255524bfa90da7b5222e222d591bc86beb3cf))
* **cua-driver:** re-read AXEnabled after foreground activation on macOS ([#6702](https://github.com/trycua/cua/issues/6702)) ([044f7a7](https://github.com/trycua/cua/commit/044f7a70cc886ea15bdbdc4f8195a2c09e06224e))

## [0.40.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.40.1...cua-driver-rs-v0.40.2) (2026-11-06)


### Bug Fixes

* **cua-driver:** start the composited X11 overlay test's reads once its desktop is on screen ([#6512](https://github.com/trycua/cua/issues/6512)) ([566a4ce](https://github.com/trycua/cua/commit/566a4ce655905c0d28065f4f534e221e92916e24))

## [0.40.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.40.0...cua-driver-rs-v0.40.1) (2026-11-06)


### Bug Fixes

* **cua-driver:** refuse disabled macOS controls on every token writer ([#6503](https://github.com/trycua/cua/issues/6503)) ([6c78994](https://github.com/trycua/cua/commit/6c78994788f46a65f8e772d98106ce3971d1acd4))

## [0.40.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.39.0...cua-driver-rs-v0.40.0) (2026-11-06)


### Features

* **cua-driver:** keep typed secrets out of recordings ([#6333](https://github.com/trycua/cua/issues/6333)) ([69d4280](https://github.com/trycua/cua/commit/69d42802d44546c78318778431a1af827353a7db))


### Bug Fixes

* **cua-driver-core:** derive desktop coordination from the action contract ([#6638](https://github.com/trycua/cua/issues/6638)) ([13fdf9c](https://github.com/trycua/cua/commit/13fdf9cb6a805f3aaa88fe68bdc15e49c3f923cb))
* **cua-driver-core:** gate YAML capability-manifest tests on the yaml feature ([#6627](https://github.com/trycua/cua/issues/6627)) ([3d7d657](https://github.com/trycua/cua/commit/3d7d6573a351a555a6d690e7ca7c5c0f64e71b8f))
* **cua-driver:** bound browser_dialog Page.enable retry by the dialog subscription deadline ([#6643](https://github.com/trycua/cua/issues/6643)) ([c696680](https://github.com/trycua/cua/commit/c69668087c070e57aaf10b5c54af8f57edd3c9eb))
* **cua-driver:** clear a dialog record Chromium no longer shows ([#6514](https://github.com/trycua/cua/issues/6514)) ([6e7e939](https://github.com/trycua/cua/commit/6e7e939d5b05f1bca0cc01a8b1f863a7593c0e49))
* **cua-driver:** clear Rust 1.97 clippy lints in platform-linux ([#6658](https://github.com/trycua/cua/issues/6658)) ([615c76e](https://github.com/trycua/cua/commit/615c76e8a0327aa94673165eadf056043d4a40a8))
* **cua-driver:** cover the desktop lane for invoke_menu and type_text_chars on Linux ([#6653](https://github.com/trycua/cua/issues/6653)) ([3733464](https://github.com/trycua/cua/commit/373346436ff949bc0b9cb91d102c912ecbf28cf9))
* **cua-driver:** find a macOS app by any name it ships, without guessing ([#6657](https://github.com/trycua/cua/issues/6657)) ([22d8c1b](https://github.com/trycua/cua/commit/22d8c1b9867fa2cf1dff32e28d577f953144266f))
* **cua-driver:** keep the Windows daemon pid file owned by the running daemon ([#6654](https://github.com/trycua/cua/issues/6654)) ([f42ce47](https://github.com/trycua/cua/commit/f42ce475706e4fe49412eeb441a2fd7a071c4d5c))
* **cua-driver:** lock the daemon socket so a racing launch cannot orphan a daemon ([#6652](https://github.com/trycua/cua/issues/6652)) ([4108f2a](https://github.com/trycua/cua/commit/4108f2a4604a40b43228e67726813857690c0109))
* **cua-driver:** move the skill version under metadata.version ([#6647](https://github.com/trycua/cua/issues/6647)) ([0402233](https://github.com/trycua/cua/commit/0402233c44647f16e5af1bef23af5bc89e64d2ab))
* **cua-driver:** press a shortcut's key where the keyboard layout types it on macOS ([#6659](https://github.com/trycua/cua/issues/6659)) ([9425d2f](https://github.com/trycua/cua/commit/9425d2f79022752464838a534f132c39761ce2e4))
* **cua-driver:** refuse clicks fast while a detached session's dialog blocks the tab ([#6646](https://github.com/trycua/cua/issues/6646)) ([a550948](https://github.com/trycua/cua/commit/a550948860dd11ff09ed56ae504a8cb3578764c3))

## [0.39.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.38.0...cua-driver-rs-v0.39.0) (2026-11-05)


### Features

* compat gateways for E2B and Daytona, Hetzner as your own cloud, the elastic pool, cua share and the public relay ([#5778](https://github.com/trycua/cua/issues/5778)) ([d4f3f80](https://github.com/trycua/cua/commit/d4f3f8063d7b30a3b3bda2b4c05c565a9dfcb460))
* **cua-driver:** add a niri compositor adapter for Linux Wayland ([#6209](https://github.com/trycua/cua/issues/6209)) ([33a57bb](https://github.com/trycua/cua/commit/33a57bb0a82dd31dfab0cbbb43da06d60e242ee7))
* **cua-driver:** add JPEG screenshots to get_window_state and encode from raw pixels ([#6042](https://github.com/trycua/cua/issues/6042)) ([8fbdf83](https://github.com/trycua/cua/commit/8fbdf83c1e05bf0a8b84a6199fe697cc58f0e24f))
* **cua-driver:** capture embedded startup diagnostics ([#3281](https://github.com/trycua/cua/issues/3281)) ([ccc478a](https://github.com/trycua/cua/commit/ccc478a8b2d2fee55a6c0c14252a46bd9f9d94a1))
* **cua-driver:** cursor floats while moving, soft halo, lean/heading rotation modes ([#6325](https://github.com/trycua/cua/issues/6325)) ([b186977](https://github.com/trycua/cua/commit/b186977ee09313af0589bd6f701d1e72312dd42b))
* **cua-driver:** fast path with act-time target guards, behind a default-off flag (CUA-3102) ([#6332](https://github.com/trycua/cua/issues/6332)) ([a0364e6](https://github.com/trycua/cua/commit/a0364e60f721021d4a8aff113257bff49075b727))
* **cua-driver:** let macOS actions skip the post-action window-change wait ([#6033](https://github.com/trycua/cua/issues/6033)) ([41591b1](https://github.com/trycua/cua/commit/41591b1b3969325142b7508e92417faa9575a18b))
* **cua-driver:** opt-in refusal of ungranted macOS Automation scripting ([#5777](https://github.com/trycua/cua/issues/5777)) ([8d9ec70](https://github.com/trycua/cua/commit/8d9ec709d2e2a73f6ebdaf5b5d838d2b5baf0014))
* **cua-driver:** plain, upright agent cursor by default; effects and marks opt-in ([#6142](https://github.com/trycua/cua/issues/6142)) ([b383604](https://github.com/trycua/cua/commit/b38360443960a6540685a9a5eb5407f10fe3d03b))


### Bug Fixes

* **ci:** quarantine the linux-kvm concurrent flake, fix the TCC seed lock and the Windows portmap pick ([#6365](https://github.com/trycua/cua/issues/6365)) ([16d5681](https://github.com/trycua/cua/commit/16d568184853eea3ea717f67a035b43527c1315b))
* **cua-driver-testkit:** collapse daemon-proxy spawn and test the macOS proxy path ([#5812](https://github.com/trycua/cua/issues/5812)) ([9f21ecd](https://github.com/trycua/cua/commit/9f21ecda68896d56cf957795ac2fe4d3bcb58590))
* **cua-driver:** add SPDX headers to cua-driver sources (CUA-3388) ([#6516](https://github.com/trycua/cua/issues/6516)) ([09ab2d0](https://github.com/trycua/cua/commit/09ab2d0d5f1f64e2ff1a37192484921505ff7114))
* **cua-driver:** await synthetic smooth-scroll readback ([#4602](https://github.com/trycua/cua/issues/4602)) ([f92b019](https://github.com/trycua/cua/commit/f92b01906fc4f99be4c23cf7dc8282eef4a75b17))
* **cua-driver:** bind every sdk test socket under a short /tmp dir ([#6466](https://github.com/trycua/cua/issues/6466)) ([568e078](https://github.com/trycua/cua/commit/568e07806bad6a5c1aa9bb48c58e6866f28af0c3))
* **cua-driver:** build client-kind SDK constructors without rebuilding the driver ([#5896](https://github.com/trycua/cua/issues/5896)) ([7e6ee3a](https://github.com/trycua/cua/commit/7e6ee3aab1b8c78dcb5718f6ca71ec736677f0bd))
* **cua-driver:** clear clippy -D warnings on main ([#6461](https://github.com/trycua/cua/issues/6461)) ([6fc3c04](https://github.com/trycua/cua/commit/6fc3c04b669138cfacb138603662a965daf54772))
* **cua-driver:** count only the returned elements in an elements diff read ([#5649](https://github.com/trycua/cua/issues/5649)) ([e12ccfe](https://github.com/trycua/cua/commit/e12ccfe29b5d9f354210a6a48880cbd4a8a42535))
* **cua-driver:** delete zero-caller API in cua-driver-core and cua-driver ([#5815](https://github.com/trycua/cua/issues/5815)) ([424742b](https://github.com/trycua/cua/commit/424742b125ef2667c03ed8554a4da2adfadaaa21))
* **cua-driver:** detect Hyprland input internals instead of pinning 0.56.2 ([#6495](https://github.com/trycua/cua/issues/6495)) ([eedfffe](https://github.com/trycua/cua/commit/eedfffecae319c7aeeed49802ba6b9a640f1ecf7))
* **cua-driver:** draw the GNOME helper cursor's tip on the click point ([#6344](https://github.com/trycua/cua/issues/6344)) ([8437ea2](https://github.com/trycua/cua/commit/8437ea257a292e5b95f082faacc60197d956f07c))
* **cua-driver:** drop the unused test-only capture registry action API ([#6114](https://github.com/trycua/cua/issues/6114)) ([dc07846](https://github.com/trycua/cua/commit/dc07846b3dcf20f8fbbd914ebf66c9a5f15a9d97))
* **cua-driver:** expose legacy macOS page fallback ([#5590](https://github.com/trycua/cua/issues/5590)) ([6e1e070](https://github.com/trycua/cua/commit/6e1e070ab08b9691b2d6bdabde8c0c891d51783f))
* **cua-driver:** force embedded mode in the SDK in-process loader tests ([#6485](https://github.com/trycua/cua/issues/6485)) ([785cbef](https://github.com/trycua/cua/commit/785cbef9f699a0fd87b6fe280854a4736e36bf76))
* **cua-driver:** give the DOM-click baseline readback a longer budget ([#5918](https://github.com/trycua/cua/issues/5918)) ([d2b281e](https://github.com/trycua/cua/commit/d2b281e0121f3b308c05e27803c84a954c440b49))
* **cua-driver:** guard Space-free background window enumeration ([#5712](https://github.com/trycua/cua/issues/5712)) ([2d5d5d6](https://github.com/trycua/cua/commit/2d5d5d64637d2d2f8f2561c8301403515df826c2))
* **cua-driver:** honor modifiers during Windows drags ([#5667](https://github.com/trycua/cua/issues/5667)) ([da23319](https://github.com/trycua/cua/commit/da23319e6526373904bbe175af3865bc821516ac))
* **cua-driver:** index disabled macOS controls and report enabled: false ([#5635](https://github.com/trycua/cua/issues/5635)) ([f715827](https://github.com/trycua/cua/commit/f71582710ef83fba9ecb44caa2ad4a8168e96c27))
* **cua-driver:** initialize recording hooks for embedded platform registries ([#5785](https://github.com/trycua/cua/issues/5785)) ([0a05cd4](https://github.com/trycua/cua/commit/0a05cd40069594f02738bc2f4ac6f6bc0dc6390d))
* **cua-driver:** inline identical refusal forwarders ([#5963](https://github.com/trycua/cua/issues/5963)) ([8ed0639](https://github.com/trycua/cua/commit/8ed063905f8d0a9cf9d882cd6896f7b622956a57))
* **cua-driver:** keep a full budget for each dom_event click readback ([#6519](https://github.com/trycua/cua/issues/6519)) ([21efdf3](https://github.com/trycua/cua/commit/21efdf32ff365a8974ca6098b8a71235762580bf))
* **cua-driver:** keep browser attestation off the renderer while a dialog is open ([#5524](https://github.com/trycua/cua/issues/5524)) ([c29740b](https://github.com/trycua/cua/commit/c29740b37ea561b790dcdbfb49b5e2c7883c4866))
* **cua-driver:** keep browser refusal codes through protected scope attestation ([#5573](https://github.com/trycua/cua/issues/5573)) ([ff832e5](https://github.com/trycua/cua/commit/ff832e5595d1dfc1fdc2a21bf3cf0ad6231335a0))
* **cua-driver:** keep cua-driver-core clippy-clean without default features ([#6543](https://github.com/trycua/cua/issues/6543)) ([4836106](https://github.com/trycua/cua/commit/4836106497395644804e3ad756a01045f862c51f))
* **cua-driver:** keys for a popup an MPX click opened go through the master keyboard of the session that clicked ([#5652](https://github.com/trycua/cua/issues/5652)) ([d51eb65](https://github.com/trycua/cua/commit/d51eb65f3322ac9a731e587ae59cee604a547eb1))
* **cua-driver:** list bound tabs in the order the browser reports them ([#5527](https://github.com/trycua/cua/issues/5527)) ([59eace1](https://github.com/trycua/cua/commit/59eace173488fca6e871b5226d3d6f17120d93a8))
* **cua-driver:** locate Finder by name on macOS ([#5390](https://github.com/trycua/cua/issues/5390)) ([5bc914a](https://github.com/trycua/cua/commit/5bc914abfd3b0a4015d10dc72f4cf04cc6675db4))
* **cua-driver:** map Wayland punctuation shortcut keys ([#4811](https://github.com/trycua/cua/issues/4811)) ([64cddca](https://github.com/trycua/cua/commit/64cddca307bef011b94c5a313a2bfe0becf7578d))
* **cua-driver:** name current snapshots on a token-only refusal, and refuse a bare row a re-read orphaned ([#6259](https://github.com/trycua/cua/issues/6259)) ([0cdcec9](https://github.com/trycua/cua/commit/0cdcec94bc9988d41087d470b32f1fad2ba28691))
* **cua-driver:** never borrow keycode 8 for a Linux text character ([#5595](https://github.com/trycua/cua/issues/5595)) ([039fa64](https://github.com/trycua/cua/commit/039fa6486d8959ecd5c9c901a707b3511d03024d))
* **cua-driver:** normalize list_windows z-index parity ([#2172](https://github.com/trycua/cua/issues/2172)) ([e0f18dc](https://github.com/trycua/cua/commit/e0f18dce88fb0016c6e4144c967612a58bdfc7ac))
* **cua-driver:** paint the macOS cursor overlay as a region, not a full-screen frame ([#5650](https://github.com/trycua/cua/issues/5650)) ([9f6462c](https://github.com/trycua/cua/commit/9f6462c1e82b536f4279f7cfc9864addbe007b20))
* **cua-driver:** record KDE Wayland desktops through the portal ScreenCast ([#6361](https://github.com/trycua/cua/issues/6361)) ([776fe70](https://github.com/trycua/cua/commit/776fe70a7a0839630c15ded6ef29ad7359fbe9c2))
* **cua-driver:** refuse Windows Chromium clicks from a minimized-window snapshot ([#5686](https://github.com/trycua/cua/issues/5686)) ([de783ee](https://github.com/trycua/cua/commit/de783ee0a6eea707223f3475a4bcee6acd64b38b)), closes [#2015](https://github.com/trycua/cua/issues/2015)
* **cua-driver:** refuse with 'did not verify' when cosign cannot start in install.ps1 ([#6483](https://github.com/trycua/cua/issues/6483)) ([23404c7](https://github.com/trycua/cua/commit/23404c7f51ed6b9f15e5fc953ddc8ae555bae0bb))
* **cua-driver:** remove dead macOS active-Space helper and single-use snapshot wrapper ([#6094](https://github.com/trycua/cua/issues/6094)) ([6c018fb](https://github.com/trycua/cua/commit/6c018fb3b4868d42ccb910fdbe28665e97135601))
* **cua-driver:** remove stale screenshot tool references ([#2317](https://github.com/trycua/cua/issues/2317)) ([5fbd90a](https://github.com/trycua/cua/commit/5fbd90a3a9ccb5e2f209b0f61b8da3cdd2cd7fb1))
* **cua-driver:** remove zero-caller macOS drag and AXValue helpers ([#5962](https://github.com/trycua/cua/issues/5962)) ([07c121e](https://github.com/trycua/cua/commit/07c121eed04e1be4c7110c388f025c2952ac3d2b))
* **cua-driver:** report a sent but unanswered AT-SPI option pick as may-have-landed ([#6445](https://github.com/trycua/cua/issues/6445)) ([fc53638](https://github.com/trycua/cua/commit/fc5363878a94d84f1e5ea8fcad045c0b9ada4b59))
* **cua-driver:** report denied Linux portal screenshots instead of falling back to X11 ([#6124](https://github.com/trycua/cua/issues/6124)) ([9416cc6](https://github.com/trycua/cua/commit/9416cc6bc42b2042c78ad0ae5e3b834c7dbdbeed))
* **cua-driver:** report the current frontmost app on macOS without the overlay ([#6182](https://github.com/trycua/cua/issues/6182)) ([337c62c](https://github.com/trycua/cua/commit/337c62c9a41e340b772b40615624c5f83fa49c43))
* **cua-driver:** resolve Windows press_key characters on the target's layout ([#6201](https://github.com/trycua/cua/issues/6201)) ([6edcd6b](https://github.com/trycua/cua/commit/6edcd6bd42e9bbc3b42679a9f7ae395f60c938a8))
* **cua-driver:** restore the X11 active window by bouncing the core focus when only the WM's record moved ([#5651](https://github.com/trycua/cua/issues/5651)) ([0746067](https://github.com/trycua/cua/commit/07460674e1924ba2ed1219e858c31647bc206669))
* **cua-driver:** restore Windows cursor after foreground window clicks ([#5772](https://github.com/trycua/cua/issues/5772)) ([91893c9](https://github.com/trycua/cua/commit/91893c9d2db93ee2b5ecab508d586dad1573fb1c))
* **cua-driver:** return from a dom_event click when its handler opens a dialog ([#5621](https://github.com/trycua/cua/issues/5621)) ([380dc8b](https://github.com/trycua/cua/commit/380dc8bd09e284775c4a7f4eea9659a19580bd8c))
* **cua-driver:** return from a trusted browser click when its handler opens a dialog ([#6562](https://github.com/trycua/cua/issues/6562)) ([f440b5a](https://github.com/trycua/cua/commit/f440b5a51bf3b3396db15df3996897db61b80ef8))
* **cua-driver:** scope bounded launch_app to resources.apps launch grants ([#5690](https://github.com/trycua/cua/issues/5690)) ([6012aa7](https://github.com/trycua/cua/commit/6012aa7e47006756dc186ef41a538ada3303f3f8))
* **cua-driver:** share overlay query reads across Linux and Windows ([#6117](https://github.com/trycua/cua/issues/6117)) ([6097f49](https://github.com/trycua/cua/commit/6097f4938fcdfad236539db7ba1f77abdf450446))
* **cua-driver:** share the DevTools /json/version probe across browser adapters ([#6098](https://github.com/trycua/cua/issues/6098)) ([61efedd](https://github.com/trycua/cua/commit/61efedd41149342c02f6ab9608fc3364cfe03585))
* **cua-driver:** share the keyring history key provider in cua-driver-core ([#5895](https://github.com/trycua/cua/issues/5895)) ([e9c8478](https://github.com/trycua/cua/commit/e9c847820bcafe7559742bd32f68162754efd506))
* **cua-driver:** stamp the window-local point on macOS 27 background clicks ([#5492](https://github.com/trycua/cua/issues/5492)) ([b743c33](https://github.com/trycua/cua/commit/b743c33a4d8e91bb89b8f64c457aa2badcd021fa))
* **cua-driver:** stop the Linux focus restore when the saved window is gone ([#5596](https://github.com/trycua/cua/issues/5596)) ([4e3b6ba](https://github.com/trycua/cua/commit/4e3b6ba1f296fb9d6e9fb760395a7d521865d8d2))
* **cua-driver:** stop the Node runtime leaking a libuv handle per future poll ([#5691](https://github.com/trycua/cua/issues/5691)) ([f49571c](https://github.com/trycua/cua/commit/f49571cf3f96d4b8ced7807ca634bd4f978eda8e))
* **cua-driver:** stop the X11 agent cursor splitting in two while it moves ([#6343](https://github.com/trycua/cua/issues/6343)) ([e2c8e33](https://github.com/trycua/cua/commit/e2c8e33e51233731ad7525126434853775fa0128))
* **cua-driver:** stop unit tests mutating the process environment ([#6417](https://github.com/trycua/cua/issues/6417)) ([5fd41d8](https://github.com/trycua/cua/commit/5fd41d86b4c39430ee12abf03da7bd10f0074017))
* **cua-driver:** tell picom's damage lag from a torn frame in the X11 overlay test ([#6431](https://github.com/trycua/cua/issues/6431)) ([e339326](https://github.com/trycua/cua/commit/e339326b0514839460202b85c9c5306d1b6927b8))
* **cua-driver:** the macOS WindowServer health check treats any app-bundle host as bundled ([#5680](https://github.com/trycua/cua/issues/5680)) ([88b4b63](https://github.com/trycua/cua/commit/88b4b63fdf36b611bbc00c287840e821b649c193))
* **cua-driver:** time the batch pause test on a paused clock ([#6453](https://github.com/trycua/cua/issues/6453)) ([d58428a](https://github.com/trycua/cua/commit/d58428a14ae5738ea1dd80f65ad811263318f6cd))
* **cua-driver:** treat a niri focus read-back the deadline cut off as unconfirmed ([#6436](https://github.com/trycua/cua/issues/6436)) ([abb47e8](https://github.com/trycua/cua/commit/abb47e8853c27a3e58f88e2298907d4686b1e98d))
* **cua-driver:** treat niri workspace read-backs the cleanup deadline cut off as unconfirmed ([#6520](https://github.com/trycua/cua/issues/6520)) ([820de7f](https://github.com/trycua/cua/commit/820de7f90f9e9bc7ef61e3dadfeca162de116a0b))
* **cua-driver:** treat Windows elements read while minimized as stale on resolver-routed clicks ([#6049](https://github.com/trycua/cua/issues/6049)) ([89b34d8](https://github.com/trycua/cua/commit/89b34d85fe805026b104466f8c16ab5849b6125f))
* **cua-driver:** Windows type_text posts UTF-16 units in order and repairs dropped tails (CUA-3122) ([#6341](https://github.com/trycua/cua/issues/6341)) ([290552c](https://github.com/trycua/cua/commit/290552c6374da181314e26d69156198f7d48c0df))
* **cua-spacesd:** a file write on the Cua Volume mount no longer fails after the file is in place ([#6322](https://github.com/trycua/cua/issues/6322)) ([8c55aa4](https://github.com/trycua/cua/commit/8c55aa4ca8b998c0198625b4df517c5987ecfb0e))
* **cua:** stabilize the known flaky release-gate tests ([#5538](https://github.com/trycua/cua/issues/5538)) ([c3b557e](https://github.com/trycua/cua/commit/c3b557e1dced1238bf5b479af876aad9ea409498))
* **platform-linux:** deliver libei pointer input to secondary monitors ([#5853](https://github.com/trycua/cua/issues/5853)) ([1e0da1a](https://github.com/trycua/cua/commit/1e0da1a9649e52673104c357e1f70267b8b4a425))
* **platform-linux:** remove zero-caller input, portal screencast, sway and overlay functions ([#5958](https://github.com/trycua/cua/issues/5958)) ([1ba0fac](https://github.com/trycua/cua/commit/1ba0facdd95e69dbfdbf99fdba86d3c328e93138))
* **platform-macos:** raise own-process windows on the AppKit main queue (CUA-3309) ([#6559](https://github.com/trycua/cua/issues/6559)) ([95b3b9b](https://github.com/trycua/cua/commit/95b3b9bc9485d7890f86f9935cac44dcbff2a127))


### Performance Improvements

* **cua-driver:** build the tool contract manifest once per process ([#5977](https://github.com/trycua/cua/issues/5977)) ([6a48bfc](https://github.com/trycua/cua/commit/6a48bfc0ade6d8226e7d0866eeafc3dde40a235b))

## [0.38.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.37.0...cua-driver-rs-v0.38.0) (2026-10-20)


### Features

* **sdk:** publish cua-sdk and the proto contract so you can build your own harness (CUA-1902) ([#5532](https://github.com/trycua/cua/issues/5532)) ([78175bd](https://github.com/trycua/cua/commit/78175bd5d425c4945df8887aa308bfafd682cd2b))


### Bug Fixes

* At the polling deadline, classify the same bound target only when the result would otherwise be zero delivery. Web targets return unverifiable without delivered_chars or retry fields. This applies to background key_events and foreground key_events_fg. Native zero delivery, completion, positive partial counts, and polling deadlines remain unchanged. Positive partial counts in self-clearing web fields are outside this fix. ([3133bbb](https://github.com/trycua/cua/commit/3133bbbff53a1eb07a919ff9973851eb44a3c129))
* **cua-driver:** accept the GNOME helper only from the session's Shell ([da87d3d](https://github.com/trycua/cua/commit/da87d3d92f41b934103c82a312834c92b856ce4f))
* **cua-driver:** avoid unsafe zero-delivery retry advice for macOS web typing ([3133bbb](https://github.com/trycua/cua/commit/3133bbbff53a1eb07a919ff9973851eb44a3c129)), closes [#5354](https://github.com/trycua/cua/issues/5354)
* **cua-driver:** classify DOM click effects with readback ([1bf24b8](https://github.com/trycua/cua/commit/1bf24b83ed9d757adc5cccd6c5b03d4fcb4dd7c1))
* **cua-driver:** deliver window-only foreground hotkeys through the HID activation guard ([a4b5fec](https://github.com/trycua/cua/commit/a4b5fec16a25d0206d075203c723404100a8043e))
* **cua-driver:** discover native Wayland windows in desktop snapshots ([a038036](https://github.com/trycua/cua/commit/a038036c705a34e31e2a36f63a9abcecf6b04a6f))
* **cua-driver:** fix Windows selected-browser launch guidance ([50313e7](https://github.com/trycua/cua/commit/50313e7a7475846a459048b89758e6d0bc14df6d))
* **cua-driver:** handle Add-Type failure on non-ASCII locales ([cb213ef](https://github.com/trycua/cua/commit/cb213efb082d88f297283bb95663791a2fc466e3))
* **cua-driver:** keep an ended session's master pointer until its popup menu closes ([a08193a](https://github.com/trycua/cua/commit/a08193ac91528bde303fb27c60047997e9f91ed4)), closes [#4965](https://github.com/trycua/cua/issues/4965)
* **cua-driver:** keep GNOME element actions inside the requested window ([3bfe6ca](https://github.com/trycua/cua/commit/3bfe6ca4f092790cd07e02059864c84bbdf003a6))
* **cua-driver:** let launch_app take the .app path that list_apps reports ([8ae3222](https://github.com/trycua/cua/commit/8ae3222b5939e1eb5a30c3178008e67ff1979e60))
* **cua-driver:** never send a Windows foreground drag to the window covering the target ([36b6750](https://github.com/trycua/cua/commit/36b6750ffb05ecbd1ed4b64d82257948a98ff3a1))
* **cua-driver:** recover rootless XWayland browser identities ([ef61a98](https://github.com/trycua/cua/commit/ef61a985d58958c6b9bc392f0ea0da785aa36ce9))
* **cua-driver:** refuse unsafe GNOME 50+ helper startup ([53ffe13](https://github.com/trycua/cua/commit/53ffe137973edee3d4481d5fdba7469fc50c2717)), closes [#5416](https://github.com/trycua/cua/issues/5416)
* **cua-driver:** report unknown tools accurately ([7d1e178](https://github.com/trycua/cua/commit/7d1e178522cf526512dfe3596612a3753cb46a85))
* **cua-driver:** report Windows tree completeness ([d0eebf0](https://github.com/trycua/cua/commit/d0eebf0f4b527786282893ed7af0a76fca55b6c3))
* **cua-driver:** restrict Windows launch candidates to the receipt process family ([0b235ad](https://github.com/trycua/cua/commit/0b235ad57c75ec9b8c7d56721d16c1d81b531855)), closes [#5450](https://github.com/trycua/cua/issues/5450)
* **cua-driver:** retry unverified macOS window prefetches ([9799140](https://github.com/trycua/cua/commit/97991403b40d227c795ec4fd4e7b3ad7c873f21b))
* **cua-driver:** scale Windows foreground scroll targets from the screenshot context ([e6de7c1](https://github.com/trycua/cua/commit/e6de7c1708afc1a3e1d3f549752bd40ec8f398d3))
* **cua-driver:** stop macOS EINVAL flake in daemon client and settle capture/menu tests on conditions ([#5558](https://github.com/trycua/cua/issues/5558)) ([44f4795](https://github.com/trycua/cua/commit/44f47953a422d87593a7ba9a48020799f22e2548)), closes [#4357](https://github.com/trycua/cua/issues/4357)
* **cua-driver:** suspend the target GUI thread while posting a Windows click ([de1ba41](https://github.com/trycua/cua/commit/de1ba418274ebb5215a28e32b2e2840440aff4f2))
* **cua-driver:** track cursor placement explicitly ([88e6d9f](https://github.com/trycua/cua/commit/88e6d9facd33e2c258e0f9a0ba4d9b2bac51cd97))
* **cua-driver:** undo the GTK4 CSD inset before at-point ownership checks ([1bc57bd](https://github.com/trycua/cua/commit/1bc57bd018e2adf8fc89476d7d9ff3f87ce04e9d))
* **cua-driver:** verify foreground Document text insertion ([0525de1](https://github.com/trycua/cua/commit/0525de1e6439f1e4f0edba68660b3350ac20716d))
* **cua-driver:** Windows list_windows omits the driver's own overlay windows ([9370532](https://github.com/trycua/cua/commit/9370532e8841d39728d5a9aa8fd03b13a54490f9))
* extract snapshot selection into a host-testable module and select only the receipt root and transitive descendants, including renamed children. Preserve the public API, exited-root ordering, list_descendants behavior (including PID 0), explicit UWP host resolution, and original receipt PID with empty windows when no eligible fallback exists. Remove the unused version-prefix matcher. ([0b235ad](https://github.com/trycua/cua/commit/0b235ad57c75ec9b8c7d56721d16c1d81b531855))
* Refuse GNOME 50 and newer before allocating resources, stop advertising GNOME 50 support, and document disabling existing helpers. Preserve GNOME 45–49 and API 10. This contains the risk without claiming to fix the native crash. ([53ffe13](https://github.com/trycua/cua/commit/53ffe137973edee3d4481d5fdba7469fc50c2717))
* Reuse verified prefetches; otherwise capture and validate once after the walk. Reads without a prefetch still capture exactly once. Keep bounds lookup, resizing, file output, snapshot publication and the capture_id gate unchanged, retaining degradation if recovery fails. Net production change: +22 lines, in one file. ([9799140](https://github.com/trycua/cua/commit/97991403b40d227c795ec4fd4e7b3ad7c873f21b))
* **security:** distrust the compromised eMudhra intermediates in every Cua client (CUA-1948) ([#5622](https://github.com/trycua/cua/issues/5622)) ([149ea51](https://github.com/trycua/cua/commit/149ea51c613cc840c3760dec822c57b7e65df05a))
* Track placement explicitly in shared render state and use it across macOS, Windows, X11, and Wayland. Position getters return None for absent/unplaced cursors. Preserve existing seeding clamps and main-screen clipping. ([88e6d9f](https://github.com/trycua/cua/commit/88e6d9facd33e2c258e0f9a0ba4d9b2bac51cd97))

## [0.37.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.36.0...cua-driver-rs-v0.37.0) (2026-10-20)


### Features

* **cua-driver:** add browser_select for native HTML select ([#5232](https://github.com/trycua/cua/issues/5232)) ([3df424f](https://github.com/trycua/cua/commit/3df424fafcd6823f9efba14df5b36038ddb2dcb5))
* **cua-driver:** install the skill pack when setting up an agent, and add get_guide ([#5491](https://github.com/trycua/cua/issues/5491)) ([8637cae](https://github.com/trycua/cua/commit/8637cae79b3decfd8e9e43291a63ffab66bfb867))
* **cua-driver:** let agents approve Cua Driver's macOS prompts when the owner authorizes it ([#5467](https://github.com/trycua/cua/issues/5467)) ([131063c](https://github.com/trycua/cua/commit/131063c0083b79ef5a0c6fd7ae059cd802549f70))
* **cua-driver:** optional brief foreground step for native drag-and-drop on macOS ([#5481](https://github.com/trycua/cua/issues/5481)) ([5033e7e](https://github.com/trycua/cua/commit/5033e7ed3fd255b7d362517c73f3ba2f5a4dc56f))
* **cua-driver:** recovery hints on refusals and unverifiable results ([#5493](https://github.com/trycua/cua/issues/5493)) ([ac6f7c2](https://github.com/trycua/cua/commit/ac6f7c21edc15b4113b493da22df836db32f9800)), closes [#5475](https://github.com/trycua/cua/issues/5475)


### Bug Fixes

* **cua-driver:** ask for macOS's direct-capture consent during setup, not over the user's window (CUA-1792) ([#5352](https://github.com/trycua/cua/issues/5352)) ([a75d1c2](https://github.com/trycua/cua/commit/a75d1c2e9ba205b3d41d9094b419bc1412dae35c))
* **cua-driver:** count a bundle-identifier capture approval as consent (fixes hosted macOS preflight) ([#5402](https://github.com/trycua/cua/issues/5402)) ([8347d6c](https://github.com/trycua/cua/commit/8347d6cd849b87bbb4a40b30494d6f53f417e34a))
* **cua-driver:** deliver background drags in Electron windows through the main process (CUA-1207) ([#5351](https://github.com/trycua/cua/issues/5351)) ([24f6fc0](https://github.com/trycua/cua/commit/24f6fc04d892468defc1f6efff1db5df91e1c369))
* **cua-driver:** derive the macOS desktop point ratio from the display mode instead of a screenshot ([#5340](https://github.com/trycua/cua/issues/5340)) ([ac825f8](https://github.com/trycua/cua/commit/ac825f8b928716c3db690f10ad3d8281e98197bc))
* **cua-driver:** don't open a background web &lt;select&gt;; steer to set_value (CUA-1795) ([#5353](https://github.com/trycua/cua/issues/5353)) ([add1383](https://github.com/trycua/cua/commit/add1383b0c60f72f4ec000c6283538f27b7ac4b3))
* **cua-driver:** install Antigravity skills in IDE and CLI directories ([#5226](https://github.com/trycua/cua/issues/5226)) ([3bd8f65](https://github.com/trycua/cua/commit/3bd8f65896d0d876a512ae4ea41ae2607218ef79))
* **cua-driver:** keep rendered controls visible in semantic_v2 and report not_rendered for background tabs ([#5256](https://github.com/trycua/cua/issues/5256)) ([a212cd0](https://github.com/trycua/cua/commit/a212cd026e260c6e397efd105726e20a2f914144))
* **cua-driver:** keep the pointer out of macOS window screenshots ([#5480](https://github.com/trycua/cua/issues/5480)) ([757ae8c](https://github.com/trycua/cua/commit/757ae8cedb87f8c8d2441f748aee7236767b18a0))
* **cua-driver:** launch the installed app by path, stop daemons from any copy, drop extra copies ([#5471](https://github.com/trycua/cua/issues/5471)) ([41eee2f](https://github.com/trycua/cua/commit/41eee2fb91c20a77a9e55e4f013fc968081ad74c))
* **cua-driver:** leave focus on a dialog the clicked app opened ([6effe99](https://github.com/trycua/cua/commit/6effe99e5743487a8d8e38f522757efccf7d5c88))
* **cua-driver:** let the client wait out the largest tool budget ([c2b2014](https://github.com/trycua/cua/commit/c2b20141b5607cab1b39ffaac4416d9978901da3))
* **cua-driver:** list untitled X11 windows the window manager manages ([#5341](https://github.com/trycua/cua/issues/5341)) ([57a01e6](https://github.com/trycua/cua/commit/57a01e6fb4cbbb256749da5d0bb986569c2240cd))
* **cua-driver:** match path-style app grants against the full executable path ([#5505](https://github.com/trycua/cua/issues/5505)) ([d126ec9](https://github.com/trycua/cua/commit/d126ec91e0d82a442e4a4363821c1f2062b87935))
* **cua-driver:** refuse background menus bound to sibling windows ([d52ec6e](https://github.com/trycua/cua/commit/d52ec6ebea78a8b7fcbb1d56ef8cf72f9eedea22))
* **cua-driver:** report a locked screen and keep the display awake while an agent works ([#5483](https://github.com/trycua/cua/issues/5483)) ([b1633ef](https://github.com/trycua/cua/commit/b1633ef91cb003ce1551c3f81accab173e7b603e))
* **cua-driver:** uninstall keeps macOS permissions unless asked; release gate pins the app signing requirement ([#5460](https://github.com/trycua/cua/issues/5460)) ([14f2a81](https://github.com/trycua/cua/commit/14f2a811903e5fe0c34538f66eaf0f8950c835ee))
* **cua-driver:** verify macOS target focus before dispatching keys ([#5372](https://github.com/trycua/cua/issues/5372)) ([8a66f0d](https://github.com/trycua/cua/commit/8a66f0d8d9553e3f5fdc52e265755aff0f06c5d3))


### Performance Improvements

* **cua-driver:** faster batched steps and window reads, and a nudge to batch ([#5487](https://github.com/trycua/cua/issues/5487)) ([26330f7](https://github.com/trycua/cua/commit/26330f7edd04b00ac8bc63c13224766284451d91))
* **cua-driver:** read macOS bundle plists in process ([#5369](https://github.com/trycua/cua/issues/5369)) ([231c953](https://github.com/trycua/cua/commit/231c953c08979b5f46d789a59117510fabfe4eb1))

## [0.36.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.35.4...cua-driver-rs-v0.36.0) (2026-10-16)


### Features

* **cua-driver:** background drag on macOS (CUA-1207) ([#5309](https://github.com/trycua/cua/issues/5309)) ([1dc9b52](https://github.com/trycua/cua/commit/1dc9b52bd0907c2b4abbf2558015069a45eff6c1))
* **cua-driver:** publish isolated browser session lifetime in browser_prepare ([#5183](https://github.com/trycua/cua/issues/5183)) ([bf6ac21](https://github.com/trycua/cua/commit/bf6ac21d2d3c1ddcc015d981b681feb23758daa4))


### Bug Fixes

* **cua-driver, spacesd:** say why a Windows desktop can't be captured (locked, RDP disconnected) (CUA-1727) ([#5266](https://github.com/trycua/cua/issues/5266)) ([a0c06f2](https://github.com/trycua/cua/commit/a0c06f20239424b8a9be19468dd3b902944f8ac5))
* **cua-driver:** advertise coordinate scrolling support ([#5149](https://github.com/trycua/cua/issues/5149)) ([f53daa6](https://github.com/trycua/cua/commit/f53daa6c2a6f1c04ccbcf57adabccd0d7d43bba8))
* **cua-driver:** background keyboard into editor surfaces and multi-window apps (CUA-1767) ([#5306](https://github.com/trycua/cua/issues/5306)) ([9867c0a](https://github.com/trycua/cua/commit/9867c0ae93404f2d8b3500dd1690d171cd5f54c7))
* **cua-driver:** background menu/format controls and page reads on another Space (CUA-1768, CUA-1769) ([#5307](https://github.com/trycua/cua/issues/5307)) ([e08eb41](https://github.com/trycua/cua/commit/e08eb41e10decbc3fc540af12d68684c0d099dc3))
* **cua-driver:** build macOS fixtures for the host architecture ([#5202](https://github.com/trycua/cua/issues/5202)) ([c93de1a](https://github.com/trycua/cua/commit/c93de1ae9c9164990564284b10405228ecd7f5a5))
* **cua-driver:** drain autoreleased objects on SCK capture workers ([#5170](https://github.com/trycua/cua/issues/5170)) ([b6a8280](https://github.com/trycua/cua/commit/b6a8280d6ff719a94f22cac06bc6951a1bdb4b74))
* **cua-driver:** fail loudly when the unbundled daemon has no WindowServer connection (CUA-1777) ([#5333](https://github.com/trycua/cua/issues/5333)) ([73c3f0b](https://github.com/trycua/cua/commit/73c3f0b836d35fa49870704c9f2254709838c60c))
* **cua-driver:** honor --pid-file in cua-driver status ([#5246](https://github.com/trycua/cua/issues/5246)) ([bab00b7](https://github.com/trycua/cua/commit/bab00b7b4039ee0be89ee1c828268103fa8b87d5)), closes [#4689](https://github.com/trycua/cua/issues/4689)
* **cua-driver:** keep the current tab's page out of the Chrome setup proof ([#5343](https://github.com/trycua/cua/issues/5343)) ([c9ab131](https://github.com/trycua/cua/commit/c9ab131a1d2207a81c9cc220f370697ddc8a2f86))
* **cua-driver:** let CUA_LOG=info and debug raise the log level ([3f70341](https://github.com/trycua/cua/commit/3f70341ee1e42c5b32e22c1ce1483ceeba0a5831))
* **cua-driver:** list window rows in list_windows text content ([#5211](https://github.com/trycua/cua/issues/5211)) ([b346685](https://github.com/trycua/cua/commit/b346685ed00fe665fff014b7fdb5d18fba41adc8))
* **cua-driver:** make the addressed LibreOffice window key without activating (CUA-1767) ([#5319](https://github.com/trycua/cua/issues/5319)) ([01cb136](https://github.com/trycua/cua/commit/01cb13655d047ac4f0c7a8a9e1176220ba9f4eb0))
* **cua-driver:** print actionable PATH install hints ([#5219](https://github.com/trycua/cua/issues/5219)) ([2e644e9](https://github.com/trycua/cua/commit/2e644e9f6540a77f70ab4e16a23b4e671b7c6129)), closes [#3004](https://github.com/trycua/cua/issues/3004)
* **cua-driver:** refuse background drags in Electron windows and fix the AppKit drag cell ([#5335](https://github.com/trycua/cua/issues/5335)) ([2dab1f2](https://github.com/trycua/cua/commit/2dab1f2a6703d28a9475259a822220436cd3ce91))
* **cua-driver:** refuse unconfirmed macOS Electron scrolls ([#5251](https://github.com/trycua/cua/issues/5251)) ([fca488d](https://github.com/trycua/cua/commit/fca488d88b30eb00c11dc4b2ea526b62c3886e02))
* **cua-driver:** report actual browser delivery mode in public results ([#5222](https://github.com/trycua/cua/issues/5222)) ([6e48c33](https://github.com/trycua/cua/commit/6e48c3347a2d857ba47c5ec62e887fdf64ab65c0)), closes [#5220](https://github.com/trycua/cua/issues/5220)
* **cua-driver:** report every layer when list_windows is given a pid ([#5162](https://github.com/trycua/cua/issues/5162)) ([e6bc5f9](https://github.com/trycua/cua/commit/e6bc5f93afe5d17b7c4c8ceaa4cbfd100830c0c7))
* **cua-driver:** report Linux and Windows permissions status instead of "not granted" ([1ff756b](https://github.com/trycua/cua/commit/1ff756bd79856ef4c34b180ea1a6fb36ca368d73))
* **cua-driver:** resolve launch_app to the app window, not a launcher splash ([#5342](https://github.com/trycua/cua/issues/5342)) ([1d114c2](https://github.com/trycua/cua/commit/1d114c21f95f485402bbea5de10b7dd78a1fe166))
* **cua-driver:** skip web content during Chrome consent scans ([#5216](https://github.com/trycua/cua/issues/5216)) ([3722b11](https://github.com/trycua/cua/commit/3722b11a4fe4879c5cf43fc540fd0f2e5108dfc6)), closes [#4630](https://github.com/trycua/cua/issues/4630)
* **cua-driver:** stop a batched text before rebinding keycodes the client has not confirmed reading ([#5244](https://github.com/trycua/cua/issues/5244)) ([6d82b3b](https://github.com/trycua/cua/commit/6d82b3b1b21813ad047f966ab1384a1258c16170))
* **cua-driver:** stop background actions from raising Chrome or re-activating the user's app (CUA-1309, CUA-1791) ([#5334](https://github.com/trycua/cua/issues/5334)) ([ffd6504](https://github.com/trycua/cua/commit/ffd65042bf0bd1605749e393e36f23d0868bf8fe))
* **cua-driver:** stop worker and embedded processes launching Orca on GNOME ([#5179](https://github.com/trycua/cua/issues/5179)) ([c2a42ea](https://github.com/trycua/cua/commit/c2a42eaaf723ed5aee6d9ee2e0fb0808c896c882))
* **cua-driver:** type long Linux text in spare-keycode batches ([#5168](https://github.com/trycua/cua/issues/5168)) ([8be7052](https://github.com/trycua/cua/commit/8be7052a063aacb58c4d743b4e7efa3afd78143a))
* **cua-driver:** wait for Chrome web content on first read; point background browser_prepare refusals to the AX route (CUA-1766) ([#5305](https://github.com/trycua/cua/issues/5305)) ([4f70845](https://github.com/trycua/cua/commit/4f7084573e77b36a4a5706c7249a1e4116b9b334))
* **cua-driver:** wait for the client before restoring a borrowed keycode ([#5172](https://github.com/trycua/cua/issues/5172)) ([7e6db51](https://github.com/trycua/cua/commit/7e6db51b078e6b7572b0927a47ef3372854d3eba))

## [0.35.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.35.3...cua-driver-rs-v0.35.4) (2026-10-14)


### Bug Fixes

* **cua-driver:** background browser clicks reach pointer-driven rows ([#5110](https://github.com/trycua/cua/issues/5110)) ([a7c4a0e](https://github.com/trycua/cua/commit/a7c4a0ea5e197fdfb422fa07a53649419296e842))
* **cua-driver:** exit 64 for an unknown permissions subcommand ([#5148](https://github.com/trycua/cua/issues/5148)) ([63b3c9e](https://github.com/trycua/cua/commit/63b3c9efe7d207c62abbbe2f6504d1f6b42430a9))
* **cua-driver:** fail type_text when a character cannot be typed ([#5139](https://github.com/trycua/cua/issues/5139)) ([2c3d2f4](https://github.com/trycua/cua/commit/2c3d2f412231b5ab41213c1972e985f4d079bbf7))
* **cua-driver:** give each character of a text its own spare keycode ([#5158](https://github.com/trycua/cua/issues/5158)) ([f7e177f](https://github.com/trycua/cua/commit/f7e177fab66777faa7abba3576af4668c57add9c))
* **cua-driver:** isolate Computer History under CUA_DRIVER_RS_HOME ([#5165](https://github.com/trycua/cua/issues/5165)) ([fbab7c5](https://github.com/trycua/cua/commit/fbab7c506cf94d25dd76edda627e58a51b27b570))
* **cua-driver:** keep background popups and context menus open on macOS ([#5129](https://github.com/trycua/cua/issues/5129)) ([2952665](https://github.com/trycua/cua/commit/295266586d25fcfea934eeb915ba8a701501d644))
* **cua-driver:** keep list_windows valid when macOS reports non-finite window bounds ([#5125](https://github.com/trycua/cua/issues/5125)) ([e1091af](https://github.com/trycua/cua/commit/e1091afef672afdeb6fcf32aa18843aaf8c7ff52))
* **cua-driver:** keep the Chromium screen rebase off a top-level frame that matches its window-manager frame ([#4967](https://github.com/trycua/cua/issues/4967)) ([6e050d7](https://github.com/trycua/cua/commit/6e050d72078b33959fbfece8e85bd1d4999a18d3))
* **cua-driver:** preserve macOS middle-click window routing ([#5137](https://github.com/trycua/cua/issues/5137)) ([bf42be3](https://github.com/trycua/cua/commit/bf42be34f53ee5230f1dfa0ac38d37892592acfd))
* **cua-driver:** preserve recording start timestamp in session.json ([#5145](https://github.com/trycua/cua/issues/5145)) ([d7d8ed8](https://github.com/trycua/cua/commit/d7d8ed8c690e93d691055f070b247371c84cbf60))
* **cua-driver:** print the named command's help for `<command> --help` ([#5083](https://github.com/trycua/cua/issues/5083)) ([2a50b89](https://github.com/trycua/cua/commit/2a50b895eb055a13c778d0c8a041510ce1082dbc)), closes [#4708](https://github.com/trycua/cua/issues/4708)
* **cua-driver:** refuse background Cmd+V when the browser focus is its omnibox ([#5124](https://github.com/trycua/cua/issues/5124)) ([c18bb1c](https://github.com/trycua/cua/commit/c18bb1c058ad09dc1beb0634a451c737049b000a))
* **cua-driver:** share one approved Chrome connection across sessions ([#5115](https://github.com/trycua/cua/issues/5115)) ([a3a50cb](https://github.com/trycua/cua/commit/a3a50cbc4fe05848ac0f65f30a92ef6d97f197af))
* **cua-driver:** stop opening a console window for the embedded daemon on Windows ([#5136](https://github.com/trycua/cua/issues/5136)) ([a9d9128](https://github.com/trycua/cua/commit/a9d912817b3021f330fc0734824373874f84038a))
* **cua-driver:** wake Chromium AT-SPI content before the first application tree traversal ([#5074](https://github.com/trycua/cua/issues/5074)) ([e7af6a6](https://github.com/trycua/cua/commit/e7af6a61b0c297fd25a582c283ed55cfbece864b))
* **cua-driver:** write action.json timestamp as ISO-8601 as documented ([#5144](https://github.com/trycua/cua/issues/5144)) ([a2a2d73](https://github.com/trycua/cua/commit/a2a2d7335f31f215ecac2cb33eeb96a90520fa4c))

## [0.35.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.35.2...cua-driver-rs-v0.35.3) (2026-10-13)


### Bug Fixes

* **cua-driver:** minimal agent cursor badge by default; cursor.badges verbose restores the old badge ([#5053](https://github.com/trycua/cua/issues/5053)) ([176d324](https://github.com/trycua/cua/commit/176d3243c796a285318485f625d2e5d76b0b7d05))
* **cua-driver:** route browser pages to browser_prepare and refuse desktop pointer over background apps ([#5066](https://github.com/trycua/cua/issues/5066)) ([18da1bc](https://github.com/trycua/cua/commit/18da1bcbfe98e0837c130fa46b24d5473c7725e4))
* **cua-driver:** SDK create() prefers the daemon on macOS so the agent cursor works ([#5090](https://github.com/trycua/cua/issues/5090)) ([1974dc3](https://github.com/trycua/cua/commit/1974dc39cb419c29b0e0689d6aefc7ef9dbc1c2a))
* **cua-driver:** stop background actions from dropping a user keystroke on macOS ([#5091](https://github.com/trycua/cua/issues/5091)) ([c025ee7](https://github.com/trycua/cua/commit/c025ee7bf5c641cb02f8b13de6c8bf76c32a811f))
* **cua-driver:** stop silent background failures in TextEdit and Finder on macOS ([#5057](https://github.com/trycua/cua/issues/5057)) ([3093808](https://github.com/trycua/cua/commit/3093808890193dd6430e5fe1a721c92e3e6c29ad))

## [0.35.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.35.1...cua-driver-rs-v0.35.2) (2026-10-13)


### Bug Fixes

* **cua-driver:** name the missing AT-SPI bus in the X11 background keyboard refusal ([#5070](https://github.com/trycua/cua/issues/5070)) ([d7c98c1](https://github.com/trycua/cua/commit/d7c98c1e0f661b1e0b1ca821a79b6a5ef45fbd2c))
* **cua-driver:** scroll an inner Electron scroller in the background on macOS ([#5079](https://github.com/trycua/cua/issues/5079)) ([f72e033](https://github.com/trycua/cua/commit/f72e033269cd42c6e630cccd6496325b8b698248))
* **cua-driver:** tolerate a transient UIA read and a twice-reported consent prompt on Windows ([#5082](https://github.com/trycua/cua/issues/5082)) ([f0c468f](https://github.com/trycua/cua/commit/f0c468f7b2b5875726a909b6d395204110777873))

## [0.35.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.35.0...cua-driver-rs-v0.35.1) (2026-10-13)


### Features

* **cua-driver:** attach to an existing Chrome profile in the background when Chrome is on another Space (macOS) ([#5052](https://github.com/trycua/cua/issues/5052)) ([10c5d3f](https://github.com/trycua/cua/commit/10c5d3f3d40f96009ac542fd3725b832b2ff7a36))


### Bug Fixes

* **cua-driver:** pixel type_text, press_key and scroll in the background focus their target again on macOS ([#5062](https://github.com/trycua/cua/issues/5062)) ([d0a5093](https://github.com/trycua/cua/commit/d0a50933f0492993ebd6111ebb058712d7958080))
* **cua-driver:** skip AT-SPI frame rebase when the frame has no extents ([#4984](https://github.com/trycua/cua/issues/4984)) ([7d8378f](https://github.com/trycua/cua/commit/7d8378f168264ac2b622870334f37f6589e07c24))
* **cua-driver:** stop advertising pid as required for element_token tools ([#5047](https://github.com/trycua/cua/issues/5047)) ([a85f1be](https://github.com/trycua/cua/commit/a85f1be9cb787249118b3cfaac4a0935c6b21a6f))

## [0.35.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.34.0...cua-driver-rs-v0.35.0) (2026-10-12)


### ⚠ BREAKING CHANGES

* **cua-driver:** publish Vertex-compatible tool input schemas ([#4888](https://github.com/trycua/cua/issues/4888))
* **cua-driver:** on macOS, a default get_window_state read no longer lists the items of closed menus: only the menu bar's titles appear, in `tree_markdown` and in `elements`. Run a menu item with `invoke_menu` and its path, or find it with `query`; `full_output: true` still walks every menu. On every platform, the walk diagnostics `nodes_visited`, `nodes_pending`, `walk_elapsed_ms` and `screenshot_refreshed_snapshot` now need `verbose: true`. Upgrade checklist: https://cua.ai/docs/cua-driver/guides/operate#before-updating-to-035
* **cua-driver:** on macOS, type_text sends `\n` and `\r` as the Return key and `\t` as the Tab key when it types keys (Chromium and Electron fields, `delivery_mode: "foreground"`, pixel targets); before, they went as Unicode text that apps mostly ignored. Text with a line break now submits a form or an address bar, and a tab moves focus: remove them from text that should not submit. Pid-only keyboard tools now act on the app's key window, and name it in the result, instead of refusing an ambiguous target. Upgrade checklist: https://cua.ai/docs/cua-driver/guides/operate#before-updating-to-035
* **cua-driver:** get_window_state no longer returns the structured `elements` array, `_note` or `background_input` by default, and caps the tree at 250 nodes. MCP and CLI callers that read `elements` or `_note` must pass `full_output: true` to keep the previous response, or ask for only the part they need: `tree_format: "elements"` (or `"both"`) for `elements`, `verbose: true` for `_note` and `background_input`, `max_elements` to lift the cap. The typed SDKs keep the full response unless a shape is requested.

### Features

* **cua-driver:** add display_only to get_window_state for live previews ([#4881](https://github.com/trycua/cua/issues/4881)) ([4cbd096](https://github.com/trycua/cua/commit/4cbd0966c5054753c22c2800157709ad4d3ca3ce))
* **cua-driver:** add run_actions batch tool (CUA-1194) ([#4737](https://github.com/trycua/cua/issues/4737)) ([a03d05b](https://github.com/trycua/cua/commit/a03d05b5f3c6a38de88893d9a5bc2b887aa85132))
* **cua-driver:** background hover on macOS without the user's pointer: a window-target move_cursor reveals hover-only controls through AXShowAlternateUI, or hovers an Electron page through webContents.sendInputEvent (CUA-1342) ([e1ed4f4](https://github.com/trycua/cua/commit/e1ed4f41cdc0bf77dc7d7e8f828ae775c75bf834))
* **cua-driver:** capture GNOME windows from their own actor (WinRects v10) ([#4882](https://github.com/trycua/cua/issues/4882)) ([78212ad](https://github.com/trycua/cua/commit/78212adace9539bca87e67fd2307c86c374ce79f))
* **cua-driver:** get_window_state `since: <snapshot_id>` returns only the rows added, changed or removed since that snapshot, or `no change` (CUA-1193) ([#4743](https://github.com/trycua/cua/issues/4743)) ([45775a9](https://github.com/trycua/cua/commit/45775a9244df4a1e33090c1377eeb2448d2eb820))
* **cua-driver:** get_window_state returns lean output by default: compact markdown only (no `elements`), at most 250 nodes unless `max_elements` is set, and no `_note` or `background_input` unless `verbose: true`; pass `full_output: true` for the previous full response; the typed SDKs keep the full response unless a shape is requested (CUA-1192) ([#4743](https://github.com/trycua/cua/issues/4743)) ([45775a9](https://github.com/trycua/cua/commit/45775a9244df4a1e33090c1377eeb2448d2eb820))
* **cua-driver:** plan cursor motion with the new cua-cursor-motion crate ([#4758](https://github.com/trycua/cua/issues/4758)) ([558cb53](https://github.com/trycua/cua/commit/558cb534d26ad51680ffd0f85b249bdebe64989a))
* **cua-driver:** plan cursor motions from the SDKs through UniFFI ([#4767](https://github.com/trycua/cua/issues/4767)) ([365f5e3](https://github.com/trycua/cua/commit/365f5e3c5b92f9457dbd560ddea8ec0268565724))
* **cua-driver:** rename run_actions to run_steps; run_actions stays a hidden alias until a future release ([#4935](https://github.com/trycua/cua/issues/4935)) ([d2b1491](https://github.com/trycua/cua/commit/d2b14913df638f59d37c6b59b6d85764d48d7b23))
* **cua-driver:** run_actions steps that find, wait for and check by name ([#4820](https://github.com/trycua/cua/issues/4820)) ([ccaacd8](https://github.com/trycua/cua/commit/ccaacd8fda023f55a299689beefcc76389a617b1))
* **cua-driver:** run_script is on by default on macOS, Windows and Linux: sandboxed JavaScript (QuickJS, driver-only `cua` API, time, call and memory limits) that drives the driver's own tools in one call, for loops, branches and retries; turn it off with `CUA_DRIVER_DISABLE_RUN_SCRIPT=1` or `"disable_run_script": true` in `~/.cua-driver/config.json` (`CUA_DRIVER_EXPERIMENTAL_SCRIPT=0` still works; `=1` is no longer needed); `set_config` cannot change it (CUA-1214) ([#4936](https://github.com/trycua/cua/issues/4936)) ([815dfd9](https://github.com/trycua/cua/commit/815dfd96a10c83cb50c9151250a227d3d0ea4fc5))
* **cua-driver:** run_script tool: sandboxed JavaScript (QuickJS) that drives the driver's own tools in one call, with wall-time, driver-call, heap and stack limits (on by default since [#4936](https://github.com/trycua/cua/issues/4936)) (CUA-1214) ([#4822](https://github.com/trycua/cua/issues/4822)) ([45469a5](https://github.com/trycua/cua/commit/45469a59c931ddccd78f9c18f1bbba4cb4cdd7be))
* **cua-driver:** the agent cursor now defaults to `steady` timing: every move takes at least 600 ms with a gentle ease, so short moves no longer look like a snap; long moves keep their time. New selectable timings `relaxed` (450 ms floor), `calm` (750 ms floor) and `deliberate` (slower Fitts) join `native`, `fitts` and `fixed`; `cua-driver config set cursor.motion.timing native` restores the previous timing. ([a70d776](https://github.com/trycua/cua/commit/a70d776b49e387658bcb574cf8482b5380ff3ece))


### Bug Fixes

* **cua-driver:** accept common spellings of key names on macOS ([#4858](https://github.com/trycua/cua/issues/4858)) ([b7fef18](https://github.com/trycua/cua/commit/b7fef1824ac70e2a00487fab993bf92c2abdf0c1))
* **cua-driver:** accept invoke_menu and zoom shapes models send, point named direct actions to run_actions ([#4862](https://github.com/trycua/cua/issues/4862)) ([7b3a8ee](https://github.com/trycua/cua/commit/7b3a8ee656a62a5d490e47c2dec1f534f2d53aca))
* **cua-driver:** accept scroll dx/dy and handle get_window_state in run_actions ([#4831](https://github.com/trycua/cua/issues/4831)) ([5ac4ec7](https://github.com/trycua/cua/commit/5ac4ec763b04b8cc868ef143e404e66a6720533f))
* **cua-driver:** activate browsers fully and keep the field focus before foreground typing ([#4835](https://github.com/trycua/cua/issues/4835)) ([c90e946](https://github.com/trycua/cua/commit/c90e94662e9980b1b575512a9da9ae8710e28f69))
* **cua-driver:** background mouse events always carry explicit modifier flags on macOS ([#5051](https://github.com/trycua/cua/issues/5051)) ([f87f191](https://github.com/trycua/cua/commit/f87f1915270afe8b645036d698809f35cbe5721c))
* **cua-driver:** break same-name ties by exact role and the acting tool in run_actions finds ([#4863](https://github.com/trycua/cua/issues/4863)) ([2ad9d62](https://github.com/trycua/cua/commit/2ad9d62a6634b6bb5bb9a7c8b8ecce11bb359770))
* **cua-driver:** click on macOS refuses an unknown AX action name instead of pressing the element, and accepts show_alternate_ui / show_default_ui. Behaviour change ([e1ed4f4](https://github.com/trycua/cua/commit/e1ed4f41cdc0bf77dc7d7e8f828ae775c75bf834))
* **cua-driver:** close the staging handle before removing it on Windows ([#4979](https://github.com/trycua/cua/issues/4979)) ([371848e](https://github.com/trycua/cua/commit/371848e8c41118fb8a0a27c5af0e892b8a980d85))
* **cua-driver:** do not report a submitted type_text as partial delivery ([#4741](https://github.com/trycua/cua/issues/4741)) ([aa7a31a](https://github.com/trycua/cua/commit/aa7a31a5f3633249db69f766256b1749feb7a652))
* **cua-driver:** document macOS trusted background limitation ([#4986](https://github.com/trycua/cua/issues/4986)) ([a130c4d](https://github.com/trycua/cua/commit/a130c4d48d8361c870c1423aae74ec5720f79fa9))
* **cua-driver:** drop the foreground resend hint from delivered macOS hotkeys ([#4982](https://github.com/trycua/cua/issues/4982)) ([206c026](https://github.com/trycua/cua/commit/206c026490524af63c169410f4e4271dd27d394b))
* **cua-driver:** exit 64 for cua-driver extension usage errors ([#4959](https://github.com/trycua/cua/issues/4959)) ([c3cd340](https://github.com/trycua/cua/commit/c3cd340d7a8196a71c51664f0eadac80a9f5c36b))
* **cua-driver:** ignore hidden helper windows and serialize foreground focus on macOS ([#4821](https://github.com/trycua/cua/issues/4821)) ([144ec6a](https://github.com/trycua/cua/commit/144ec6a41b23e4def7deffd56c23c511f80e18fa))
* **cua-driver:** in-repo callers (Spaces permission approver, macOS image probe, cua-s1, Hyprland proofs, jev-use and samples) ask get_window_state for `elements` explicitly; the operate guide has a "Before updating to 0.35" checklist (https://cua.ai/docs/cua-driver/guides/operate#before-updating-to-035) ([#4913](https://github.com/trycua/cua/issues/4913)) ([fbd031c](https://github.com/trycua/cua/commit/fbd031c0cd8c4750754cf3066190b9d4caad3783))
* **cua-driver:** keep a failed run_actions report readable within client error limits ([#4897](https://github.com/trycua/cua/issues/4897)) ([5a364bb](https://github.com/trycua/cua/commit/5a364bbe60e1f8a901ceacd889606b6367dc96ab))
* **cua-driver:** keep the user's key window during background work on macOS ([#4943](https://github.com/trycua/cua/issues/4943)) ([e321277](https://github.com/trycua/cua/commit/e321277644369e179798f07cfdad07499ded63e9))
* **cua-driver:** let a get_window_state query search the whole window ([#4855](https://github.com/trycua/cua/issues/4855)) ([902934b](https://github.com/trycua/cua/commit/902934b6489d49257be6645db49f4989443db8fc))
* **cua-driver:** let embedded hosts disable the daemon update check ([#4985](https://github.com/trycua/cua/issues/4985)) ([8af227e](https://github.com/trycua/cua/commit/8af227e42cedb6d2b7f227e0c3b508f9a5836ea7))
* **cua-driver:** list the menu items when an invoke_menu segment is missing ([#4857](https://github.com/trycua/cua/issues/4857)) ([54656d6](https://github.com/trycua/cua/commit/54656d61fed6a0431ba356689ce6664e403c8e5e))
* **cua-driver:** macOS reverts a background target's self-activation (Chrome on cmd+L, GnuCash on a double-click) within tens of milliseconds and gives the user's window key focus back; pixel double_click now goes through click. Behaviour change: the pixel double_click result reads "Posted double-click to pid …", and it needs a get_window_state screenshot of the window first, like click (CUA-1341) ([#4976](https://github.com/trycua/cua/issues/4976)) ([5458c77](https://github.com/trycua/cua/commit/5458c77b04a6e5e7a099929e0c4d4366e83dd403))
* **cua-driver:** make run_actions take the shapes models send and recover from stale targets ([#4859](https://github.com/trycua/cua/issues/4859)) ([6e74bfa](https://github.com/trycua/cua/commit/6e74bfadd82790312f0ab46ae7ed48027f8aca56))
* **cua-driver:** move macOS windows on another Space with set_window_frame ([#4636](https://github.com/trycua/cua/issues/4636)) ([7808a55](https://github.com/trycua/cua/commit/7808a55e90c60a8b57a63236ca3e677654408e9a))
* **cua-driver:** move_cursor with a window target on macOS reads window screenshot pixels and moves only the agent cursor; a background app sees no hover, and the result says so. Behaviour change (CUA-1342) ([#4977](https://github.com/trycua/cua/issues/4977)) ([29823dd](https://github.com/trycua/cua/commit/29823dd6b556cb893cdc5fdbeb687eb18d1c8f54))
* **cua-driver:** normalize Windows skill junction paths ([#4983](https://github.com/trycua/cua/issues/4983)) ([9579e56](https://github.com/trycua/cua/commit/9579e561613bbe7f7253fb561ae3ae4041c2cab3))
* **cua-driver:** on Linux, set_value selects GTK combo-box options through AT-SPI Selection, closes any popup its keyboard fallback opens, and no longer fails that fallback with action_outcome_mismatch ([#4775](https://github.com/trycua/cua/issues/4775)) ([598f6de](https://github.com/trycua/cua/commit/598f6de7a78c291d7bbc8c8845c65f43b1fccbb0))
* **cua-driver:** on macOS, accept element_token without pid and say what to do after refusals ([#4739](https://github.com/trycua/cua/issues/4739)) ([3931962](https://github.com/trycua/cua/commit/3931962cc76f7f1f62774da9ad87696f48e31a5e))
* **cua-driver:** on macOS, set_value and type_text's accessibility write into a document's text area now also send a net-zero key edit (space, backspace) so the document registers the change and saves it; before, TextEdit kept the old content (Bench v2 DS-07). Behaviour change: one extra "Typing" undo step ([#4989](https://github.com/trycua/cua/issues/4989)) ([adadbe2](https://github.com/trycua/cua/commit/adadbe2f53b9227f95493d2a9a28a2911177001e))
* **cua-driver:** on macOS, set_value selects options of AppKit and Chromium pop-up buttons ([#4740](https://github.com/trycua/cua/issues/4740)) ([8481162](https://github.com/trycua/cua/commit/848116252c5f3a1b6f5458e5454904b2780eb1f9))
* **cua-driver:** on Windows and Linux, accept element_token without pid; a stale token is refused as stale_element_token ([#4773](https://github.com/trycua/cua/issues/4773)) ([12365b3](https://github.com/trycua/cua/commit/12365b36d41417cae34eb0f90b49e8eaf023ac51))
* **cua-driver:** on Windows, set_value on a native combo box selects the option (or types into an editable one) so the app's change handlers run, and refuses an unknown option ([#4774](https://github.com/trycua/cua/issues/4774)) ([69ebe4b](https://github.com/trycua/cua/commit/69ebe4bfbac69778c1c03cdae1178f09f8144936))
* **cua-driver:** one-turn route for background-refused batch steps and index-less name misses ([#4891](https://github.com/trycua/cua/issues/4891)) ([0188a55](https://github.com/trycua/cua/commit/0188a554de27774f62c3d3ba5c9e24a0618d41e2))
* **cua-driver:** pace Windows foreground type_text one readable unit at a time ([#4901](https://github.com/trycua/cua/issues/4901)) ([e63171f](https://github.com/trycua/cua/commit/e63171fabe7df77c0dddef9ca0aaa309e62ec33d))
* **cua-driver:** pass CUA_DRIVER_RS_ENABLE_WAYLAND through to embedded hosts ([#4877](https://github.com/trycua/cua/issues/4877)) ([07cbc6c](https://github.com/trycua/cua/commit/07cbc6cd45abafaf12a554ab46bee09a1c0dc63b))
* **cua-driver:** point a background-disabled invoke_menu refusal at the foreground shortcut ([#5055](https://github.com/trycua/cua/issues/5055)) ([eccbce9](https://github.com/trycua/cua/commit/eccbce9778b0cb472b93ba1918cdf9b5c6d7d627))
* **cua-driver:** post a background right click once on macOS ([#4690](https://github.com/trycua/cua/issues/4690)) ([0b90b6f](https://github.com/trycua/cua/commit/0b90b6f4af6885ecbe696a6b33a3ad63773183d4))
* **cua-driver:** post a mouse-moved event after a desktop pointer warp on macOS ([#4854](https://github.com/trycua/cua/issues/4854)) ([7de3dbc](https://github.com/trycua/cua/commit/7de3dbcfbd70bc923f170acbbe571ec5faa2f0ea))
* **cua-driver:** prevent Linux accessibility-bus deadlocks ([#4903](https://github.com/trycua/cua/issues/4903)) ([e3ad831](https://github.com/trycua/cua/commit/e3ad8319a7742f8e346d52f492b4ba1278e9c2d1))
* **cua-driver:** publish Vertex-compatible tool input schemas ([#4888](https://github.com/trycua/cua/issues/4888)) ([9f78f0e](https://github.com/trycua/cua/commit/9f78f0e4f598866f210f069e7e66b27a19c661f7))
* **cua-driver:** put the user's window back above a background target that opens a menu on macOS ([#4955](https://github.com/trycua/cua/issues/4955)) ([984e5f9](https://github.com/trycua/cua/commit/984e5f9c5c5a39185e7d0e03f3d6937e44503c31))
* **cua-driver:** reap finished daemon connection tasks ([#4980](https://github.com/trycua/cua/issues/4980)) ([e3b4012](https://github.com/trycua/cua/commit/e3b40126cdeb264e5b09e3b0e646ee30e687c098))
* **cua-driver:** refuse background existing-profile attach on macOS instead of bringing Chrome forward ([#5007](https://github.com/trycua/cua/issues/5007)) ([e1a6396](https://github.com/trycua/cua/commit/e1a6396b42a0f0dae992a79560522aefbd53cf8c))
* **cua-driver:** refuse background pixel clicks LibreOffice cannot receive ([#4864](https://github.com/trycua/cua/issues/4864)) ([49e924c](https://github.com/trycua/cua/commit/49e924c4632882134b204b2e8a0ce8fae44418df))
* **cua-driver:** refuse background submits into a Chromium address bar ([#4856](https://github.com/trycua/cua/issues/4856)) ([3532ba5](https://github.com/trycua/cua/commit/3532ba53f9473f56be17d4c022b5cb69e4ef557e))
* **cua-driver:** remove lean-read failure modes and make batching the default path ([#4812](https://github.com/trycua/cua/issues/4812)) ([b869593](https://github.com/trycua/cua/commit/b86959306a92dec1598f15df80249497e7ea3a85))
* **cua-driver:** repair non-native Linux tool registry ([#4715](https://github.com/trycua/cua/issues/4715)) ([6f7ed59](https://github.com/trycua/cua/commit/6f7ed59138c36ff92370bda915dd99395c97b00a))
* **cua-driver:** resolve latest release without the rate-limited REST API ([#4757](https://github.com/trycua/cua/issues/4757)) ([a2b3182](https://github.com/trycua/cua/commit/a2b3182eac9830d7935e8a459939ec9357a856b7)), closes [#4755](https://github.com/trycua/cua/issues/4755)
* **cua-driver:** run menu-bar item tokens as invoke_menu and keep rows for stale-token re-finds ([#4886](https://github.com/trycua/cua/issues/4886)) ([4c2403f](https://github.com/trycua/cua/commit/4c2403fc557492cbd1e8018a0f2104cdcd6fd838))
* **cua-driver:** say macOS list_apps omits unknown fields, and test it ([#4925](https://github.com/trycua/cua/issues/4925)) ([8cd4d2c](https://github.com/trycua/cua/commit/8cd4d2cac58b1590b7bcd463f07a6aafde391d5d))
* **cua-driver:** say when a tooltip needs the app under the pointer active ([#4865](https://github.com/trycua/cua/issues/4865)) ([7dbead0](https://github.com/trycua/cua/commit/7dbead00a2ac914a7b118901d8dd9606a27eb076))
* **cua-driver:** screenshot windows on another Space on macOS (CUA-1351) ([#4996](https://github.com/trycua/cua/issues/4996)) ([a1637f5](https://github.com/trycua/cua/commit/a1637f5e2d7ed156f4f74130484c3ea9140bec3f))
* **cua-driver:** scroll Electron windows in the background through accessibility ([#4861](https://github.com/trycua/cua/issues/4861)) ([ea32762](https://github.com/trycua/cua/commit/ea32762c9207912eaa73622fda62835d9aef6206))
* **cua-driver:** set_value on macOS fails with write_not_applied when the read-back shows the value did not move (LibreOffice Calc cells), instead of returning "Sent (unverified)". Behaviour change ([#4977](https://github.com/trycua/cua/issues/4977)) ([29823dd](https://github.com/trycua/cua/commit/29823dd6b556cb893cdc5fdbeb687eb18d1c8f54))
* **cua-driver:** the macOS background drag refusal names non-drag routes first ([#4977](https://github.com/trycua/cua/issues/4977)) ([29823dd](https://github.com/trycua/cua/commit/29823dd6b556cb893cdc5fdbeb687eb18d1c8f54))
* **cua-driver:** wait for EIS to acknowledge libei input before replying ([#4880](https://github.com/trycua/cua/issues/4880)) ([9487b0f](https://github.com/trycua/cua/commit/9487b0f895a278aa679153e667c5bc6231f792d6))
* **cua-driver:** wait for the keymap restore before closing the connection ([#4981](https://github.com/trycua/cua/issues/4981)) ([160ac57](https://github.com/trycua/cua/commit/160ac57df22df948f4c2eaf42acc5c80a5dc2598))


### Performance Improvements

* **cua-driver:** cap macOS screenshots at 1366 px by default, desktop captures included ([#4917](https://github.com/trycua/cua/issues/4917)) ([c4d0f62](https://github.com/trycua/cua/commit/c4d0f62557edcdc2be02b384b633b742fd155bd7))
* **cua-driver:** filter list_windows by app and steer discovery away from host-wide lists ([#4916](https://github.com/trycua/cua/issues/4916)) ([5e638b2](https://github.com/trycua/cua/commit/5e638b2113f7105b93e0cccf4477e4080995f717))
* **cua-driver:** front-load efficient workflow, trim hot tool descriptions (CUA-1195, CUA-1198) ([#4742](https://github.com/trycua/cua/issues/4742)) ([c076293](https://github.com/trycua/cua/commit/c0762938ba76b4f2f03472e01fe7da9025fb3673))
* **cua-driver:** leaner window reads: collapse closed menus, drop noise rows and metadata ([#4892](https://github.com/trycua/cua/issues/4892)) ([c1c2b5f](https://github.com/trycua/cua/commit/c1c2b5fee428c3a39bebe5e77549c3d3525a608d))
* **cua-driver:** return quiet actions after 300 ms instead of the full 1 s window watch ([#4915](https://github.com/trycua/cua/issues/4915)) ([fb83f98](https://github.com/trycua/cua/commit/fb83f9848cd52f49f3a3d5252d1af69ca0f5a442))
* **cua-driver:** reuse one session-bus connection for the GNOME helper ([#4879](https://github.com/trycua/cua/issues/4879)) ([48cc491](https://github.com/trycua/cua/commit/48cc491463491c55287f86a552989e8c19e72583))

## [0.34.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.33.4...cua-driver-rs-v0.34.0) (2026-10-05)


### Features

* **cua-driver:** choose the cursor motion in start_session and a saved default ([#4670](https://github.com/trycua/cua/issues/4670)) ([75ac680](https://github.com/trycua/cua/commit/75ac6800d12d6de94320219a4d713436464efcb2))
* **cua-driver:** six agent cursor motion styles ([#4659](https://github.com/trycua/cua/issues/4659)) ([5e5370f](https://github.com/trycua/cua/commit/5e5370f7c9a57e9540eadc17c19b5bfeca0d9d91))


### Bug Fixes

* **cua-driver:** draw the comet trail from the arrow's body, not its tip ([#4673](https://github.com/trycua/cua/issues/4673)) ([9abf27b](https://github.com/trycua/cua/commit/9abf27b622e1cf544c95da4adc8b614ddf716313))
* **cua-driver:** prefer the owned macOS browser profile endpoint ([#4384](https://github.com/trycua/cua/issues/4384)) ([9966c8b](https://github.com/trycua/cua/commit/9966c8bd805465f1897540b289df6e09f1506217))
* **cua-driver:** scope macOS health permission guidance ([#4674](https://github.com/trycua/cua/issues/4674)) ([4addd86](https://github.com/trycua/cua/commit/4addd869b6a14b9f4d416de6e725adc7082c8eb7))
* **images:** keep Chromium tabs alive under gVisor on arm64 ([#4658](https://github.com/trycua/cua/issues/4658)) ([f68b806](https://github.com/trycua/cua/commit/f68b806024170205c63f4c65501a11e61042fa38))

## [0.33.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.33.3...cua-driver-rs-v0.33.4) (2026-10-05)


### Bug Fixes

* **cua-driver:** recognize captured Chinese browser consent ([#4590](https://github.com/trycua/cua/issues/4590)) ([9ccafc9](https://github.com/trycua/cua/commit/9ccafc981412b02c096fc5a4008d08b16cada8e7))
* **cua-driver:** support multi-monitor Hyprland desktops ([#4305](https://github.com/trycua/cua/issues/4305)) ([8674a68](https://github.com/trycua/cua/commit/8674a6832086a38c40ea59886b977a82a97645ad))

## [0.33.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.33.2...cua-driver-rs-v0.33.3) (2026-10-04)


### Bug Fixes

* **cua-driver:** drain committed consent work through timeout ([26560e5](https://github.com/trycua/cua/commit/26560e5ccc6bb7c06864377794790094a4c3171a))
* **cua-driver:** refuse set_value on Finder's Get Info Name field ([#4614](https://github.com/trycua/cua/issues/4614)) ([f8c292a](https://github.com/trycua/cua/commit/f8c292a95135d7c87d1f426bad3afa271a598f80)), closes [#4577](https://github.com/trycua/cua/issues/4577)
* **cua-driver:** settle started browser consent before claim completion ([d2d8d26](https://github.com/trycua/cua/commit/d2d8d263a924f425e835a1eeb5a7c0c6d9183d95))

## [0.33.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.33.1...cua-driver-rs-v0.33.2) (2026-10-04)


### Bug Fixes

* **cua-driver:** match "..." to the ellipsis in macOS menu paths ([#4578](https://github.com/trycua/cua/issues/4578)) ([a207d40](https://github.com/trycua/cua/commit/a207d402d0c645db5e71bde91c99ee10b8c9c8dc))
* **cua-driver:** repair native Hyprland foreground regressions ([#4396](https://github.com/trycua/cua/issues/4396)) ([51003ab](https://github.com/trycua/cua/commit/51003ab368f35c429dd9301975fb59e1ef80d72e))

## [0.33.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.33.0...cua-driver-rs-v0.33.1) (2026-10-03)


### Bug Fixes

* **cua-driver:** close remaining Claude cleanup safety gaps ([eb13682](https://github.com/trycua/cua/commit/eb136826b46adb68209ef72881bb469fad23c660))
* **cua-driver:** drain Windows foreground input before restoring focus ([#4500](https://github.com/trycua/cua/issues/4500)) ([c8edda0](https://github.com/trycua/cua/commit/c8edda06be53e13a759c69de125ce37189023954)), closes [#4477](https://github.com/trycua/cua/issues/4477)
* **cua-driver:** fail safely when Claude ownership cannot be inspected ([f7ff44a](https://github.com/trycua/cua/commit/f7ff44aba1e8807e82860cd90825f4c77fa3e6c1))
* **cua-driver:** keep idle X11 cursor overlays unmapped ([#4529](https://github.com/trycua/cua/issues/4529)) ([5e13eb7](https://github.com/trycua/cua/commit/5e13eb7777172587fa32ce2af1d78d7572b77f1a))
* **cua-driver:** keep the CLI fallback inside the ownership check ([762c223](https://github.com/trycua/cua/commit/762c223918d8bbfa11cce77320810e0c7ddb670d))
* **cua-driver:** keep the uninstaller parseable by bash 3.2 ([25c6cb1](https://github.com/trycua/cua/commit/25c6cb16eb9a2a4e35c25199bc358247185d3d6d))
* **cua-driver:** let verify_state read label-less display text on macOS ([#4531](https://github.com/trycua/cua/issues/4531)) ([15c6c24](https://github.com/trycua/cua/commit/15c6c24e23184f8e0388440ec52f3e4ee2fb58f3)), closes [#4526](https://github.com/trycua/cua/issues/4526)
* **cua-driver:** make Claude MCP cleanup path-owned ([cf31fc1](https://github.com/trycua/cua/commit/cf31fc1e0a616b8237337f4f363d591208fd8515))
* **cua-driver:** make the macOS background drag refusal explicit ([#4533](https://github.com/trycua/cua/issues/4533)) ([61ec8ac](https://github.com/trycua/cua/commit/61ec8ac1d80df191bccd7fc9e9275123a809b2f7)), closes [#4524](https://github.com/trycua/cua/issues/4524)
* **cua-driver:** make Windows MCP removal guidance ownership-safe ([4b2589c](https://github.com/trycua/cua/commit/4b2589cd87c3f139e55ef9b8e86a00654a6b3ba2))
* **cua-driver:** omit AX-less AppKit helper windows from macOS list_windows ([#4534](https://github.com/trycua/cua/issues/4534)) ([4635c06](https://github.com/trycua/cua/commit/4635c066808ba662c1d82a394592f707b4ad09ae)), closes [#4525](https://github.com/trycua/cua/issues/4525)
* **cua-driver:** preserve foreign dangling launcher ([c1800a0](https://github.com/trycua/cua/commit/c1800a06618a338eca0d2e1d136b67e40d258f8e))
* **cua-driver:** reject relative MCP commands as ownership evidence ([abc786c](https://github.com/trycua/cua/commit/abc786ca428222ef1e429f3a9e255a9953cb841c))
* **cua-driver:** remove UTF-8 BOM from Windows uninstaller ([e309dc1](https://github.com/trycua/cua/commit/e309dc15e8c92a4e7adbfce0aaa2aee5f1582540))
* **cua-driver:** scrub the Claude MCP registration the CLI actually creates ([558ddf0](https://github.com/trycua/cua/commit/558ddf0141c952337e0f4d3c2455474ce28e3adb))
* **cua-driver:** tie Claude MCP cleanup to actual release removal ([ff770f5](https://github.com/trycua/cua/commit/ff770f5d5211a5a5898a5a569cb84e4736000777))

## [0.33.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.32.0...cua-driver-rs-v0.33.0) (2026-10-03)


### Features

* **cua-driver:** auto-link skills for Pi ([#4049](https://github.com/trycua/cua/issues/4049)) ([402c6bd](https://github.com/trycua/cua/commit/402c6bd53bc2edee0555c5cd006d672a853c3d8e))
* **cua-driver:** let embedding hosts set the macOS key gap ([#3489](https://github.com/trycua/cua/issues/3489)) ([310cdfd](https://github.com/trycua/cua/commit/310cdfd589631bba98444d1e4e77ed03269e0d80))


### Bug Fixes

* **cua-driver:** accept verbatim and junctioned Windows browser installs ([#4467](https://github.com/trycua/cua/issues/4467)) ([07f2bfc](https://github.com/trycua/cua/commit/07f2bfce90396b85fc49711a82266a981b8fc317)), closes [#4345](https://github.com/trycua/cua/issues/4345)
* **cua-driver:** close the menu a failed macOS invoke_menu path opened ([#4484](https://github.com/trycua/cua/issues/4484)) ([154ca56](https://github.com/trycua/cua/commit/154ca5690350217f0824e004d04c031e5c411883))
* **cua-driver:** constrain element_token tool schemas ([#4318](https://github.com/trycua/cua/issues/4318)) ([db55739](https://github.com/trycua/cua/commit/db55739146476d2a5f6b34c8ccde4da6eab1dc3a))
* **cua-driver:** count an erroring macOS toggle press when its value moved ([#4485](https://github.com/trycua/cua/issues/4485)) ([ca59dc0](https://github.com/trycua/cua/commit/ca59dc0f15ace9c7c643042163bfd9086c88d9e8)), closes [#3835](https://github.com/trycua/cua/issues/3835)
* **cua-driver:** deduplicate macOS browser setup identities ([#4466](https://github.com/trycua/cua/issues/4466)) ([51b9255](https://github.com/trycua/cua/commit/51b925522e2e811edb2d13a51a92780a5a0e12ac))
* **cua-driver:** extend first Linux snapshot budget ([#4375](https://github.com/trycua/cua/issues/4375)) ([920a42f](https://github.com/trycua/cua/commit/920a42f1043a04400924f797d5430543a0ff99ad))
* **cua-driver:** map Windows browser window rect into Chromium DIP layout ([#4506](https://github.com/trycua/cua/issues/4506)) ([1974811](https://github.com/trycua/cua/commit/197481193955970de22857caaaaa87c146a0373c)), closes [#4428](https://github.com/trycua/cua/issues/4428)
* **cua-driver:** point the macOS CDP-port error at browser_prepare, not launch_app flags ([#2931](https://github.com/trycua/cua/issues/2931)) ([f0447fa](https://github.com/trycua/cua/commit/f0447fad70e1b151bcc8226f3889236cf1135cae))
* **cua-driver:** rank titled macOS launch windows first ([#4048](https://github.com/trycua/cua/issues/4048)) ([b02ed97](https://github.com/trycua/cua/commit/b02ed97a76774faa2be269663877a6816f25c3b6))
* **cua-driver:** re-resolve visible windows on a stale Space view ([#4509](https://github.com/trycua/cua/issues/4509)) ([f105145](https://github.com/trycua/cua/commit/f105145fab23968262e4ec82934a15de814317b8)), closes [#4437](https://github.com/trycua/cua/issues/4437)
* **cua-driver:** refuse ambiguous macOS browser AppleScript ([#4051](https://github.com/trycua/cua/issues/4051)) ([fb33104](https://github.com/trycua/cua/commit/fb33104d2e7468a9210425479d9c942565fbbbe8))
* **cua-driver:** refuse set_value on Finder file name cells instead of confirming a rename that never happened ([#4483](https://github.com/trycua/cua/issues/4483)) ([323af7c](https://github.com/trycua/cua/commit/323af7c39876a4464ad6c4ce2acf1cf17b049921)), closes [#4469](https://github.com/trycua/cua/issues/4469)
* **cua-driver:** report recoverable UIA timeouts as warnings ([#3959](https://github.com/trycua/cua/issues/3959)) ([59c1f4b](https://github.com/trycua/cua/commit/59c1f4ba2fa6b6c868a1331f8e7df6d7ee94790c))
* **cua-driver:** resolve sheet elements to their parent window ([#4507](https://github.com/trycua/cua/issues/4507)) ([030d5a0](https://github.com/trycua/cua/commit/030d5a0c05e0ce0684a051452c7b1ff618de66cd)), closes [#4392](https://github.com/trycua/cua/issues/4392)
* **cua-driver:** support rotated Hyprland outputs ([#3969](https://github.com/trycua/cua/issues/3969)) ([69cf20a](https://github.com/trycua/cua/commit/69cf20a32d3a660bad9a3f7e3e99ab13fbca86f7))
* **cua-driver:** validate get_window_state window via exact Win32 lookup ([#4505](https://github.com/trycua/cua/issues/4505)) ([fc6b4be](https://github.com/trycua/cua/commit/fc6b4beaa5345dc318f4f17e9a6be4b9188b5bb2)), closes [#4416](https://github.com/trycua/cua/issues/4416)
* **cua-driver:** validate Windows capture handles ([#4333](https://github.com/trycua/cua/issues/4333)) ([0293791](https://github.com/trycua/cua/commit/029379139cf976de40f325ee4db94972bc2f74a0))

## [0.32.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.31.0...cua-driver-rs-v0.32.0) (2026-10-01)


### Features

* merge updated sdk from cua-staging ([#4397](https://github.com/trycua/cua/issues/4397)) ([9166817](https://github.com/trycua/cua/commit/9166817485ae53f3966935c13878a8196d79a399))


### Bug Fixes

* **cua-driver:** list #4418 and #4421 in the 0.32.0 changelog ([#4425](https://github.com/trycua/cua/issues/4425))
* **cua-driver:** list every windowed instance of a bundle in macOS list_apps ([#4421](https://github.com/trycua/cua/issues/4421)) ([29c5465](https://github.com/trycua/cua/commit/29c54656ccf6bf8490461768a0fac3096eb91e5c))
* **installers:** hash downloads with .NET and load Windows PowerShell's own modules, so update --apply works from pwsh 7 ([#4418](https://github.com/trycua/cua/issues/4418)) ([a22426a](https://github.com/trycua/cua/commit/a22426adac1980dae7a44dde2f6446a8da39b99c))
* **cua-driver:** keep Windows update --apply from killing its own installer ([#4398](https://github.com/trycua/cua/issues/4398)) ([93d0f7a](https://github.com/trycua/cua/commit/93d0f7af24b1561f98f6a85cd20ca2b35f37db35))
* **cua-driver:** run the cursor event loop when PiP is enabled ([#4304](https://github.com/trycua/cua/issues/4304)) ([5933507](https://github.com/trycua/cua/commit/5933507e73be299f0d7d7e4d7a600950da7b09e3))

## [0.31.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.30.4...cua-driver-rs-v0.31.0) (2026-09-29)


### ⚠ BREAKING CHANGES

* **cua-driver:** resolve element tokens against a snapshot store invalidated on read ([#3873](https://github.com/trycua/cua/issues/3873))

### Bug Fixes

* **cua-driver:** accept every Enter-key spelling in the Linux terminal gate ([#3658](https://github.com/trycua/cua/issues/3658)) ([f1d8388](https://github.com/trycua/cua/commit/f1d8388714bb300da9f01775154a7d064ccead3e))
* **cua-driver:** allow Hyprland foreground typing with Num Lock and keymap options ([#3970](https://github.com/trycua/cua/issues/3970)) ([7954a1c](https://github.com/trycua/cua/commit/7954a1c089b386e15aa22d30cf004c7b175ccae1))
* **cua-driver:** honor modifiers during X11 drags ([#3618](https://github.com/trycua/cua/issues/3618)) ([8157888](https://github.com/trycua/cua/commit/815788869898c2df14d102802899f0cf51b04631))
* **cua-driver:** keep the Windows autostart task when an isolated install or failed registration would remove it ([#4284](https://github.com/trycua/cua/issues/4284)) ([f7469d3](https://github.com/trycua/cua/commit/f7469d3fd6bd18c572d599f8f79bcf0b6c0060a4))
* **cua-driver:** report live running state for accessory apps ([#3456](https://github.com/trycua/cua/issues/3456)) ([0d61146](https://github.com/trycua/cua/commit/0d61146a4c6be5ed3c4b2f47e5628fbe96560eca))
* **cua-driver:** report native Wayland modified-drag refusals with a stable code ([#4360](https://github.com/trycua/cua/issues/4360)) ([62cdfbc](https://github.com/trycua/cua/commit/62cdfbcd9356cf2e1b47ab09fee94eddd1d881cc))
* **cua-driver:** resolve element tokens against a snapshot store invalidated on read ([#3873](https://github.com/trycua/cua/issues/3873)) ([61f1c0a](https://github.com/trycua/cua/commit/61f1c0ab255a1a39e675d93341cd50c0ceb2027e))
* **cua-driver:** reveal the agent cursor for keyboard-first actions ([#4287](https://github.com/trycua/cua/issues/4287)) ([2d0431f](https://github.com/trycua/cua/commit/2d0431fb00962c50349ca1a25247e8b502db679b))
* **cua-driver:** send a real key repeat rate on Hyprland agent keyboards ([#4358](https://github.com/trycua/cua/issues/4358)) ([065a660](https://github.com/trycua/cua/commit/065a660f21fdd315928cd7afedfbb9d778f6eb65)), closes [#4257](https://github.com/trycua/cua/issues/4257)
* **cua-driver:** ship the Hyprland plugin keyboard sources in release kits and test them in CI ([#4310](https://github.com/trycua/cua/issues/4310)) ([0e7ad50](https://github.com/trycua/cua/commit/0e7ad50a5796846a10d9b1c53ce2d29591027d8b))
* **cua-driver:** wait for a launching macOS app before its first snapshot ([#4309](https://github.com/trycua/cua/issues/4309)) ([1cb7b6f](https://github.com/trycua/cua/commit/1cb7b6fb2415b6d12978d2dfa3ecda0b07075c72))

## [0.30.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.30.3...cua-driver-rs-v0.30.4) (2026-09-28)


### Bug Fixes

* **cua-driver:** anchor theme transforms at hotspot ([#4246](https://github.com/trycua/cua/issues/4246)) ([b0ebd91](https://github.com/trycua/cua/commit/b0ebd915daf85beeb8e3301a2ae83df8d4499752))
* **cua-driver:** capture X11 DirectColor window colors ([#3758](https://github.com/trycua/cua/issues/3758)) ([0dd44d6](https://github.com/trycua/cua/commit/0dd44d62226fe09dd2ee1a5bf0952d4572077b83))
* **cua-driver:** drop schemars uint/float formats from contract schema ([#3462](https://github.com/trycua/cua/issues/3462)) ([efd75df](https://github.com/trycua/cua/commit/efd75df76f2ccdc2f9c63ca8fb65e0356a46a1b4))
* **cua-driver:** keep a foreground key chord's modifiers on its base key ([#3855](https://github.com/trycua/cua/issues/3855)) ([f71044a](https://github.com/trycua/cua/commit/f71044a940b8eb5c604e461157bd9e64adefcf5a)), closes [#3849](https://github.com/trycua/cua/issues/3849)
* **cua-driver:** preserve delivered X11 mouse click timing ([#3762](https://github.com/trycua/cua/issues/3762)) ([1db9aca](https://github.com/trycua/cua/commit/1db9aca009b79f9462e28949ef68e07487d9a118))
* **cua-driver:** render browser cursor on Linux ([#3778](https://github.com/trycua/cua/issues/3778)) ([b75b0b0](https://github.com/trycua/cua/commit/b75b0b08c947e7d9b2a400e33694566771f9910d))
* **cua-driver:** scope trajectory recording to the session that started it ([#3632](https://github.com/trycua/cua/issues/3632)) ([758488e](https://github.com/trycua/cua/commit/758488e582b7e48a396b44416135b45d2769fdfc))
* **cua-driver:** support fractionally scaled Hyprland desktops ([#4244](https://github.com/trycua/cua/issues/4244)) ([3034435](https://github.com/trycua/cua/commit/3034435724d4621679f9e99f4dc0d348d6a684ef))
* **cua-driver:** verify a raised window on its display, not global order ([#3785](https://github.com/trycua/cua/issues/3785)) ([0a91a11](https://github.com/trycua/cua/commit/0a91a118675bf8d7c36f43e096275952c2225770))

## [0.30.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.30.2...cua-driver-rs-v0.30.3) (2026-09-28)


### Bug Fixes

* **cua-driver:** confirm X11 foreground actions that close a window when focus parks on the WM ([#4248](https://github.com/trycua/cua/issues/4248)) ([55c7f27](https://github.com/trycua/cua/commit/55c7f27b19e8c688cb45911425edee798f77fb28))
* **cua-driver:** diagnose file-descriptor exhaustion during macOS browser inspection ([#3889](https://github.com/trycua/cua/issues/3889)) ([da9af53](https://github.com/trycua/cua/commit/da9af5392ead4f04c2743cf6119c638cb81194f6))
* **cua-driver:** diagnose Windows SSH pipe access ([#3318](https://github.com/trycua/cua/issues/3318)) ([92db289](https://github.com/trycua/cua/commit/92db2899a9dfe2ef44fe5fdfb38cf3ac67cd4deb))
* **cua-driver:** drop the boolean enum from verify_state for Gemini clients ([#4229](https://github.com/trycua/cua/issues/4229)) ([919f1d5](https://github.com/trycua/cua/commit/919f1d517b504115af79e81b1a0c892cca4132c8))
* **cua-driver:** fail autostart enable when the UAC prompt is declined ([#3180](https://github.com/trycua/cua/issues/3180)) ([cb74f56](https://github.com/trycua/cua/commit/cb74f56d76b8371d41aeccb0d764ab570237459a))
* **cua-driver:** handle consent for fresh browser claims ([#3288](https://github.com/trycua/cua/issues/3288)) ([a00aec2](https://github.com/trycua/cua/commit/a00aec22cf96a86c27599ed829e5ac2a7022f491))
* **cua-driver:** ignore daemon windows in change detection ([#1784](https://github.com/trycua/cua/issues/1784)) ([dee3d52](https://github.com/trycua/cua/commit/dee3d5225cf85ba94f67f4190d7d381dcf31abb7))
* **cua-driver:** invoke a menu on a window that is not already in front ([#3781](https://github.com/trycua/cua/issues/3781)) ([8ec1de4](https://github.com/trycua/cua/commit/8ec1de4761690c164a598a990625ac3711493820))
* **cua-driver:** keep schema properties named title or description ([#3827](https://github.com/trycua/cua/issues/3827)) ([1052ad8](https://github.com/trycua/cua/commit/1052ad8fe9497d817ff8ee947cdec636382559af)), closes [#3802](https://github.com/trycua/cua/issues/3802)
* **cua-driver:** keep the Windows daemon accepting after a failed pipe instance ([#4279](https://github.com/trycua/cua/issues/4279)) ([49b7fb3](https://github.com/trycua/cua/commit/49b7fb324bd1b811d7c1b2b235977d6a6d52d0ae))
* **cua-driver:** launch apps with a standard-user token from an elevated Windows Driver ([#4282](https://github.com/trycua/cua/issues/4282)) ([002b936](https://github.com/trycua/cua/commit/002b9365557667c5e999c77a438e329e5accfcb2)), closes [#3607](https://github.com/trycua/cua/issues/3607)
* **cua-driver:** lazily initialize macos clipboard ([#3025](https://github.com/trycua/cua/issues/3025)) ([c3687bd](https://github.com/trycua/cua/commit/c3687bd8dffb90bcdd1670470e50eeb11db5d106))
* **cua-driver:** let SDK hosts bound the post-action window poll ([#3946](https://github.com/trycua/cua/issues/3946)) ([990a2d1](https://github.com/trycua/cua/commit/990a2d1f17b27129bb05e9cebc68e4f5ebc0305b))
* **cua-driver:** make Windows listener discovery locale independent ([#3275](https://github.com/trycua/cua/issues/3275)) ([ed00ede](https://github.com/trycua/cua/commit/ed00ede10ec65fd605812959347399ae7cee3c6a))
* **cua-driver:** map standalone Wayland modifier keys ([#3659](https://github.com/trycua/cua/issues/3659)) ([b1bd49c](https://github.com/trycua/cua/commit/b1bd49ce1dccb6fa5cdff1306f3e63e4b3163cbf))
* **cua-driver:** mark the left Windows key as extended ([#4046](https://github.com/trycua/cua/issues/4046)) ([e955fb1](https://github.com/trycua/cua/commit/e955fb1b52dcfb924043eb4a38c656b24cc10840))
* **cua-driver:** move fixed-size macOS windows with set_window_frame ([#4133](https://github.com/trycua/cua/issues/4133)) ([770bf22](https://github.com/trycua/cua/commit/770bf22db4cce624a512357eaa992ea23dfea32b)), closes [#4114](https://github.com/trycua/cua/issues/4114)
* **cua-driver:** parse Windows signer names that contain commas ([#4273](https://github.com/trycua/cua/issues/4273)) ([160ae91](https://github.com/trycua/cua/commit/160ae91fc1f1d25583c79d7c0f51d2c4638b53a7)), closes [#4272](https://github.com/trycua/cua/issues/4272)
* **cua-driver:** recreate an idle-reclaimed unnamed session on its next call ([#4283](https://github.com/trycua/cua/issues/4283)) ([b0842f5](https://github.com/trycua/cua/commit/b0842f52665516db8f364af3c3bc51b4172e6afc))
* **cua-driver:** reject malformed tool arguments found by fuzzing ([#3777](https://github.com/trycua/cua/issues/3777)) ([38f56e4](https://github.com/trycua/cua/commit/38f56e4ae5c08e91a8d46f855f972e4ab5638a8e))
* **cua-driver:** report Linux kill_app success only after the process exits ([#4281](https://github.com/trycua/cua/issues/4281)) ([3470e23](https://github.com/trycua/cua/commit/3470e230a1f17ba3cf4d55721ad8a32a0e68faf0))
* **cua-driver:** report named Linux text fields' content as value ([#4292](https://github.com/trycua/cua/issues/4292)) ([7224b85](https://github.com/trycua/cua/commit/7224b85f62badb32a923e6ba655453072771ae87))
* **cua-driver:** report screenshot_frame_valid on successful Linux window captures ([#3814](https://github.com/trycua/cua/issues/3814)) ([9fe9520](https://github.com/trycua/cua/commit/9fe9520ef35775b1d056d7a2cc2be302ee5ac75c))
* **cua-driver:** resolve Windows shortcut environment targets ([#3975](https://github.com/trycua/cua/issues/3975)) ([1b58f46](https://github.com/trycua/cua/commit/1b58f4688e1b550ddf6950924c2e1ce70276ebe4))
* **cua-driver:** scope codesign --strict to symlinks in isolated-launch check ([#4059](https://github.com/trycua/cua/issues/4059)) ([d4585e8](https://github.com/trycua/cua/commit/d4585e86524192ffb5a69fd8f2e23bda98bd6dff))
* **cua-driver:** self-elevate the Windows local uninstaller ([#3178](https://github.com/trycua/cua/issues/3178)) ([09ffe7b](https://github.com/trycua/cua/commit/09ffe7b0df2316ed52da9b16e5990204f09ab245))
* **cua-driver:** skip Chromium targets without browser windows ([#3541](https://github.com/trycua/cua/issues/3541)) ([8381a05](https://github.com/trycua/cua/commit/8381a051072834a6a960571455ccfcc33bc143ae))
* **cua-driver:** skip unrepresentable Hyprland clients ([#4250](https://github.com/trycua/cua/issues/4250)) ([fbbb2d7](https://github.com/trycua/cua/commit/fbbb2d706bed5421f0761c61db8876e290fa5d86))
* **cua-driver:** wait for a cold Chromium tree before the first snapshot ([#3783](https://github.com/trycua/cua/issues/3783)) ([1e93424](https://github.com/trycua/cua/commit/1e93424e55fb28252f2112e2c683bdbb35cbda11))


### Performance Improvements

* **cua-driver:** skip verifier AX walk for screenshot evidence ([#4164](https://github.com/trycua/cua/issues/4164)) ([78c42a3](https://github.com/trycua/cua/commit/78c42a38ab27e61ca74d5ea53362f23eac8ef921))

## [0.30.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.30.1...cua-driver-rs-v0.30.2) (2026-09-27)


### Bug Fixes

* **cua-driver:** refresh the semantic page title after navigation ([#4261](https://github.com/trycua/cua/issues/4261)) ([9d24562](https://github.com/trycua/cua/commit/9d2456213f643817e414f5f97a9a76d1f5c73c56)), closes [#2959](https://github.com/trycua/cua/issues/2959) [#3577](https://github.com/trycua/cua/issues/3577)

## [0.30.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.30.0...cua-driver-rs-v0.30.1) (2026-09-26)


### Bug Fixes

* **cua-driver:** keep the agent cursor out of desktop captures ([#4199](https://github.com/trycua/cua/issues/4199)) ([fa5ded7](https://github.com/trycua/cua/commit/fa5ded76dc407af1c8a41413a0e556142135fddb)), closes [#4194](https://github.com/trycua/cua/issues/4194). This change is also contained in the `cua-driver-rs-v0.30.0` tag, whose release was never published.
* **cua-driver:** launch isolated browsers de-elevated from an elevated Windows Driver ([#4234](https://github.com/trycua/cua/issues/4234)) ([6650ac5](https://github.com/trycua/cua/commit/6650ac56c5912d60379805deb46a2ccc3cc749e3))

## [0.30.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.29.1...cua-driver-rs-v0.30.0) (2026-09-26)


### Features

* **cua-driver:** bound recording turn state capture and add start_recording budget options ([#4215](https://github.com/trycua/cua/issues/4215)) ([5b3d48d](https://github.com/trycua/cua/commit/5b3d48dfda23bde15ae1f2c150940defbdc64c21))


### Bug Fixes

* **cua-driver:** allow reinstalling the trusted extension catalog after removal ([#4212](https://github.com/trycua/cua/issues/4212)) ([0263cfe](https://github.com/trycua/cua/commit/0263cfebab9ebf5213adc97133294449aeb49e02)), closes [#4211](https://github.com/trycua/cua/issues/4211)
* **cua-driver:** attribute X11 windows without _NET_WM_PID via X-Resource ([#4214](https://github.com/trycua/cua/issues/4214)) ([a02df78](https://github.com/trycua/cua/commit/a02df78c40b3d2b8e8f44e1cc4a67d70c6efdef3)), closes [#3894](https://github.com/trycua/cua/issues/3894)
* **cua-driver:** explain elevated-token refusal of Windows isolated browsers ([#4178](https://github.com/trycua/cua/issues/4178)) ([ec96f96](https://github.com/trycua/cua/commit/ec96f96b48ed337ea917fc333c6bf7bdd040934c)), closes [#4177](https://github.com/trycua/cua/issues/4177)
* **cua-driver:** move the pointer for macOS foreground pixel clicks ([#4208](https://github.com/trycua/cua/issues/4208)) ([f0da502](https://github.com/trycua/cua/commit/f0da502ac3f477253dd08e87976a39cca274fd16)), closes [#4207](https://github.com/trycua/cua/issues/4207)
* **cua-driver:** polish CLI pipe, extension, schema, and output-path UX ([#4210](https://github.com/trycua/cua/issues/4210)) ([70b87b4](https://github.com/trycua/cua/commit/70b87b4f26d8bb217f32b4942a677024dbc2b651)), closes [#4209](https://github.com/trycua/cua/issues/4209)
* **cua-driver:** refuse Linux background clicks that only hit a Chromium frame ([#4188](https://github.com/trycua/cua/issues/4188)) ([7ee9b37](https://github.com/trycua/cua/commit/7ee9b37edc4ebc5f7f606682ae2699d1baa5d397))
* **cua-driver:** resolve the perception extension per parse on a live runtime ([#4197](https://github.com/trycua/cua/issues/4197)) ([e8777e6](https://github.com/trycua/cua/commit/e8777e6d6a997476cc254146ade31f772c56ec48)), closes [#4193](https://github.com/trycua/cua/issues/4193)
* **cua-driver:** wait for macOS recordings to finish writing before reporting them finalized ([#4238](https://github.com/trycua/cua/issues/4238)) ([7a0fe0b](https://github.com/trycua/cua/commit/7a0fe0b0ba6c58de586c863d79ef41976233b1e7)), closes [#4237](https://github.com/trycua/cua/issues/4237)

## [0.29.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.29.0...cua-driver-rs-v0.29.1) (2026-09-25)


### Bug Fixes

* **cua-driver:** finish Edge 153 session cleanup when its accessibility tree is briefly empty ([#4158](https://github.com/trycua/cua/issues/4158)) ([0b9a1bb](https://github.com/trycua/cua/commit/0b9a1bb46ffcc1dad600691b6623bd959758b07a)), closes [#4121](https://github.com/trycua/cua/issues/4121) [#4094](https://github.com/trycua/cua/issues/4094)
* **cua-driver:** keep a macOS selection when pixel typing into a focused field ([#4148](https://github.com/trycua/cua/issues/4148)) ([4ac7669](https://github.com/trycua/cua/commit/4ac7669ad63517cfea996a2e06a951f72e1503c1)), closes [#4125](https://github.com/trycua/cua/issues/4125) [#4094](https://github.com/trycua/cua/issues/4094)
* **cua-driver:** make macOS existing-profile browser setup finish reliably ([#4160](https://github.com/trycua/cua/issues/4160)) ([ccc6243](https://github.com/trycua/cua/commit/ccc6243ddb47ee400fca873cd5f0db89e4732f67))

## [0.29.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.28.4...cua-driver-rs-v0.29.0) (2026-09-25)


### Features

* **cua-driver:** let embedding hosts bound the post-action window observation ([#3929](https://github.com/trycua/cua/issues/3929)) ([1435052](https://github.com/trycua/cua/commit/1435052d6aacecb9f9514d06bf2c11bf202520eb)), closes [#3928](https://github.com/trycua/cua/issues/3928) [#4094](https://github.com/trycua/cua/issues/4094)


### Bug Fixes

* **cua-driver:** install the last signed macOS release ([#4150](https://github.com/trycua/cua/issues/4150)) ([fb7e972](https://github.com/trycua/cua/commit/fb7e9726d4ca2d9fe8b84f28b4db7c38d7fbc186))
* **cua-driver:** keep page results whose title suffix only resembles a browser name ([#4103](https://github.com/trycua/cua/issues/4103)) ([2743728](https://github.com/trycua/cua/commit/27437286e634d0ac420336bb65c438b47436c8ca)), closes [#4094](https://github.com/trycua/cua/issues/4094)
* **cua-driver:** keep the resting agent cursor animating on every platform ([#4131](https://github.com/trycua/cua/issues/4131)) ([7b4b595](https://github.com/trycua/cua/commit/7b4b595ef88dd3556e9e2649c903ae5fbdd15cb8))
* **cua-driver:** match the Chromium 153 Windows remote-debugging consent prompt ([#4145](https://github.com/trycua/cua/issues/4145)) ([47b0e89](https://github.com/trycua/cua/commit/47b0e89c43f38c0d395143ee10e587a0273817ab)), closes [#4121](https://github.com/trycua/cua/issues/4121) [#4094](https://github.com/trycua/cua/issues/4094)
* **cua-driver:** refuse to publish or bake an unsigned macOS release ([#4151](https://github.com/trycua/cua/issues/4151)) ([102a6c7](https://github.com/trycua/cua/commit/102a6c76a884dafd5c251d2e6ccc12df63afa77b)), closes [#4109](https://github.com/trycua/cua/issues/4109) [#4094](https://github.com/trycua/cua/issues/4094)
* **cua-driver:** report agent cursor state before the cursor first moves ([#4123](https://github.com/trycua/cua/issues/4123)) ([3dbe331](https://github.com/trycua/cua/commit/3dbe331f12e8caa8615950903ee974bb3338737a))
* **cua-driver:** report background_unavailable for Sway pixel scroll ([#4143](https://github.com/trycua/cua/issues/4143)) ([fe17a96](https://github.com/trycua/cua/commit/fe17a960cdd09e931437cf051b1ebeade15eca27)), closes [#4138](https://github.com/trycua/cua/issues/4138) [#4094](https://github.com/trycua/cua/issues/4094)
* **cua-driver:** report the same capture refusal codes on every platform ([#4111](https://github.com/trycua/cua/issues/4111)) ([8946c6d](https://github.com/trycua/cua/commit/8946c6d4987181ae65e66c5a101e4030113a75a9)), closes [#4094](https://github.com/trycua/cua/issues/4094)
* **cua-driver:** share browser DevTools parsing in core ([#4128](https://github.com/trycua/cua/issues/4128)) ([3fdb979](https://github.com/trycua/cua/commit/3fdb979a514613d5dbecd1ca7d58f90fea9667d9)), closes [#4094](https://github.com/trycua/cua/issues/4094)
* **cua-driver:** share delivery mode and admission helpers in core ([#4139](https://github.com/trycua/cua/issues/4139)) ([4a64cb4](https://github.com/trycua/cua/commit/4a64cb46f4be4458e2b1383ca1983260a609f46a))

## [0.28.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.28.3...cua-driver-rs-v0.28.4) (2026-09-24)


### Bug Fixes

* **cua-driver:** keep background input working on macOS windows in other Spaces ([#4068](https://github.com/trycua/cua/issues/4068)) ([9f5fb90](https://github.com/trycua/cua/commit/9f5fb906ca8a17f63321283c83f0904947b1b446))
* **cua-driver:** scope macOS off-Space AX window recovery ([#4085](https://github.com/trycua/cua/issues/4085)) ([2b824d4](https://github.com/trycua/cua/commit/2b824d4e09752b7dce67a2d8591e7ab7b30374aa))

## [0.28.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.28.2...cua-driver-rs-v0.28.3) (2026-09-24)


### Features

* **cua-driver:** add optional visual perception extension ([681bc44](https://github.com/trycua/cua/commit/681bc44807d1be81a4357f8e158f1c74a81d5a5b))
* **cua-driver:** land background and foreground input on X11 desktops (OSWorld) and budget get_window_state walks on every platform ([#3882](https://github.com/trycua/cua/issues/3882)) ([7ffcdf1](https://github.com/trycua/cua/commit/7ffcdf13e635e5ba871a9d75b1b2102c4f80fa3e))
* **cua-driver:** observe agent cursor moves/presses and report the system cursor shape ([#3883](https://github.com/trycua/cua/issues/3883)) ([7fe7c33](https://github.com/trycua/cua/commit/7fe7c33f741ee2dd5961ba80044d59f93b48ba47))


### Bug Fixes

* **cua-driver:** correlate Chromium profile window titles ([#4030](https://github.com/trycua/cua/issues/4030)) ([210efbc](https://github.com/trycua/cua/commit/210efbceb46bf1acb0f66985a098262445d91e93)), closes [#4029](https://github.com/trycua/cua/issues/4029)
* **cua-driver:** expose referenced MCP skill resources ([#4028](https://github.com/trycua/cua/issues/4028)) ([4eb8ab5](https://github.com/trycua/cua/commit/4eb8ab51e71b241316136805fe6191b7e2914e35))
* **cua-driver:** hint foreground escalation on unavailable UIA clicks ([#3888](https://github.com/trycua/cua/issues/3888)) ([2f52f65](https://github.com/trycua/cua/commit/2f52f65acee92bebff6c0c4ca0877aacb9fa5b6b))
* **cua-driver:** make skill workflows match runtime contracts ([#3719](https://github.com/trycua/cua/issues/3719)) ([6863ab6](https://github.com/trycua/cua/commit/6863ab6f11649f362d8c34401e19a46fe2a39a35))
* **cua-driver:** preserve observed X11 click identities ([#3864](https://github.com/trycua/cua/issues/3864)) ([27062ed](https://github.com/trycua/cua/commit/27062ed04a36a5aa1969fa44f58349d16f0bdc13))
* **cua-driver:** report daemon_running accurately from socket liveness ([#4019](https://github.com/trycua/cua/issues/4019)) ([27a318c](https://github.com/trycua/cua/commit/27a318c3a616f9ff19d24fe2acca7517c5f8fa7b))
* **cua-driver:** report surviving local install on uninstall ([#3021](https://github.com/trycua/cua/issues/3021)) ([625118a](https://github.com/trycua/cua/commit/625118a9076e51da2f57b6a5d475972030197443))
* **cua-driver:** rotate the perception extension signing key ([#4072](https://github.com/trycua/cua/issues/4072)) ([cf07615](https://github.com/trycua/cua/commit/cf0761552675c6fb020d5950ca7003c9a7e40997))
* **cua-driver:** stabilize Hyprland agent input ([f6be600](https://github.com/trycua/cua/commit/f6be60087b8d1bb3d0a822ea11736761b8b8ace0))

## [0.28.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.28.1...cua-driver-rs-v0.28.2) (2026-09-15)


### Bug Fixes

* **cua-driver:** capture macOS desktops without relying on PATH ([#3755](https://github.com/trycua/cua/issues/3755)) ([f67be12](https://github.com/trycua/cua/commit/f67be123e198f322ba22ead5aff54f2ed119b366))
* **cua-driver:** preserve semantic Hyprland AX scrolling ([#3820](https://github.com/trycua/cua/issues/3820)) ([72b8707](https://github.com/trycua/cua/commit/72b8707cfbdfa3cec5b3f563acdd62ac42aee266)), closes [#3819](https://github.com/trycua/cua/issues/3819)
* **cua-driver:** route background text through Hyprland input ([#3877](https://github.com/trycua/cua/issues/3877)) ([42d764b](https://github.com/trycua/cua/commit/42d764bb19e9873b581d7147453942484dc4839b))
* **cua-driver:** unify desktop snapshot identity and payload ownership ([#3616](https://github.com/trycua/cua/issues/3616)) ([a8a7b1e](https://github.com/trycua/cua/commit/a8a7b1e5e53fe8284de04dcac4f04c14b53fd0a1))

## [0.28.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.28.0...cua-driver-rs-v0.28.1) (2026-09-12)


### Bug Fixes

* **cua-driver:** exclude cursor overlay from foreground verification ([#3704](https://github.com/trycua/cua/issues/3704)) ([44c9d1f](https://github.com/trycua/cua/commit/44c9d1f6d5c9c41c04ab833f022a26d7a97b5ad0))
* **cua-driver:** link skills for fresh Codex and Claude installs ([#3742](https://github.com/trycua/cua/issues/3742)) ([95a361c](https://github.com/trycua/cua/commit/95a361cef318658a94280db7448b03d1933d2987))
* **cua-driver:** preserve X11 keyboard delivery and timing ([#3761](https://github.com/trycua/cua/issues/3761)) ([ce99b96](https://github.com/trycua/cua/commit/ce99b969f2af23c313f9e38aed980779debfe848))
* **cua-driver:** report encoder exit and shutdown timeout errors ([#3714](https://github.com/trycua/cua/issues/3714)) ([eca08d3](https://github.com/trycua/cua/commit/eca08d3144c663edba6cdd395bf9957b2b5a5209))
* **cua-driver:** restore embedded-host builds on macOS and Linux ([#3687](https://github.com/trycua/cua/issues/3687)) ([2dbc1c2](https://github.com/trycua/cua/commit/2dbc1c2cfbee5d25c9cea2dc37db80b98d4f9b00))

## [0.28.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.27.0...cua-driver-rs-v0.28.0) (2026-09-11)


### Features

* **cua-driver:** support modern stdio MCP and skills resources ([9dd3013](https://github.com/trycua/cua/commit/9dd3013fbdbc5ce403a7b383c4d69c9f4aac1f03))

## [0.27.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.26.1...cua-driver-rs-v0.27.0) (2026-09-11)


### Features

* **cua-driver:** share typed MCP connection across language bindings ([#3715](https://github.com/trycua/cua/issues/3715)) ([481f3ec](https://github.com/trycua/cua/commit/481f3ece21b89398e26d96fd87dee520b0118602))


### Bug Fixes

* **cua-driver:** eliminate duplicate Swift bridge symbols ([#3680](https://github.com/trycua/cua/issues/3680)) ([2ec5858](https://github.com/trycua/cua/commit/2ec5858d1142f2b8f0528053fe03bd191333e4f6))
* **cua-driver:** normalize repeated macOS consent labels ([#3706](https://github.com/trycua/cua/issues/3706)) ([4c96f24](https://github.com/trycua/cua/commit/4c96f24968ec3c7acc031af07651dbf7187636b7))
* **cua-driver:** retry safe Hyprland stale geometry refusals ([#3732](https://github.com/trycua/cua/issues/3732)) ([27078d8](https://github.com/trycua/cua/commit/27078d896498c87e6f662a75df07ed78250bb542))

## [0.26.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.26.0...cua-driver-rs-v0.26.1) (2026-09-10)


### Bug Fixes

* **cua-driver:** retain inert Hyprland pointer on desktop faults ([#3702](https://github.com/trycua/cua/issues/3702)) ([648c251](https://github.com/trycua/cua/commit/648c251400ebb356f6d7dbc3d0c835690b9bb4b4))

## [0.26.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.25.0...cua-driver-rs-v0.26.0) (2026-09-10)


### ⚠ BREAKING CHANGES

* **cua-driver:** ClickInput now requires target, position, and delivery_mode; click returns ActionResult directly and raises typed tool errors for refusals.

### Features

* **cua-driver:** carry typed envelopes through opt-in MCP streams ([#3692](https://github.com/trycua/cua/issues/3692)) ([1138b9b](https://github.com/trycua/cua/commit/1138b9bd1ed9858d7866259e38451e79af62c8df))
* **cua-driver:** expose typed native-window SDK flow ([#3683](https://github.com/trycua/cua/issues/3683)) ([75b04aa](https://github.com/trycua/cua/commit/75b04aac03ed6cb1e08c41b2384595e5c5ab2d9f))


### Bug Fixes

* **cua-driver:** admit typed remote window observation ([#3695](https://github.com/trycua/cua/issues/3695)) ([e08829b](https://github.com/trycua/cua/commit/e08829b8e5b53c69e83f256541b660024e0e71a9))

## [0.25.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.24.0...cua-driver-rs-v0.25.0) (2026-09-09)


### Features

* **cua-driver:** add bounded typed guest envelope receiver ([#3650](https://github.com/trycua/cua/issues/3650)) ([542c98f](https://github.com/trycua/cua/commit/542c98fafab2a75dfb8147493e0c12e65f8e7580))
* **cua-driver:** add private loopback envelope HTTP carrier ([#3653](https://github.com/trycua/cua/issues/3653)) ([c5898ef](https://github.com/trycua/cua/commit/c5898ef4bf092f3a47bc80e226a0016923b4739b))
* **cua-driver:** expose foreign remote envelope channels ([#3651](https://github.com/trycua/cua/issues/3651)) ([04559df](https://github.com/trycua/cua/commit/04559df66c0b9303c559fa575a78f036285bf7e7))
* **cua-driver:** integrate typed Driver access with Fleet Sandbox ([#3654](https://github.com/trycua/cua/issues/3654)) ([c9c29dc](https://github.com/trycua/cua/commit/c9c29dcffea354e3ae0cf75927845e79c9d38028))


### Bug Fixes

* **cua-driver:** correct macos click delivery and recording evidence ([#2907](https://github.com/trycua/cua/issues/2907)) ([467c103](https://github.com/trycua/cua/commit/467c103be28384502cdd77b9edd5ea46da0b8ded))
* **cua-driver:** leave pacman-managed updates to pacman ([#3636](https://github.com/trycua/cua/issues/3636)) ([00678fa](https://github.com/trycua/cua/commit/00678fa8ec8f0f371716993ae4a207df812ef667))
* **cua-driver:** preserve unavailable Windows UIA clicks ([#3671](https://github.com/trycua/cua/issues/3671)) ([7b7db5f](https://github.com/trycua/cua/commit/7b7db5f42898ac4f96f49aba1d46016bceeed7af))
* **cua-driver:** read macOS browser checkbox state ([#3404](https://github.com/trycua/cua/issues/3404)) ([b117093](https://github.com/trycua/cua/commit/b1170930589691fd1101f6943410f32e57bda8b6))
* **cua-driver:** recover slow Windows UIA health probes ([#3109](https://github.com/trycua/cua/issues/3109)) ([27736b3](https://github.com/trycua/cua/commit/27736b3ab97d9aed8bebaa548c3b08892bcb8ec5))

## [0.24.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.23.2...cua-driver-rs-v0.24.0) (2026-09-07)


### Features

* **cua-driver:** add qualified Hyprland isolated input ([#3572](https://github.com/trycua/cua/issues/3572)) ([c5a15f3](https://github.com/trycua/cua/commit/c5a15f3df3b29ffbe774de9f33d632fe75afec75))
* **cua-driver:** expose action names in get_window_state elements ([#3617](https://github.com/trycua/cua/issues/3617)) ([7e89120](https://github.com/trycua/cua/commit/7e89120c062476a97bf3403363b3087a0cf0a74c))
* **cua-driver:** let get_window_state skip the a11y tree and return capture metadata ([#3516](https://github.com/trycua/cua/issues/3516)) ([808c014](https://github.com/trycua/cua/commit/808c0142dc7c8c84cde3a0d1fc5118194898a7a3))


### Bug Fixes

* **cua-driver:** accept host identity in embedded health check ([#2170](https://github.com/trycua/cua/issues/2170)) ([8a3d79a](https://github.com/trycua/cua/commit/8a3d79aa79443ee3b821903c3e596463732ed18f))
* **cua-driver:** authenticate history requests lazily ([#3505](https://github.com/trycua/cua/issues/3505)) ([50f54be](https://github.com/trycua/cua/commit/50f54be5ba7e2dfe09d3738fec00dd394e9c44cc))
* **cua-driver:** drain daemon state on shutdown ([#3348](https://github.com/trycua/cua/issues/3348)) ([aabb208](https://github.com/trycua/cua/commit/aabb2082c170289256f0c8d9db4cce094c778578))
* **cua-driver:** persist macOS direct capture verification ([#2904](https://github.com/trycua/cua/issues/2904)) ([605ce1a](https://github.com/trycua/cua/commit/605ce1aec80eb73e23ea4c3622b935147a80a572))
* **cua-driver:** recover owned orphaned X11 master devices ([#3601](https://github.com/trycua/cua/issues/3601)) ([76e00c7](https://github.com/trycua/cua/commit/76e00c75e81b17f779d56e2aa6b5a27d691066a9))
* **cua-driver:** support Bedrock browser prepare schema ([#3311](https://github.com/trycua/cua/issues/3311)) ([e05a5ca](https://github.com/trycua/cua/commit/e05a5caee9ec6e40e037e94b8996081eadd9d660))
* **cua-driver:** verify native Hyprland capture and observation ([#3557](https://github.com/trycua/cua/issues/3557)) ([3513443](https://github.com/trycua/cua/commit/3513443c9df87468cabe85814a569150d41555cd))


### Performance Improvements

* **cua-driver:** read the macOS product version in-process in health_report ([#3491](https://github.com/trycua/cua/issues/3491)) ([936646b](https://github.com/trycua/cua/commit/936646b567ed21ed5e1e609458c0c2d226f361a6))

## [0.23.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.23.1...cua-driver-rs-v0.23.2) (2026-08-31)


### Bug Fixes

* **cua-driver:** clean up unresolved Chrome consent UI ([#3468](https://github.com/trycua/cua/issues/3468)) ([e729547](https://github.com/trycua/cua/commit/e7295472e196b22e1d02a69441b315a3776d50fb))

## [0.23.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.23.0...cua-driver-rs-v0.23.1) (2026-08-31)


### Bug Fixes

* **cua-driver:** harden cross-platform e2e evidence ([99f27ee](https://github.com/trycua/cua/commit/99f27eeb96481a155fe10f6dee6a131cc0de8b9e))

## [0.23.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.22.2...cua-driver-rs-v0.23.0) (2026-08-30)


### Features

* **cua-driver:** add session-based Agent View across desktops ([#3431](https://github.com/trycua/cua/issues/3431)) ([57981a1](https://github.com/trycua/cua/commit/57981a16f8c16a72955ac06d3a98dbcc0f9ca4b6))
* **cua-driver:** add trusted KDE KWin Wayland target identity adapter ([#3336](https://github.com/trycua/cua/issues/3336)) ([9596fb3](https://github.com/trycua/cua/commit/9596fb334f3eeec541979ccf5f0ef9ef360da0c6))
* **cua-driver:** advertise native Wayland build features ([#2669](https://github.com/trycua/cua/issues/2669)) ([31c61dd](https://github.com/trycua/cua/commit/31c61dd161ea4a27a5e719e71a2eb469b89d924d))


### Bug Fixes

* **cua-driver:** bind uninstall signals to process generation ([#3446](https://github.com/trycua/cua/issues/3446)) ([63c700d](https://github.com/trycua/cua/commit/63c700d78aec868e7151c8d982263a4f7f146ade))
* **cua-driver:** keep macOS daemon stable during permission setup ([#3314](https://github.com/trycua/cua/issues/3314)) ([dbf0d3a](https://github.com/trycua/cua/commit/dbf0d3a450d9c4fc3a0a768faf0ce9b3283f908e))
* **cua-driver:** make Agent View opt-in by default ([8d94261](https://github.com/trycua/cua/commit/8d942610dc6c43b97d0ca54761a998ae21ee1fed))
* **cua-driver:** stop the serve daemon in the Unix release uninstaller ([#3340](https://github.com/trycua/cua/issues/3340)) ([45c256b](https://github.com/trycua/cua/commit/45c256bc826c13e6c0667b9891c4ce4ab0e635af))


### Reverts

* **cua-driver:** remove native Agent View presentation ([#3452](https://github.com/trycua/cua/issues/3452)) ([47452be](https://github.com/trycua/cua/commit/47452be2da82cbfe71d6a13bb0d5afd83502eef5))

## [0.22.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.22.1...cua-driver-rs-v0.22.2) (2026-08-27)


### Bug Fixes

* **cua-driver:** align Wayland capture, focus, and overlays ([#3152](https://github.com/trycua/cua/issues/3152)) ([2fc59ea](https://github.com/trycua/cua/commit/2fc59ea943a03e7ab74f948b478afac6765493b5))
* **cua-driver:** report macOS Retina backing scale ([#3328](https://github.com/trycua/cua/issues/3328)) ([9029514](https://github.com/trycua/cua/commit/90295148d34dac8e5a1307bac917e08171af5839))

## [0.22.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.22.0...cua-driver-rs-v0.22.1) (2026-08-25)


### Bug Fixes

* **cua-driver:** clean up Chromium remote debugging after browser sessions ([#3372](https://github.com/trycua/cua/issues/3372)) ([85d7779](https://github.com/trycua/cua/commit/85d77792e2f400a88f4b77c1218e388945c4b01c))

## [0.22.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.21.0...cua-driver-rs-v0.22.0) (2026-08-24)


### Features

* **cua-driver:** configure embedded daemon overlay ([#3280](https://github.com/trycua/cua/issues/3280)) ([3ae080d](https://github.com/trycua/cua/commit/3ae080d366b0fc514ef03b8f5136f29e7477c2ae))


### Bug Fixes

* **cua-driver:** block uinput pointer hotplug on KDE X11 ([#2888](https://github.com/trycua/cua/issues/2888)) ([56f13c3](https://github.com/trycua/cua/commit/56f13c360a8b678960747c50f2680e40c14ae346))
* **cua-driver:** honor HERMES_HOME for skill links ([#3291](https://github.com/trycua/cua/issues/3291)) ([9a61050](https://github.com/trycua/cua/commit/9a61050e3474fc9488d7adc85184299f02514d0e))
* **cua-driver:** make Windows browser prepare language independent ([#3135](https://github.com/trycua/cua/issues/3135)) ([9bf47f6](https://github.com/trycua/cua/commit/9bf47f65dda1bc33bdd19dabb94c56b691f39ca0))
* **cua-driver:** match canonical Windows executable paths ([#3299](https://github.com/trycua/cua/issues/3299)) ([a682895](https://github.com/trycua/cua/commit/a6828955187f3554682065c88f6cb770f107095a))
* **cua-driver:** normalize legacy dispatch before authorization ([#3037](https://github.com/trycua/cua/issues/3037)) ([d138baa](https://github.com/trycua/cua/commit/d138baa96a1b4a379dfb498c17101f20cfcf7aef))
* **cua-driver:** preserve embedded telemetry preference ([#3277](https://github.com/trycua/cua/issues/3277)) ([2c8fa2a](https://github.com/trycua/cua/commit/2c8fa2a73d87d858520a3acfabc9b6a54479960c))
* **cua-driver:** preserve TCC across release updates ([#3297](https://github.com/trycua/cua/issues/3297)) ([1542a71](https://github.com/trycua/cua/commit/1542a717ac65b500d1a524152bcf742d4d311c63))
* **cua-driver:** reset stale local TCC rows after ad-hoc rebuilds ([#2747](https://github.com/trycua/cua/issues/2747)) ([ee09e86](https://github.com/trycua/cua/commit/ee09e869727ce1f80793b0dd830a29139cb6fffa))

## [0.21.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.20.0...cua-driver-rs-v0.21.0) (2026-08-19)


### Features

* **cua-driver:** extend Project Centennial across desktop platforms ([#3189](https://github.com/trycua/cua/issues/3189)) ([a744308](https://github.com/trycua/cua/commit/a74430843663d3840dffbee04c2e112783ad238e))
* **cua-driver:** Project Centennial preview ([#3188](https://github.com/trycua/cua/issues/3188)) ([61e51cd](https://github.com/trycua/cua/commit/61e51cddc48edcd0ae350a1744890c04951027f1))


### Bug Fixes

* **cua-driver:** admit stable local history signatures ([#3262](https://github.com/trycua/cua/issues/3262)) ([4864ccd](https://github.com/trycua/cua/commit/4864ccd42673eaa535d5e5ad01f2e30b484a0b02))
* **cua-driver:** attribute hosted Windows apps by window ([#3227](https://github.com/trycua/cua/issues/3227)) ([30d9130](https://github.com/trycua/cua/commit/30d9130f7c747d9d3ecb2a5eca5b53366db5f1bb))
* **cua-driver:** drop the stale 0.17 version from element_index messages ([e14891a](https://github.com/trycua/cua/commit/e14891ae957d710e4e5cbdc1e08e8bffd355cd88))
* **cua-driver:** harden consented existing-profile attachment ([#3211](https://github.com/trycua/cua/issues/3211)) ([3f791b2](https://github.com/trycua/cua/commit/3f791b2cfec23d690cd34e6d275b6cbe1a8acc05))
* **cua-driver:** launch isolated browser without pid ([#3208](https://github.com/trycua/cua/issues/3208)) ([eaf5a34](https://github.com/trycua/cua/commit/eaf5a34ea7804f8837bf39f7453e4beb5e6dce39))
* **cua-driver:** preserve history admission on macOS relaunch ([#3245](https://github.com/trycua/cua/issues/3245)) ([9045b0c](https://github.com/trycua/cua/commit/9045b0c74f7c7de72fde3d9dc622f2cacf1cf848))
* **cua-driver:** refuse unproven Wayland window capture ([#3200](https://github.com/trycua/cua/issues/3200)) ([c78c1d8](https://github.com/trycua/cua/commit/c78c1d873b5c091a951716559d2ccc1dc2f7a0e6))
* **cua-driver:** strip UTF-8 BOM from uninstall.ps1 ([da44420](https://github.com/trycua/cua/commit/da44420193b59e845887db1f6c4adf27fbb2ffb8)), closes [#3174](https://github.com/trycua/cua/issues/3174)
* **cua-driver:** tell operators to reconnect agent sessions after history enable ([#3224](https://github.com/trycua/cua/issues/3224)) ([62ede45](https://github.com/trycua/cua/commit/62ede45ad8450e341e9521bb8a8f81c9705f1c12)), closes [#3220](https://github.com/trycua/cua/issues/3220)
* **cua-driver:** tolerate missing local autostart task ([#3229](https://github.com/trycua/cua/issues/3229)) ([f913244](https://github.com/trycua/cua/commit/f9132440013edaf99937682ea3ad44326ae16df2))

## [0.20.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.19.3...cua-driver-rs-v0.20.0) (2026-08-15)


### ⚠ BREAKING CHANGES

* **cua-driver:** remove browser approval tokens ([#3185](https://github.com/trycua/cua/issues/3185))

### Features

* add immutable Driver and Lume nightly releases ([8cef90b](https://github.com/trycua/cua/commit/8cef90b7ce6f85793a0ca3a3ddc050eac01b6b83))
* add persistent Driver and Lume release channels ([0813659](https://github.com/trycua/cua/commit/0813659ac237cd46da21c2a51f9a95f27a3e7845))
* **cua-driver:** add implicit lifecycle sessions ([#3013](https://github.com/trycua/cua/issues/3013)) ([858ef13](https://github.com/trycua/cua/commit/858ef13a5b1f2630b074d8f588a25cb0b19cab25))
* **cua-driver:** apply capability manifests across permission profiles ([#3015](https://github.com/trycua/cua/issues/3015)) ([3a53e53](https://github.com/trycua/cua/commit/3a53e53f99dcf8d5ed761c5cd0b5dd039c916121))
* **cua-driver:** remove browser approval tokens ([#3185](https://github.com/trycua/cua/issues/3185)) ([0d7c011](https://github.com/trycua/cua/commit/0d7c011eb31526d9c2b500806f35523dc2bdfb0e))


### Bug Fixes

* **cua-driver:** align agent guidance with lifecycle sessions ([#3041](https://github.com/trycua/cua/issues/3041)) ([dbde09e](https://github.com/trycua/cua/commit/dbde09e0bfd39abbc374e2e9aade86086e773bb8))
* **cua-driver:** hide policy-disabled MCP tools ([#3132](https://github.com/trycua/cua/issues/3132)) ([1532830](https://github.com/trycua/cua/commit/1532830d3d5c6e5db22198130d82a4741a7b4a2f))
* **cua-driver:** preserve direct MCP session ownership ([#3079](https://github.com/trycua/cua/issues/3079)) ([d509687](https://github.com/trycua/cua/commit/d5096871d088c2e5b5942d678f2c127840061d7d))
* **cua-driver:** preserve named CLI sessions ([#3144](https://github.com/trycua/cua/issues/3144)) ([1803e52](https://github.com/trycua/cua/commit/1803e52d0c4a94d88787706cfe89eccb6dc723db))
* **cua-driver:** reject misplaced MCP permission flags ([#3085](https://github.com/trycua/cua/issues/3085)) ([a5bc265](https://github.com/trycua/cua/commit/a5bc2651c10dc64f4779f2c9fd99bfddb9905ffb))
* **cua-driver:** stage current skill pack on Windows local installs ([#3083](https://github.com/trycua/cua/issues/3083)) ([b4bc58a](https://github.com/trycua/cua/commit/b4bc58a3a262f30fcd9d6772851cde0f3429deb6))
* **cua-driver:** verify foreground focus before input ([#3068](https://github.com/trycua/cua/issues/3068)) ([f9192dd](https://github.com/trycua/cua/commit/f9192dde69dd85ff6c5ad0bf4731d33ebc7d20d3))
* **cua-driver:** write the update-check cache to the canonical home ([#3032](https://github.com/trycua/cua/issues/3032)) ([69e5774](https://github.com/trycua/cua/commit/69e57742751407258f2189ec2c4bb21fba78da2e))

## [0.19.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.19.2...cua-driver-rs-v0.19.3) (2026-08-10)


### Bug Fixes

* **cua-driver:** remove Windows npm VC runtime prerequisite ([#3038](https://github.com/trycua/cua/issues/3038)) ([c167125](https://github.com/trycua/cua/commit/c167125e1bb0c4fe515beddc0d480f573f3c6077))

## [0.19.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.19.1...cua-driver-rs-v0.19.2) (2026-08-07)


### Bug Fixes

* **cua-driver:** constrain incompatible zune-core resolution ([#2984](https://github.com/trycua/cua/issues/2984)) ([1979ab7](https://github.com/trycua/cua/commit/1979ab73fdcdba130a54467ca7072c447011f7ab))
* **cua-driver:** make MCP output schemas object-rooted ([96d87ad](https://github.com/trycua/cua/commit/96d87adb248d746aed2a5427b1a256dbd3f1ae1a))
* **cua-driver:** reap Linux launch_app children instead of leaking zombies ([#2974](https://github.com/trycua/cua/issues/2974)) ([f91d78e](https://github.com/trycua/cua/commit/f91d78e49a74fd7a690100957886e93e185655e2))

## [0.19.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.19.0...cua-driver-rs-v0.19.1) (2026-08-07)


### Bug Fixes

* **cua-driver:** advertise refusals in the MCP outputSchema ([#2968](https://github.com/trycua/cua/issues/2968)) ([dc6f32c](https://github.com/trycua/cua/commit/dc6f32cd4d32bb0a60e18674086f443f9d9d8288))
* **cua-driver:** record launch provenance for sessionless launch_app so kill_app can reprove it ([#2966](https://github.com/trycua/cua/issues/2966)) ([b065550](https://github.com/trycua/cua/commit/b06555075fc0ccc14df7e17d33b7eb27d97c9c53)), closes [#2965](https://github.com/trycua/cua/issues/2965)
* **cua-driver:** resolve Linux launch_app names via .desktop entries and surface xdg-open failures ([#2954](https://github.com/trycua/cua/issues/2954)) ([fb4b492](https://github.com/trycua/cua/commit/fb4b492cd997dd3e8659298adfd98825974ebb7e))
* **cua-driver:** survive z-order BadMatch under reparenting WMs so the Linux agent cursor can paint ([#2957](https://github.com/trycua/cua/issues/2957)) ([9522358](https://github.com/trycua/cua/commit/9522358294f34aba138221e87d3dbb79486b199a)), closes [#2955](https://github.com/trycua/cua/issues/2955)

## [0.19.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.18.0...cua-driver-rs-v0.19.0) (2026-08-06)


### Features

* **cua-driver:** support Prime Agent skill onboarding ([#2944](https://github.com/trycua/cua/issues/2944)) ([0f796d0](https://github.com/trycua/cua/commit/0f796d0659877bee3404d11eef566cfbcbf8edf1))


### Bug Fixes

* **cua-driver:** Linux cursor overlay compositing, xrdp-family servers, and resting float ([#2940](https://github.com/trycua/cua/issues/2940)) ([997d6d8](https://github.com/trycua/cua/commit/997d6d86433254ccf12e5dbf1edcb46bf05eb5ac))
* **cua-driver:** resolve SDK release from run artifacts ([#2926](https://github.com/trycua/cua/issues/2926)) ([3cd9de9](https://github.com/trycua/cua/commit/3cd9de9a32bf6b4a98a2186c1535054bd740bb21))

## [0.18.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.17.0...cua-driver-rs-v0.18.0) (2026-08-05)


### Features

* **cua-driver:** add macOS Spaces awareness to list_windows ([#2850](https://github.com/trycua/cua/issues/2850)) ([f7404b4](https://github.com/trycua/cua/commit/f7404b40287c128b15afa30b6c6f9024cbf081b8))
* **cua-driver:** drop the session orb from the cursor badge ([#2842](https://github.com/trycua/cua/issues/2842)) ([59f280e](https://github.com/trycua/cua/commit/59f280e485be4f58811bda6a9e2dbe7632b9b63c))
* **cua-driver:** exact-target macOS background input v1 ([#2837](https://github.com/trycua/cua/issues/2837)) ([1b2cb5a](https://github.com/trycua/cua/commit/1b2cb5a706c3e5d636b683ab15336dbf35e579e0))


### Bug Fixes

* **cua-driver:** avoid accessibility advertise on Cinnamon ([#2784](https://github.com/trycua/cua/issues/2784)) ([b3ba121](https://github.com/trycua/cua/commit/b3ba12126188e1540b93d7c51d55926299fd36ab))
* **cua-driver:** avoid retrying deferred text writes ([7e0d6bc](https://github.com/trycua/cua/commit/7e0d6bcb5d7ca55d9da1ff3e8acc1bdddf6fa422))
* **cua-driver:** bound large macOS text synthesis ([#2863](https://github.com/trycua/cua/issues/2863)) ([a6b87e0](https://github.com/trycua/cua/commit/a6b87e01af9c3f291a40a9d7f4e6301418b2a8ab))
* **cua-driver:** bound Linux AT-SPI listener startup ([#2827](https://github.com/trycua/cua/issues/2827)) ([ed3c365](https://github.com/trycua/cua/commit/ed3c365c954446c774c422e8018541e56155dd6a))
* **cua-driver:** bound Linux snapshots after app exit ([#2822](https://github.com/trycua/cua/issues/2822)) ([d1c5a7a](https://github.com/trycua/cua/commit/d1c5a7a90b23a37a18838d9c2122d003d00e7ecf))
* **cua-driver:** bound Windows app-name lookup ([#2858](https://github.com/trycua/cua/issues/2858)) ([2be7aab](https://github.com/trycua/cua/commit/2be7aab3de35bdffa9d8ad767471c0699d36d6e5))
* **cua-driver:** bound Windows installed-app discovery ([#2855](https://github.com/trycua/cua/issues/2855)) ([ea971ef](https://github.com/trycua/cua/commit/ea971ef06d4ebeda16c6947cb2bca2dd875d2ddc))
* **cua-driver:** clarify synthetic browser click outcomes ([#2866](https://github.com/trycua/cua/issues/2866)) ([197c518](https://github.com/trycua/cua/commit/197c518c9c364bd30da8bc076748ea82ed093e27))
* **cua-driver:** explain permanent scope recovery ([#2857](https://github.com/trycua/cua/issues/2857)) ([9110d9f](https://github.com/trycua/cua/commit/9110d9fd69c7fda41caab3aaac9df80c87bdab2f))
* **cua-driver:** fail closed on X11 overlay shape errors ([#1818](https://github.com/trycua/cua/issues/1818)) ([0462954](https://github.com/trycua/cua/commit/0462954cfb9843ca0cc43f49262acf0e69e3517d))
* **cua-driver:** hard-bound Windows UIA provider calls ([#2117](https://github.com/trycua/cua/issues/2117)) ([c9c6607](https://github.com/trycua/cua/commit/c9c660770a26c2f0024b9be1079fac0d4c9effff))
* **cua-driver:** harden Windows discovery and foreground input ([#2812](https://github.com/trycua/cua/issues/2812)) ([441cae0](https://github.com/trycua/cua/commit/441cae0d4d4048524ce2f7eeabfb63a6c9a422d3))
* **cua-driver:** ignore macOS compositor sibling surfaces ([#2908](https://github.com/trycua/cua/issues/2908)) ([df57e61](https://github.com/trycua/cua/commit/df57e610d3f2e9c07aac59d4896d48656490e1cc))
* **cua-driver:** keep Windows autostart on the junction path ([#2809](https://github.com/trycua/cua/issues/2809)) ([06f0c04](https://github.com/trycua/cua/commit/06f0c048fb11b1780e61252eb41a2b968865a8a7))
* **cua-driver:** keep Windows cursor visible without focus theft ([#2864](https://github.com/trycua/cua/issues/2864)) ([2e7a412](https://github.com/trycua/cua/commit/2e7a41215ec9e3594567029aad07450c3d731721))
* **cua-driver:** keep remote debugging enabled when a restart is needed ([#2911](https://github.com/trycua/cua/issues/2911)) ([f5b15cc](https://github.com/trycua/cua/commit/f5b15cccf6a9f0424dd2d83f730b523c4be21df0))
* **cua-driver:** launch desktop AppsFolder apps on Windows ([#2862](https://github.com/trycua/cua/issues/2862)) ([fb2a6f6](https://github.com/trycua/cua/commit/fb2a6f60522ebf132270a3377c9a0496d2c0ba98))
* **cua-driver:** prevent Linux uinput pointer panics ([#2736](https://github.com/trycua/cua/issues/2736)) ([9fde53e](https://github.com/trycua/cua/commit/9fde53e1fb190834054eb36e7574bc0b523831e2))
* **cua-driver:** quiesce idle Wayland overlay ([#2828](https://github.com/trycua/cua/issues/2828)) ([35b71a0](https://github.com/trycua/cua/commit/35b71a0ebd081c333bf53af6b386ef4798dd05b1))
* **cua-driver:** refuse minimized Windows element actions ([8a9b7ba](https://github.com/trycua/cua/commit/8a9b7baa32bb5b7ea48a1ee6ffc1d87a433405e4))
* **cua-driver:** repair X11 overlay after display changes ([#2354](https://github.com/trycua/cua/issues/2354)) ([81019b5](https://github.com/trycua/cua/commit/81019b54b89d577ccb5d7758eba0fd33861fc9d9))
* **cua-driver:** report honest macOS browser chrome coverage ([#2919](https://github.com/trycua/cua/issues/2919)) ([7c52b84](https://github.com/trycua/cua/commit/7c52b8449fab36cdda9fe4310e6afd3be202c955))
* **cua-driver:** report macOS key delivery truthfully ([#2830](https://github.com/trycua/cua/issues/2830)) ([3dc0fc0](https://github.com/trycua/cua/commit/3dc0fc0e345f6d8107899a18c74245615e294c03))
* **cua-driver:** report PostMessage pixel fallback truthfully ([4dc537e](https://github.com/trycua/cua/commit/4dc537ef34e715c099ab30c7d45618e791da2ad1))
* **cua-driver:** scope the Linux AT-SPI walk to the requested window ([#2895](https://github.com/trycua/cua/issues/2895)) ([8c515ca](https://github.com/trycua/cua/commit/8c515ca74d7f9dad2b3ae9d74b59294511824fa1))
* **cua-driver:** select the correct Linux AT-SPI application tree ([#2740](https://github.com/trycua/cua/issues/2740)) ([d86e49b](https://github.com/trycua/cua/commit/d86e49ba4bf1c456fd16eca220184a38600ed927))
* **cua-driver:** stage local installs over a running driver ([#2889](https://github.com/trycua/cua/issues/2889)) ([157816e](https://github.com/trycua/cua/commit/157816e6144a79162253762b79d0abdfffa8e486))
* **cua-driver:** stop Windows update --apply from killing itself ([#2805](https://github.com/trycua/cua/issues/2805)) ([aebd996](https://github.com/trycua/cua/commit/aebd9962d2686e75ff9e17e0a3735e303ff96981))
* **cua-driver:** verify exact macOS window activation ([#2829](https://github.com/trycua/cua/issues/2829)) ([cd5c6f3](https://github.com/trycua/cua/commit/cd5c6f3ec5c2f71a8fbc64563d42933d381008ba))


### Performance Improvements

* **cua-driver:** accelerate Linux X11 capture with MIT-SHM ([#2796](https://github.com/trycua/cua/issues/2796)) ([5448c44](https://github.com/trycua/cua/commit/5448c449c81c81a7e48a418f8276d257f0e4c563))
* **cua-driver:** accelerate macOS window capture with ScreenCaptureKit ([#2795](https://github.com/trycua/cua/issues/2795)) ([bc90373](https://github.com/trycua/cua/commit/bc90373362cb7c521b1ff03f94457d5de618095c))

## [0.17.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.16.0...cua-driver-rs-v0.17.0) (2026-08-02)


### ⚠ BREAKING CHANGES

* **cua-driver:** make native desktop actions snapshot-safe ([#2783](https://github.com/trycua/cua/issues/2783))

### Features

* **cua-driver:** make native desktop actions snapshot-safe ([#2783](https://github.com/trycua/cua/issues/2783)) ([d8ae6df](https://github.com/trycua/cua/commit/d8ae6df643df5049505a327b88abc2644a25b209))
* **cua-driver:** make native selection and editing foreground-safe ([#2789](https://github.com/trycua/cua/issues/2789)) ([815013a](https://github.com/trycua/cua/commit/815013a88c02d2c8c3e40f98d41fac84f037f91d))


### Bug Fixes

* **cua-driver:** focus exact target for native menus ([#2788](https://github.com/trycua/cua/issues/2788)) ([2269fa3](https://github.com/trycua/cua/commit/2269fa352a801bcf1505ac3af8b125db742a4b82))

## [0.16.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.15.0...cua-driver-rs-v0.16.0) (2026-08-01)


### Features

* **cua-driver:** add verified semantic window framing ([#2772](https://github.com/trycua/cua/issues/2772)) ([fb39144](https://github.com/trycua/cua/commit/fb3914475b9cba97376a6b9b739077cc0994d15f))


### Bug Fixes

* **cua-driver:** prefer semantic routes before GUI fallback ([6f2faf9](https://github.com/trycua/cua/commit/6f2faf9f9c0ea2db3d0b731d45c6d80a9de23db5))

## [0.15.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.14.2...cua-driver-rs-v0.15.0) (2026-08-01)


### ⚠ BREAKING CHANGES

* **cua-driver:** standardize action results ([#2713](https://github.com/trycua/cua/issues/2713))

### Features

* **cua-driver:** add checked state verification ([#2705](https://github.com/trycua/cua/issues/2705)) ([84440dd](https://github.com/trycua/cua/commit/84440ddc6d42accb629f2289012241ed512e1aea))
* **cua-driver:** add clipboard read and write primitives ([#2764](https://github.com/trycua/cua/issues/2764)) ([b8fb6d1](https://github.com/trycua/cua/commit/b8fb6d1218d84ea1806ebce2dec5f22edda29c21))
* **cua-driver:** standardize action results ([#2713](https://github.com/trycua/cua/issues/2713)) ([8e0a92e](https://github.com/trycua/cua/commit/8e0a92e3dbf20134be9922f9e0dc847addcc92fa))


### Bug Fixes

* **cua-driver:** bound macOS capture permission probe ([#2761](https://github.com/trycua/cua/issues/2761)) ([14b790f](https://github.com/trycua/cua/commit/14b790f766fe177aa047c88975e301a49a17cc4c))
* **cua-driver:** define list_windows z-index contract ([#2768](https://github.com/trycua/cua/issues/2768)) ([5fe669f](https://github.com/trycua/cua/commit/5fe669ff43897f305aacb2442d8c5084607daf66))
* **cua-driver:** index writable native value controls ([46fc5cb](https://github.com/trycua/cua/commit/46fc5cb7c2b477ba3194a792580dab4a595a5ec5))
* **cua-driver:** open Finder folder URLs reliably ([13057dc](https://github.com/trycua/cua/commit/13057dc6c8c08da71b8e06a63831ccb5b6870bc5))
* **cua-driver:** preserve verified selection readbacks ([dc0af9b](https://github.com/trycua/cua/commit/dc0af9b23ca8d866540b9ed2b4e4ad7b8b0c4ffb))
* **cua-driver:** reject ambiguous PID-only targets ([#2763](https://github.com/trycua/cua/issues/2763)) ([5b95f2a](https://github.com/trycua/cua/commit/5b95f2a888b84f1e892635b20484b69d27122630))
* **cua-driver:** reject concurrent text input per process ([#2762](https://github.com/trycua/cua/issues/2762)) ([07d1242](https://github.com/trycua/cua/commit/07d124258d83c2a53b0739463a925eaa3477066b))
* **cua-driver:** select macOS collection items reliably ([4be90ea](https://github.com/trycua/cua/commit/4be90ea11345535decb1baacde14c0313338f1c6))

## [0.14.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.14.1...cua-driver-rs-v0.14.2) (2026-07-31)


### Bug Fixes

* **cua-driver:** preserve Screen Sharing keyboard input ([#2698](https://github.com/trycua/cua/issues/2698)) ([61b1a84](https://github.com/trycua/cua/commit/61b1a84c9ede937fcc3f0c8a78aa78ac79d1421e))
* **cua-driver:** reconcile macOS launch readiness ([#2697](https://github.com/trycua/cua/issues/2697)) ([771e016](https://github.com/trycua/cua/commit/771e0165e7ecd2566cbb17b793a863755a8d651f))

## [0.14.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.14.0...cua-driver-rs-v0.14.1) (2026-07-29)


### Bug Fixes

* **cua-driver:** advance installers only after release publication ([dad42d1](https://github.com/trycua/cua/commit/dad42d1932d9683a78b344bad6f058944446a59a))
* **cua-driver:** fall back to the releases API when the baked version has no assets ([1be9c7e](https://github.com/trycua/cua/commit/1be9c7ed0d9aa7b6756727726350a39a6160c3d8))

## [0.14.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.13.1...cua-driver-rs-v0.14.0) (2026-07-29)


### ⚠ BREAKING CHANGES

* **cua-driver:** move cursor context into session badges ([#2677](https://github.com/trycua/cua/issues/2677))

### Features

* **cua-driver:** move cursor context into session badges ([#2677](https://github.com/trycua/cua/issues/2677)) ([11c4647](https://github.com/trycua/cua/commit/11c4647128a99b2879f31a3f4eedc6b08d52c079))


### Bug Fixes

* **cua-driver:** avoid starting Orca on COSMIC ([#2666](https://github.com/trycua/cua/issues/2666)) ([069272e](https://github.com/trycua/cua/commit/069272e0b97114559f2edc22e06b2f9cf5847847))
* **cua-driver:** declare browser chrome capture coverage ([#2599](https://github.com/trycua/cua/issues/2599)) ([a36865c](https://github.com/trycua/cua/commit/a36865c236e7b70f67d974fb80e2b0119929b636))
* **cua-driver:** keep cursor badges and drags in sync ([#2676](https://github.com/trycua/cua/issues/2676)) ([b249df8](https://github.com/trycua/cua/commit/b249df857994ebaebf9f02248e8312b3bd2a5dd2))
* **cua-driver:** refine session cursor feedback ([#2665](https://github.com/trycua/cua/issues/2665)) ([d366af0](https://github.com/trycua/cua/commit/d366af084e5357a570891fcf2c77c14811d9b617))

## [0.13.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.12.6...cua-driver-rs-v0.13.1) (2026-07-28)


### ⚠ BREAKING CHANGES

* **cua-driver:** simplify permissions and add session identity ([#2616](https://github.com/trycua/cua/issues/2616))
* **cua-driver:** ship semantic cursor themes
* **cua-driver:** replace language MCP clients with Rust SDKs ([#2341](https://github.com/trycua/cua/issues/2341))

### Features

* **cua-driver/macos:** implement page click_element + fix Chromium window targeting ([#2082](https://github.com/trycua/cua/issues/2082)) ([73fe822](https://github.com/trycua/cua/commit/73fe8227982c0b03795669e4cdf62384f0d54a34))
* **cua-driver:** add aggregate agent session telemetry ([aa41707](https://github.com/trycua/cua/commit/aa417076c7d31df9d78dc72e982b48b5506e1695))
* **cua-driver:** add aggregate agent session telemetry ([3a59246](https://github.com/trycua/cua/commit/3a5924640738e9881efc11a80b6e26ed6ef5ed0a))
* **cua-driver:** add bounded feature telemetry ([4972560](https://github.com/trycua/cua/commit/4972560226ea3ff81c5d07ca3e867fbaa5238f69))
* **cua-driver:** add bounded feature telemetry ([ebfb4eb](https://github.com/trycua/cua/commit/ebfb4eb7fa48e028d4a64ec94ddda2f466d8313d))
* **cua-driver:** add browser dialogs and uploads ([21ca689](https://github.com/trycua/cua/commit/21ca68928e546103a59ad851699a50e543ff601b))
* **cua-driver:** add browser telemetry contract ([fa13890](https://github.com/trycua/cua/commit/fa138903f779b33b4c8512c7d64bb960023161fe))
* **cua-driver:** add browser telemetry contract ([#2310](https://github.com/trycua/cua/issues/2310)) ([763a6ea](https://github.com/trycua/cua/commit/763a6ea21b86ad5f8a70ab2581edee1dd7370efa))
* **cua-driver:** add capability-aware browser tools ([#2257](https://github.com/trycua/cua/issues/2257)) ([0835daa](https://github.com/trycua/cua/commit/0835daa6d415c857c1d3ebefe2c29453a0bed923))
* **cua-driver:** add client and modality telemetry ([#2441](https://github.com/trycua/cua/issues/2441)) ([5cd0000](https://github.com/trycua/cua/commit/5cd0000e2e018a835303a8f8bdd82a88ea483a6e))
* **cua-driver:** add local consent UI and complete Wayland certification ([#2597](https://github.com/trycua/cua/issues/2597)) ([e9852cb](https://github.com/trycua/cua/commit/e9852cb68494e9f521c7734206f638773dbc3299))
* **cua-driver:** add persistent macOS interactive input sessions ([2dad3e5](https://github.com/trycua/cua/commit/2dad3e519e17b27eaa793151b8671957f578072c))
* **cua-driver:** add protected permission modes and consent grants ([#2383](https://github.com/trycua/cua/issues/2383)) ([c75e606](https://github.com/trycua/cua/commit/c75e60636c11e21ef44f1ebbe1c1350339bae295))
* **cua-driver:** add Rust-owned embedded host for SDK and MCP ([#2427](https://github.com/trycua/cua/issues/2427)) ([5016dc1](https://github.com/trycua/cua/commit/5016dc16bfe54c165e6678104ec521a6d85f76db))
* **cua-driver:** add semantic browser snapshots ([1a9fbb4](https://github.com/trycua/cua/commit/1a9fbb480605f72c449d2c741c19ae32ed5659d8))
* **cua-driver:** add semantic browser snapshots ([#2301](https://github.com/trycua/cua/issues/2301)) ([e83d2d3](https://github.com/trycua/cua/commit/e83d2d3d6142fee78edca6352790db4336abacbb))
* **cua-driver:** add stable health_report MCP tool for end-to-end driver diagnostics ([be761fa](https://github.com/trycua/cua/commit/be761fac796d3f266d56ed7ce89c5a5ff6a89eac))
* **cua-driver:** add true in-process SDK runtime ([#2461](https://github.com/trycua/cua/issues/2461)) ([617508a](https://github.com/trycua/cua/commit/617508a7ae123f277b203d31fca29933927a4636))
* **cua-driver:** add versioned native ABI ([b172afc](https://github.com/trycua/cua/commit/b172afc75f39832a4bdfaa9040d6d4f556449b49))
* **cua-driver:** browser_type can replace a field's content, not only append ([#2624](https://github.com/trycua/cua/issues/2624)) ([eb0b5a0](https://github.com/trycua/cua/commit/eb0b5a0c72cd1203e1dcaab768cdf37c33868302))
* **cua-driver:** capture inactive tabs and retain modal controls ([#2426](https://github.com/trycua/cua/issues/2426)) ([c4d7ddc](https://github.com/trycua/cua/commit/c4d7ddc5bc7c00faf3e9102bee664ea47b2f5fac))
* **cua-driver:** centralize protected resource grants per runtime ([#2577](https://github.com/trycua/cua/issues/2577)) ([dfb3781](https://github.com/trycua/cua/commit/dfb3781460f04f9b523871b2f478233a59e5d364))
* **cua-driver:** complete browser mutations ([b4007a8](https://github.com/trycua/cua/commit/b4007a8442d3f3238226b5d5d11feda8da13c0af))
* **cua-driver:** complete telemetry lifecycle coverage ([f06b7cf](https://github.com/trycua/cua/commit/f06b7cf26f44721edd968f1dd072eb395212dd10))
* **cua-driver:** complete telemetry lifecycle coverage ([7ac5836](https://github.com/trycua/cua/commit/7ac5836714e99f945e13e840d400f0a637edf56d))
* **cua-driver:** complete the browser action surface ([#2323](https://github.com/trycua/cua/issues/2323)) ([01a9505](https://github.com/trycua/cua/commit/01a9505aeac5d2a3afc57a7b1ce98523b58929ae))
* **cua-driver:** desktop-scope Phase 1 — capture_scope config, get_desktop_state, Windows screen-absolute actions ([#1968](https://github.com/trycua/cua/issues/1968)) ([#2019](https://github.com/trycua/cua/issues/2019)) ([fc27185](https://github.com/trycua/cua/commit/fc271854149771adbb9f2e71ad64e58de5087de7))
* **cua-driver:** embedded mode — inherit the host app's TCC grants, never prompt ([#2102](https://github.com/trycua/cua/issues/2102)) ([b654f27](https://github.com/trycua/cua/commit/b654f27d609ecbac22ea63a000c868c90c0ee44d))
* **cua-driver:** enforce consequential and privileged actions ([#2585](https://github.com/trycua/cua/issues/2585)) ([df368a7](https://github.com/trycua/cua/commit/df368a7698a07ec9ba7e10952d483457c22841ff))
* **cua-driver:** enforce desktop input grants ([#2580](https://github.com/trycua/cua/issues/2580)) ([2b5e938](https://github.com/trycua/cua/commit/2b5e938d7014ccdced5abe6d1c4d493063f67b56))
* **cua-driver:** enforce exact file transfer grants ([#2581](https://github.com/trycua/cua/issues/2581)) ([3f74894](https://github.com/trycua/cua/commit/3f748946ecc176d2d7a71add246c5647acca2be3))
* **cua-driver:** enforce private observation grants ([#2579](https://github.com/trycua/cua/issues/2579)) ([6052381](https://github.com/trycua/cua/commit/6052381e97446cca3338221eb888c49e57356890))
* **cua-driver:** expose macOS control state in window elements ([db281a3](https://github.com/trycua/cua/commit/db281a3b0d9bbabaf74f3c6847adf6abbb66995a))
* **cua-driver:** expose trusted protected-consent hosts ([#2578](https://github.com/trycua/cua/issues/2578)) ([fd4069e](https://github.com/trycua/cua/commit/fd4069ec6de49e9fa499e3057e874b9dae1d9665))
* **cua-driver:** fall back to key events when type-target is a terminal ([687d908](https://github.com/trycua/cua/commit/687d908f5efe19ddfd0915f6e654ffb9118bea01))
* **cua-driver:** implement SDK-owned runtime RFC ([#2561](https://github.com/trycua/cua/issues/2561)) ([1760f25](https://github.com/trycua/cua/commit/1760f253d3c4d76618a8c97a04f2c100ffc491ac))
* **cua-driver:** make permission adapter inventory mode-aware ([#2576](https://github.com/trycua/cua/issues/2576)) ([83a2f6f](https://github.com/trycua/cua/commit/83a2f6fad7b2f3349be40433e343cd8f934495eb))
* **cua-driver:** make SDK-owned runtime the default ([#2545](https://github.com/trycua/cua/issues/2545)) ([a62e821](https://github.com/trycua/cua/commit/a62e8219255f15f6ed747c03337198d6fe32912f))
* **cua-driver:** prepare ClawHub skill release ([#2265](https://github.com/trycua/cua/issues/2265)) ([393c984](https://github.com/trycua/cua/commit/393c984190b22543ed0d83ce457e7bfec0653492))
* **cua-driver:** replace language MCP clients with Rust SDKs ([#2341](https://github.com/trycua/cua/issues/2341)) ([b8a0f32](https://github.com/trycua/cua/commit/b8a0f32a06c75225ba24ebb5ab14f6507fa90d15))
* **cua-driver:** ship semantic cursor themes ([e06e922](https://github.com/trycua/cua/commit/e06e9229ba65529f1594b11a6834cc2738117045))
* **cua-driver:** ship vector semantic cursor themes ([#2603](https://github.com/trycua/cua/issues/2603)) ([e2c52d5](https://github.com/trycua/cua/commit/e2c52d50ba331798a3da4871fdad3bbcdd399633))
* **cua-driver:** simplify permissions and add session identity ([#2616](https://github.com/trycua/cua/issues/2616)) ([8dac16e](https://github.com/trycua/cua/commit/8dac16e2c22a24687983e0e169a4dc2329e6cadb))
* **cua-driver:** standardize computer action telemetry ([#2318](https://github.com/trycua/cua/issues/2318)) ([9a29c8d](https://github.com/trycua/cua/commit/9a29c8dde15591713ddf8657050201894da3c2d8))
* **cua-driver:** support approved existing browser profiles ([#2261](https://github.com/trycua/cua/issues/2261)) ([8582630](https://github.com/trycua/cua/commit/8582630ca8f4d2d8ca0315d19dc5073b81a0fed9))
* **cua-driver:** support multiple direct runtimes per process ([#2575](https://github.com/trycua/cua/issues/2575)) ([5f786b0](https://github.com/trycua/cua/commit/5f786b058162bc69caacaa00c05f6fcca85d9d3d))
* **cua-driver:** track update funnel telemetry ([#2392](https://github.com/trycua/cua/issues/2392)) ([994308a](https://github.com/trycua/cua/commit/994308a96649109c4e6334acba7179acc8542155))
* **cua-driver:** unify tool telemetry ownership ([1435e84](https://github.com/trycua/cua/commit/1435e84a24f3d8de442091a37c229176faa2aba4))
* **cua-driver:** unify tool telemetry ownership ([ccdace9](https://github.com/trycua/cua/commit/ccdace9e7f6c01e08432e91e6eb8c882981c4d05))
* **cua-driver:** window-less desktop-scope click — macOS + Linux (unified interface) ([#2056](https://github.com/trycua/cua/issues/2056)) ([af2255c](https://github.com/trycua/cua/commit/af2255c78ba86dfdbdd49e1ce09e42b5101080b1))
* **driver:** add per-session capture scope ([#2329](https://github.com/trycua/cua/issues/2329)) ([db0ee87](https://github.com/trycua/cua/commit/db0ee870c200b5acc9a6542eabc84dc674b729c7))
* **driver:** add YAML and Rego permission policies ([#2235](https://github.com/trycua/cua/issues/2235)) ([afb25d7](https://github.com/trycua/cua/commit/afb25d740ba7f5b7bfd9970aee7b02919b10eb6e))
* **platform-linux:** native-Wayland parity (wlroots + portal + libei) ([#1966](https://github.com/trycua/cua/issues/1966)) ([519dfdf](https://github.com/trycua/cua/commit/519dfdfbd6c7cf8e10fa860b15201f84da73eb57))
* **release:** automate Driver and Lume attribution ([#2267](https://github.com/trycua/cua/issues/2267)) ([5019927](https://github.com/trycua/cua/commit/50199272cff60b11df0374dd26db365338be5744))
* **skills:** autodetect Hermes (NousResearch/hermes-agent) at ~/.hermes/skills ([#1963](https://github.com/trycua/cua/issues/1963)) ([9d90c81](https://github.com/trycua/cua/commit/9d90c815d31827f64a09d94c1d32d22c327f2770))
* **test-harness:** Linux GTK3 harness app + test (parity with macOS/Windows) ([#2050](https://github.com/trycua/cua/issues/2050)) ([aaa3f4c](https://github.com/trycua/cua/commit/aaa3f4c4ad0b88fda5f51763a200bb32863a96cd))


### Bug Fixes

* **cua-driver-rs:** feature-gate portal+libei so bullseye CD publishes v0.6.1 ([#1967](https://github.com/trycua/cua/issues/1967)) ([5061c11](https://github.com/trycua/cua/commit/5061c11b3aa51f596f63838f87a2dca1991aa545))
* **cua-driver/install.ps1:** resolve a valid temp dir when $env:TEMP is a missing 8.3 short path ([#1911](https://github.com/trycua/cua/issues/1911)) ([#1990](https://github.com/trycua/cua/issues/1990)) ([8395169](https://github.com/trycua/cua/commit/8395169dbe1c19a17ab4320a8e91066b1c9eefbf))
* **cua-driver/linux:** auto-discover XAUTHORITY for SSH-driven Wayland+Xwayland ([#1926](https://github.com/trycua/cua/issues/1926)) ([#1999](https://github.com/trycua/cua/issues/1999)) ([9091a30](https://github.com/trycua/cua/commit/9091a30fb4663dcadb65cdf800de774325c2deff))
* **cua-driver/linux:** bound X11 overlay render work ([#2331](https://github.com/trycua/cua/issues/2331)) ([428d7aa](https://github.com/trycua/cua/commit/428d7aa5364401c842a5e1428ba3b9ad7009e051))
* **cua-driver/linux:** fail loudly when X11 input can't be delivered on pure Wayland ([#1921](https://github.com/trycua/cua/issues/1921)) ([#1994](https://github.com/trycua/cua/issues/1994)) ([7c1d06b](https://github.com/trycua/cua/commit/7c1d06bf19d224e4690b6a537e85361cce8c81bb))
* **cua-driver/linux:** get_desktop_state screen size on pure Wayland ([#2047](https://github.com/trycua/cua/issues/2047)) ([6b2b262](https://github.com/trycua/cua/commit/6b2b2629debb2b19c57d0c0b2abdaf216ea41d3e))
* **cua-driver/linux:** glide the agent cursor to the desktop-scope click point ([#2061](https://github.com/trycua/cua/issues/2061)) ([7468487](https://github.com/trycua/cua/commit/7468487d303469b4993b960c8a2cb66289034bed))
* **cua-driver/linux:** remap a spare keycode for keysyms absent from the X keymap ([#2048](https://github.com/trycua/cua/issues/2048)) ([a139668](https://github.com/trycua/cua/commit/a139668f1c87b12bc2ce9a2d2c600252331557d9))
* **cua-driver/linux:** report dead input backend on KDE/GNOME Wayland instead of silent no-op ([#1982](https://github.com/trycua/cua/issues/1982)) ([#1992](https://github.com/trycua/cua/issues/1992)) ([3aff226](https://github.com/trycua/cua/commit/3aff22663a6409ecca1a42353ebbac3455256237))
* **cua-driver/linux:** retry root-only AT-SPI tree on cold Qt6 launch ([#1927](https://github.com/trycua/cua/issues/1927)) ([#1998](https://github.com/trycua/cua/issues/1998)) ([b64af30](https://github.com/trycua/cua/commit/b64af303f2f844f20e5de1d10214d6123bf7f680))
* **cua-driver/linux:** return structured launch_app result ([#2091](https://github.com/trycua/cua/issues/2091)) ([c0c6790](https://github.com/trycua/cua/commit/c0c67908167f3d0532683b005ad26659dcab8a34))
* **cua-driver/macos:** set_config accepts {key,value} shape (parity with Win/Linux) ([#2059](https://github.com/trycua/cua/issues/2059)) ([3def0d7](https://github.com/trycua/cua/commit/3def0d79df66b8a9d0b4dfeb71201ddebe672a1d))
* **cua-driver/windows:** retry transient BuildUpdatedCache failures instead of returning elements=0 ([#1881](https://github.com/trycua/cua/issues/1881)) ([#1996](https://github.com/trycua/cua/issues/1996)) ([7518f37](https://github.com/trycua/cua/commit/7518f37a3222761e4a3e391f0516c9ae8fe7fa34))
* **cua-driver/windows:** route DoubleClick/RightClick on Chromium targets via SendInput ([#1984](https://github.com/trycua/cua/issues/1984)) ([#1995](https://github.com/trycua/cua/issues/1995)) ([26d9298](https://github.com/trycua/cua/commit/26d9298e03cc2d6df5d470e9a3707eb21adde398))
* **cua-driver:** accept letter keys on Windows ([#2551](https://github.com/trycua/cua/issues/2551)) ([506a4ed](https://github.com/trycua/cua/commit/506a4ede22dfe791b3630640bc0c24e0f03c6d96))
* **cua-driver:** activate Chromium checkboxes safely on Linux ([#2633](https://github.com/trycua/cua/issues/2633)) ([1f16242](https://github.com/trycua/cua/commit/1f16242750df58b6af4b7b44f4f3a317a66a4bb1))
* **cua-driver:** advertise delivery mode capability ([7f6657c](https://github.com/trycua/cua/commit/7f6657c440cedf1f20c6307c849a89487f867b41)), closes [#2425](https://github.com/trycua/cua/issues/2425)
* **cua-driver:** avoid leaking XInput masters without uinput ([36e8d5a](https://github.com/trycua/cua/commit/36e8d5ad480096d0e5b576912674bdc3b9a89267))
* **cua-driver:** avoid opaque X11 cursor bloom ([#2328](https://github.com/trycua/cua/issues/2328)) ([e57fed5](https://github.com/trycua/cua/commit/e57fed576afba793db756d0b54e6ff6dde3387d6))
* **cua-driver:** avoid SIGCHLD handler in doctor ([31bbc07](https://github.com/trycua/cua/commit/31bbc074d75f59fe2c417cddc66cf4093bd8330b)), closes [#2348](https://github.com/trycua/cua/issues/2348)
* **cua-driver:** bind macOS state and actions to requested windows ([#2645](https://github.com/trycua/cua/issues/2645)) ([729c4da](https://github.com/trycua/cua/commit/729c4da91fcb5d5aac85348d09e642a7929c59c8))
* **cua-driver:** bound tool telemetry volume ([#2382](https://github.com/trycua/cua/issues/2382)) ([99d4d61](https://github.com/trycua/cua/commit/99d4d613abc35a67753d206fcf3371673fb75edd))
* **cua-driver:** carry full 32-bit snapshot generation in element tokens ([#2608](https://github.com/trycua/cua/issues/2608)) ([fcac692](https://github.com/trycua/cua/commit/fcac692b6d6531a32f3ebc5d7a9ba675d90ec86a))
* **cua-driver:** clarify foreground escalation guidance ([b4f6ffc](https://github.com/trycua/cua/commit/b4f6ffca79b4f746e28b30eaa041c534704ee372))
* **cua-driver:** classify health_report as read-only diagnostics ([#2408](https://github.com/trycua/cua/issues/2408)) ([16e7573](https://github.com/trycua/cua/commit/16e7573363adaf3cb6abcfbe8ebf04b7172ff160)), closes [#2399](https://github.com/trycua/cua/issues/2399)
* **cua-driver:** declare WinRects support for GNOME Shell 49 and 50 ([#2565](https://github.com/trycua/cua/issues/2565)) ([776dadd](https://github.com/trycua/cua/commit/776daddcbc7dba345343f0e0f709bd9c486ec087))
* **cua-driver:** deliver background browser keystrokes ([a7b7413](https://github.com/trycua/cua/commit/a7b741317c86ccd3b1241421e411137f87115eb8))
* **cua-driver:** deliver foreground pixel hotkeys through HID ([#2464](https://github.com/trycua/cua/issues/2464)) ([bc1a58d](https://github.com/trycua/cua/commit/bc1a58d7926fadbc79b7d2925895878b9ab81cda))
* **cua-driver:** deliver trusted background browser clicks ([00f33c4](https://github.com/trycua/cua/commit/00f33c4cfaff223a0ade812bb16f4cdb16419d87))
* **cua-driver:** diagnose stale local MCP registrations ([#2498](https://github.com/trycua/cua/issues/2498)) ([df10b6d](https://github.com/trycua/cua/commit/df10b6d3d4b194a714656d3d8758db5017234de0))
* **cua-driver:** distinguish autostart query failures ([#2345](https://github.com/trycua/cua/issues/2345)) ([0b798a5](https://github.com/trycua/cua/commit/0b798a59cbe7f9e628ae488cb8023b9b6f990bd6))
* **cua-driver:** distrust web keystroke AX read-back ([c81d69b](https://github.com/trycua/cua/commit/c81d69b87e33c2677b42a8d957f534fba379fd58))
* **cua-driver:** don't treat socket read-timeout (EAGAIN) as fatal in daemon proxy ([#1864](https://github.com/trycua/cua/issues/1864)) ([#1997](https://github.com/trycua/cua/issues/1997)) ([b651461](https://github.com/trycua/cua/commit/b651461eae8f44083e6d7e1257a4aa1031a05581))
* **cua-driver:** enforce authorization in embedded SDK ([#2542](https://github.com/trycua/cua/issues/2542)) ([06bda89](https://github.com/trycua/cua/commit/06bda89f078e882a64ecccb78700ff26dc4d210f))
* **cua-driver:** enforce scope for mouse button actions ([caa241b](https://github.com/trycua/cua/commit/caa241be5f801e2060d4f5823fde64f9e6dc2be4)), closes [#2368](https://github.com/trycua/cua/issues/2368)
* **cua-driver:** expose skill install failure details ([#2510](https://github.com/trycua/cua/issues/2510)) ([d614d8d](https://github.com/trycua/cua/commit/d614d8db689cd663f9e8d784ff03ac1bd388f506))
* **cua-driver:** fail closed for unsupported browser and Wayland routes ([2b06a78](https://github.com/trycua/cua/commit/2b06a782544e9fc742bf2e90c80d65d9b5c6f721))
* **cua-driver:** gate Windows overlay compositing to real pixel changes ([#2558](https://github.com/trycua/cua/issues/2558)) ([d7c1609](https://github.com/trycua/cua/commit/d7c1609345ab6383e2447a97fbac05a3338e5bc7))
* **cua-driver:** harden browser preview boundaries ([48e2e7b](https://github.com/trycua/cua/commit/48e2e7ba8457ca9262cbe17b304f87c7d1b577ac))
* **cua-driver:** harden browser preview boundaries ([667646a](https://github.com/trycua/cua/commit/667646af2d6391d419ff2169e7b4ea3e8d7c9ffc))
* **cua-driver:** harden browser scroll and endpoint proof ([1041383](https://github.com/trycua/cua/commit/10413835ba9036f9435caa167915b255eecef2ec))
* **cua-driver:** harden browser scroll and endpoint proof ([7510ed9](https://github.com/trycua/cua/commit/7510ed9c1f82f66c758e6d02e755350d705cacd5))
* **cua-driver:** harden exact-profile browser attachment across Chrome and Edge ([2b06a78](https://github.com/trycua/cua/commit/2b06a782544e9fc742bf2e90c80d65d9b5c6f721))
* **cua-driver:** harden existing browser attachment ([2ccb87c](https://github.com/trycua/cua/commit/2ccb87c8a9cbcaabc428243c8e7fbe809ac63709))
* **cua-driver:** harden GNOME 50 Shell capture ([#2226](https://github.com/trycua/cua/issues/2226)) ([d250e53](https://github.com/trycua/cua/commit/d250e532dbf5fdc28df0e5f1ec6b3209f846a838))
* **cua-driver:** harden Linux AT-SPI and input delivery ([3c63d71](https://github.com/trycua/cua/commit/3c63d712a5eab52103112cfab86fc2ca842442a3))
* **cua-driver:** harden Linux AT-SPI and input delivery ([ea599fd](https://github.com/trycua/cua/commit/ea599fdfd76f49f94a3fc4ddb5486dca68a3fbc4))
* **cua-driver:** harden macOS browser profile setup ([e6643f2](https://github.com/trycua/cua/commit/e6643f21e56e7fcee90c503f8fd39c7659d83b43))
* **cua-driver:** harden macOS input and capture delivery ([4e1aab4](https://github.com/trycua/cua/commit/4e1aab42ca4dba143aed20da72878a0ec4290739))
* **cua-driver:** harden macOS input and capture delivery ([ec908f7](https://github.com/trycua/cua/commit/ec908f74cb9f89cb6dbb7af14c18ff71105bd75a))
* **cua-driver:** harden telemetry release paths ([#2214](https://github.com/trycua/cua/issues/2214)) ([06fcc0f](https://github.com/trycua/cua/commit/06fcc0fb3bdf5d111069525d146dcb5aa2050e1b))
* **cua-driver:** harden Windows delivery and GUI validation ([5007f85](https://github.com/trycua/cua/commit/5007f85a37b4e29fea1d34c3fcc4590dd21f1e99))
* **cua-driver:** harden Windows delivery and GUI validation ([3c5c4c1](https://github.com/trycua/cua/commit/3c5c4c13552e349653e4d62e1f03e172e5cd5faa))
* **cua-driver:** honor Cargo target dir in local installs ([#2486](https://github.com/trycua/cua/issues/2486)) ([7cb6810](https://github.com/trycua/cua/commit/7cb6810b429ec9723c9e2050d6670340eeda4265))
* **cua-driver:** isolate Wayland portal connections ([#2552](https://github.com/trycua/cua/issues/2552)) ([074ec16](https://github.com/trycua/cua/commit/074ec16647809619aed56454967225b67c945ee5))
* **cua-driver:** keep press_key modifiers on native Wayland ([#2573](https://github.com/trycua/cua/issues/2573)) ([669c917](https://github.com/trycua/cua/commit/669c9177895c4998aa2d393f01e262d506384eb0))
* **cua-driver:** Linux list_windows emits `bounds` for cross-platform parity ([#2017](https://github.com/trycua/cua/issues/2017)) ([#2018](https://github.com/trycua/cua/issues/2018)) ([9e84c1d](https://github.com/trycua/cua/commit/9e84c1d8826dc1bfba166456b34f86a9d6212e0d))
* **cua-driver:** Linux X11 and Wayland convergence ([#2182](https://github.com/trycua/cua/issues/2182)) ([51a8e25](https://github.com/trycua/cua/commit/51a8e2593fc88efd4f0678d9ab7bbba50c22c91b))
* **cua-driver:** macOS e2e convergence (conv2 3/7) ([#2183](https://github.com/trycua/cua/issues/2183)) ([1d0ff7c](https://github.com/trycua/cua/commit/1d0ff7cc3ef7cfcadbf86b8c4b96ab396e319317))
* **cua-driver:** make install-local TCC grants survive rebuilds and release↔local switches ([af75ca5](https://github.com/trycua/cua/commit/af75ca5e774e01efc0648a408726343e7133ccd1))
* **cua-driver:** make macOS permission consent explicit and durable ([#2407](https://github.com/trycua/cua/issues/2407)) ([7ac41be](https://github.com/trycua/cua/commit/7ac41be61e6b1c0034cd9d4de48ac2d5f7bf6b13))
* **cua-driver:** make macOS SDK load standalone ([#2477](https://github.com/trycua/cua/issues/2477)) ([457b17e](https://github.com/trycua/cua/commit/457b17eae8ea2d2ca1b45ad5b23fc342787769a7))
* **cua-driver:** model Linux dialog delivery ([31b4f85](https://github.com/trycua/cua/commit/31b4f85755da8d5f5e793745839e2b0639188b22))
* **cua-driver:** persist set_config to disk on Windows + Linux ([#2034](https://github.com/trycua/cua/issues/2034)) ([e08574c](https://github.com/trycua/cua/commit/e08574ca0b3c7ca5c0d9ae33e6ceeac9a45e0d20))
* **cua-driver:** pick the AT-SPI action by name, not by position ([#2574](https://github.com/trycua/cua/issues/2574)) ([ee77164](https://github.com/trycua/cua/commit/ee77164b285d9ba313bdd7da03b32449722d8ce4))
* **cua-driver:** prefer foreground delivery in refusal guidance ([#2623](https://github.com/trycua/cua/issues/2623)) ([6d97684](https://github.com/trycua/cua/commit/6d97684fc4beebbb4ea3d658fa49817f9b7cd0f8))
* **cua-driver:** preserve approved Windows CDP port proof ([2527e77](https://github.com/trycua/cua/commit/2527e771ca0ea5aaed0c3d62d52ff4b07322264a))
* **cua-driver:** preserve cross-platform browser posture ([6ea7806](https://github.com/trycua/cua/commit/6ea780690388c33498a8111bc618d7fd0bc8d196))
* **cua-driver:** preserve Windows autostart path quoting ([cf07c2c](https://github.com/trycua/cua/commit/cf07c2c9ef7b17808d4152d91bb6c5ee22b733ab))
* **cua-driver:** prevent silent ad-hoc local signing ([#2495](https://github.com/trycua/cua/issues/2495)) ([b680ff2](https://github.com/trycua/cua/commit/b680ff2db0c87407e188f6d8fdd28a6bc77228b0))
* **cua-driver:** recover invalid Windows bounds ([#2601](https://github.com/trycua/cua/issues/2601)) ([0026845](https://github.com/trycua/cua/commit/0026845a096fd5a960e6f97742fbaedb054998be))
* **cua-driver:** redial Chrome after native consent ([#2635](https://github.com/trycua/cua/issues/2635)) ([fdebc59](https://github.com/trycua/cua/commit/fdebc59791ae2a8c6bc25f29770dc21f3c5faea7))
* **cua-driver:** refuse background window-move drags on Windows ([#2559](https://github.com/trycua/cua/issues/2559)) ([68b8943](https://github.com/trycua/cua/commit/68b8943c5c703809f654aef1d2f81de4197657a5))
* **cua-driver:** refuse disabled macOS AX actions ([#2637](https://github.com/trycua/cua/issues/2637)) ([8f9c2df](https://github.com/trycua/cua/commit/8f9c2dfd422a14a29fa49870e26f790c0c0ef211))
* **cua-driver:** refuse dropped ConsoleHost typing on Windows ARM64 ([bd5a8d3](https://github.com/trycua/cua/commit/bd5a8d343cec5b9125b144e62d5348bc7814a425))
* **cua-driver:** register bundle in LaunchServices before tccutil reset ([#2376](https://github.com/trycua/cua/issues/2376)) ([767acf2](https://github.com/trycua/cua/commit/767acf25f25ea668ffab428e4f2e8985896de98e))
* **cua-driver:** reject browser-origin MCP HTTP requests ([#2378](https://github.com/trycua/cua/issues/2378)) ([fccac48](https://github.com/trycua/cua/commit/fccac4852e7d1141ab0b03202c9093d5e826d448))
* **cua-driver:** report unknown browser tab selection ([6611622](https://github.com/trycua/cua/commit/6611622d6c6ef355661c80b6ecae765694088153))
* **cua-driver:** request macOS permissions from running daemon ([#2414](https://github.com/trycua/cua/issues/2414)) ([231839d](https://github.com/trycua/cua/commit/231839de8161c85b63b86f8a54678a0cd9816335))
* **cua-driver:** reset TCC grant on release/local signing transition ([fa309eb](https://github.com/trycua/cua/commit/fa309eb5ed0aac1e63c9eaf80dcb2a7749b8b472))
* **cua-driver:** restore focus after bounded browser setup ([2b06a78](https://github.com/trycua/cua/commit/2b06a782544e9fc742bf2e90c80d65d9b5c6f721))
* **cua-driver:** restore macOS background pixel clicks ([1fbcacf](https://github.com/trycua/cua/commit/1fbcacf6f5ecdec31414a364c3c4450dfce82e70))
* **cua-driver:** restore v0.12.5 and v0.12.6 installs ([#2598](https://github.com/trycua/cua/issues/2598)) ([fc17069](https://github.com/trycua/cua/commit/fc17069b69786f81ae0ff50eefeabe328b06dc4b))
* **cua-driver:** retain country-only telemetry ([#2217](https://github.com/trycua/cua/issues/2217)) ([a705c2a](https://github.com/trycua/cua/commit/a705c2ac463392109063c171ca4586a29811103c))
* **cua-driver:** retry daemon socket writes on EAGAIN, write-side mirror of [#1997](https://github.com/trycua/cua/issues/1997) ([#2036](https://github.com/trycua/cua/issues/2036)) ([d524d97](https://github.com/trycua/cua/commit/d524d97b5a414a9df9d62767d627f24b17bb6353))
* **cua-driver:** retry transient Windows CDP discovery ([4f5abc2](https://github.com/trycua/cua/commit/4f5abc2a231e9a8565326d7f58e78477f09e2666))
* **cua-driver:** reuse self-signed local identity ([a27753e](https://github.com/trycua/cua/commit/a27753e457be1947728fcaa298f077bb306172e9))
* **cua-driver:** separate local and release identities ([#2404](https://github.com/trycua/cua/issues/2404)) ([a8d8142](https://github.com/trycua/cua/commit/a8d8142bc1dfef641cae80680e0aa9c9230fffb8))
* **cua-driver:** show active-tab browser cursors on macOS ([#2493](https://github.com/trycua/cua/issues/2493)) ([c7675a0](https://github.com/trycua/cua/commit/c7675a04d5d3b53a0809db8347b11a23ac81ce63))
* **cua-driver:** show Windows browser action cursors ([#2532](https://github.com/trycua/cua/issues/2532)) ([8271dd8](https://github.com/trycua/cua/commit/8271dd8abaafe49f774f5f6a9ba676b0596510d0))
* **cua-driver:** stabilize background browser tabs ([3348fc5](https://github.com/trycua/cua/commit/3348fc5778e5b0dfb9402d2c13048c301eda9f57))
* **cua-driver:** support Electron UniFFI buffers ([#2455](https://github.com/trycua/cua/issues/2455)) ([d3bf82a](https://github.com/trycua/cua/commit/d3bf82a2cbb27fd83cfa836c04f9f5678e3e3aad))
* **cua-driver:** support Windows ARM64 browser sessions ([9c5a78b](https://github.com/trycua/cua/commit/9c5a78b65b09bedceea1faafe09f1ac9488e588b))
* **cua-driver:** target page JavaScript exactly ([#2166](https://github.com/trycua/cua/issues/2166)) ([fb5bc19](https://github.com/trycua/cua/commit/fb5bc192a5311d0519447f1d301bdf0b0c93bbb0))
* **cua-driver:** trust native macOS sentinel focus ([#2481](https://github.com/trycua/cua/issues/2481)) ([6c2bbcc](https://github.com/trycua/cua/commit/6c2bbccfe5ad6690ef0961c492b34a3493354e84))
* **cua-driver:** verify desktop input effects and release modifiers ([#2492](https://github.com/trycua/cua/issues/2492)) ([5b68ef5](https://github.com/trycua/cua/commit/5b68ef596f9adf183121e864d19db5e0ee7ddd4d))
* **cua-driver:** verify set_value writes with an AXValue read-back ([#2621](https://github.com/trycua/cua/issues/2621)) ([e143b95](https://github.com/trycua/cua/commit/e143b9565069aa35c9ff21fec171858d8a264b06))
* **cua-driver:** wait for background tab input readiness ([a19e909](https://github.com/trycua/cua/commit/a19e909db8bfd236c8f71ab56edfd4c3fdc7c807))
* **cua-driver:** wait for generic type_text completion ([#2463](https://github.com/trycua/cua/issues/2463)) ([3858c7f](https://github.com/trycua/cua/commit/3858c7f2aafc3d03f5a6342d255a625d79b184fb))
* **cua-driver:** Windows e2e convergence ([#2180](https://github.com/trycua/cua/issues/2180)) ([88f88e1](https://github.com/trycua/cua/commit/88f88e1b5a31810699781e49f2dd9b9733fbaa82))
* **driver:** remove current autostart services on uninstall ([#2358](https://github.com/trycua/cua/issues/2358)) ([4a492f3](https://github.com/trycua/cua/commit/4a492f36704eaf063a82eadd0469d08684c7a1f5))
* **driver:** require daemon-backed calls and stabilize E2E ([#2338](https://github.com/trycua/cua/issues/2338)) ([9251bb0](https://github.com/trycua/cua/commit/9251bb006018d829b452e7109e322eab3f8c9633))
* **release:** synchronize driver skill versions ([fa5092b](https://github.com/trycua/cua/commit/fa5092bac1ed8e41703ac379814965f6773e8cab))
* **release:** synchronize driver skill versions ([512e45a](https://github.com/trycua/cua/commit/512e45a03fc0b4390f3d29b6443db5821157f7a0))

## [0.13.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.12.6...cua-driver-rs-v0.13.0) (2026-07-28)

> **Retracted:** 0.13.0 was published unintentionally and is not supported.
> Do not use this release. Distribution artifacts are being withdrawn; package
> registries permanently reserve published version numbers, so 0.13.0 will not
> be republished.


### ⚠ BREAKING CHANGES

* **cua-driver:** simplify permissions and add session identity ([#2616](https://github.com/trycua/cua/issues/2616))
* **cua-driver:** ship semantic cursor themes

### Features

* **cua-driver:** add local consent UI and complete Wayland certification ([#2597](https://github.com/trycua/cua/issues/2597)) ([e9852cb](https://github.com/trycua/cua/commit/e9852cb68494e9f521c7734206f638773dbc3299))
* **cua-driver:** browser_type can replace a field's content, not only append ([#2624](https://github.com/trycua/cua/issues/2624)) ([eb0b5a0](https://github.com/trycua/cua/commit/eb0b5a0c72cd1203e1dcaab768cdf37c33868302))
* **cua-driver:** centralize protected resource grants per runtime ([#2577](https://github.com/trycua/cua/issues/2577)) ([dfb3781](https://github.com/trycua/cua/commit/dfb3781460f04f9b523871b2f478233a59e5d364))
* **cua-driver:** enforce consequential and privileged actions ([#2585](https://github.com/trycua/cua/issues/2585)) ([df368a7](https://github.com/trycua/cua/commit/df368a7698a07ec9ba7e10952d483457c22841ff))
* **cua-driver:** enforce desktop input grants ([#2580](https://github.com/trycua/cua/issues/2580)) ([2b5e938](https://github.com/trycua/cua/commit/2b5e938d7014ccdced5abe6d1c4d493063f67b56))
* **cua-driver:** enforce exact file transfer grants ([#2581](https://github.com/trycua/cua/issues/2581)) ([3f74894](https://github.com/trycua/cua/commit/3f748946ecc176d2d7a71add246c5647acca2be3))
* **cua-driver:** enforce private observation grants ([#2579](https://github.com/trycua/cua/issues/2579)) ([6052381](https://github.com/trycua/cua/commit/6052381e97446cca3338221eb888c49e57356890))
* **cua-driver:** expose trusted protected-consent hosts ([#2578](https://github.com/trycua/cua/issues/2578)) ([fd4069e](https://github.com/trycua/cua/commit/fd4069ec6de49e9fa499e3057e874b9dae1d9665))
* **cua-driver:** implement SDK-owned runtime RFC ([#2561](https://github.com/trycua/cua/issues/2561)) ([1760f25](https://github.com/trycua/cua/commit/1760f253d3c4d76618a8c97a04f2c100ffc491ac))
* **cua-driver:** make permission adapter inventory mode-aware ([#2576](https://github.com/trycua/cua/issues/2576)) ([83a2f6f](https://github.com/trycua/cua/commit/83a2f6fad7b2f3349be40433e343cd8f934495eb))
* **cua-driver:** make SDK-owned runtime the default ([#2545](https://github.com/trycua/cua/issues/2545)) ([a62e821](https://github.com/trycua/cua/commit/a62e8219255f15f6ed747c03337198d6fe32912f))
* **cua-driver:** ship semantic cursor themes ([e06e922](https://github.com/trycua/cua/commit/e06e9229ba65529f1594b11a6834cc2738117045))
* **cua-driver:** ship vector semantic cursor themes ([#2603](https://github.com/trycua/cua/issues/2603)) ([e2c52d5](https://github.com/trycua/cua/commit/e2c52d50ba331798a3da4871fdad3bbcdd399633))
* **cua-driver:** simplify permissions and add session identity ([#2616](https://github.com/trycua/cua/issues/2616)) ([8dac16e](https://github.com/trycua/cua/commit/8dac16e2c22a24687983e0e169a4dc2329e6cadb))
* **cua-driver:** support multiple direct runtimes per process ([#2575](https://github.com/trycua/cua/issues/2575)) ([5f786b0](https://github.com/trycua/cua/commit/5f786b058162bc69caacaa00c05f6fcca85d9d3d))


### Bug Fixes

* **cua-driver:** accept letter keys on Windows ([#2551](https://github.com/trycua/cua/issues/2551)) ([506a4ed](https://github.com/trycua/cua/commit/506a4ede22dfe791b3630640bc0c24e0f03c6d96))
* **cua-driver:** activate Chromium checkboxes safely on Linux ([#2633](https://github.com/trycua/cua/issues/2633)) ([1f16242](https://github.com/trycua/cua/commit/1f16242750df58b6af4b7b44f4f3a317a66a4bb1))
* **cua-driver:** avoid leaking XInput masters without uinput ([36e8d5a](https://github.com/trycua/cua/commit/36e8d5ad480096d0e5b576912674bdc3b9a89267))
* **cua-driver:** carry full 32-bit snapshot generation in element tokens ([#2608](https://github.com/trycua/cua/issues/2608)) ([fcac692](https://github.com/trycua/cua/commit/fcac692b6d6531a32f3ebc5d7a9ba675d90ec86a))
* **cua-driver:** clarify foreground escalation guidance ([b4f6ffc](https://github.com/trycua/cua/commit/b4f6ffca79b4f746e28b30eaa041c534704ee372))
* **cua-driver:** declare WinRects support for GNOME Shell 49 and 50 ([#2565](https://github.com/trycua/cua/issues/2565)) ([776dadd](https://github.com/trycua/cua/commit/776daddcbc7dba345343f0e0f709bd9c486ec087))
* **cua-driver:** keep press_key modifiers on native Wayland ([#2573](https://github.com/trycua/cua/issues/2573)) ([669c917](https://github.com/trycua/cua/commit/669c9177895c4998aa2d393f01e262d506384eb0))
* **cua-driver:** pick the AT-SPI action by name, not by position ([#2574](https://github.com/trycua/cua/issues/2574)) ([ee77164](https://github.com/trycua/cua/commit/ee77164b285d9ba313bdd7da03b32449722d8ce4))
* **cua-driver:** prefer foreground delivery in refusal guidance ([#2623](https://github.com/trycua/cua/issues/2623)) ([6d97684](https://github.com/trycua/cua/commit/6d97684fc4beebbb4ea3d658fa49817f9b7cd0f8))
* **cua-driver:** preserve Windows autostart path quoting ([cf07c2c](https://github.com/trycua/cua/commit/cf07c2c9ef7b17808d4152d91bb6c5ee22b733ab))
* **cua-driver:** recover invalid Windows bounds ([#2601](https://github.com/trycua/cua/issues/2601)) ([0026845](https://github.com/trycua/cua/commit/0026845a096fd5a960e6f97742fbaedb054998be))
* **cua-driver:** redial Chrome after native consent ([#2635](https://github.com/trycua/cua/issues/2635)) ([fdebc59](https://github.com/trycua/cua/commit/fdebc59791ae2a8c6bc25f29770dc21f3c5faea7))
* **cua-driver:** refuse disabled macOS AX actions ([#2637](https://github.com/trycua/cua/issues/2637)) ([8f9c2df](https://github.com/trycua/cua/commit/8f9c2dfd422a14a29fa49870e26f790c0c0ef211))
* **cua-driver:** reject browser-origin MCP HTTP requests ([#2378](https://github.com/trycua/cua/issues/2378)) ([fccac48](https://github.com/trycua/cua/commit/fccac4852e7d1141ab0b03202c9093d5e826d448))
* **cua-driver:** restore macOS background pixel clicks ([1fbcacf](https://github.com/trycua/cua/commit/1fbcacf6f5ecdec31414a364c3c4450dfce82e70))
* **cua-driver:** restore v0.12.5 and v0.12.6 installs ([#2598](https://github.com/trycua/cua/issues/2598)) ([fc17069](https://github.com/trycua/cua/commit/fc17069b69786f81ae0ff50eefeabe328b06dc4b))
* **cua-driver:** verify set_value writes with an AXValue read-back ([#2621](https://github.com/trycua/cua/issues/2621)) ([e143b95](https://github.com/trycua/cua/commit/e143b9565069aa35c9ff21fec171858d8a264b06))

## [0.12.6](https://github.com/trycua/cua/compare/cua-driver-rs-v0.12.5...cua-driver-rs-v0.12.6) (2026-07-24)


### Bug Fixes

* **cua-driver:** isolate Wayland portal connections ([#2552](https://github.com/trycua/cua/issues/2552)) ([074ec16](https://github.com/trycua/cua/commit/074ec16647809619aed56454967225b67c945ee5))

## [0.12.5](https://github.com/trycua/cua/compare/cua-driver-rs-v0.12.4...cua-driver-rs-v0.12.5) (2026-07-24)


### Bug Fixes

* **cua-driver:** enforce authorization in embedded SDK ([#2542](https://github.com/trycua/cua/issues/2542)) ([06bda89](https://github.com/trycua/cua/commit/06bda89f078e882a64ecccb78700ff26dc4d210f))
* **cua-driver:** refuse dropped ConsoleHost typing on Windows ARM64 ([bd5a8d3](https://github.com/trycua/cua/commit/bd5a8d343cec5b9125b144e62d5348bc7814a425))

## [0.12.4](https://github.com/trycua/cua/compare/cua-driver-rs-v0.12.3...cua-driver-rs-v0.12.4) (2026-07-24)


### Bug Fixes

* **cua-driver:** deliver foreground pixel hotkeys through HID ([#2464](https://github.com/trycua/cua/issues/2464)) ([bc1a58d](https://github.com/trycua/cua/commit/bc1a58d7926fadbc79b7d2925895878b9ab81cda))
* **cua-driver:** expose skill install failure details ([#2510](https://github.com/trycua/cua/issues/2510)) ([d614d8d](https://github.com/trycua/cua/commit/d614d8db689cd663f9e8d784ff03ac1bd388f506))
* **cua-driver:** honor Cargo target dir in local installs ([#2486](https://github.com/trycua/cua/issues/2486)) ([7cb6810](https://github.com/trycua/cua/commit/7cb6810b429ec9723c9e2050d6670340eeda4265))
* **cua-driver:** show Windows browser action cursors ([#2532](https://github.com/trycua/cua/issues/2532)) ([8271dd8](https://github.com/trycua/cua/commit/8271dd8abaafe49f774f5f6a9ba676b0596510d0))
* **cua-driver:** support Windows ARM64 browser sessions ([9c5a78b](https://github.com/trycua/cua/commit/9c5a78b65b09bedceea1faafe09f1ac9488e588b))
* **cua-driver:** wait for generic type_text completion ([#2463](https://github.com/trycua/cua/issues/2463)) ([3858c7f](https://github.com/trycua/cua/commit/3858c7f2aafc3d03f5a6342d255a625d79b184fb))

## [0.12.3](https://github.com/trycua/cua/compare/cua-driver-rs-v0.12.2...cua-driver-rs-v0.12.3) (2026-07-23)


### Bug Fixes

* **cua-driver:** diagnose stale local MCP registrations ([#2498](https://github.com/trycua/cua/issues/2498)) ([df10b6d](https://github.com/trycua/cua/commit/df10b6d3d4b194a714656d3d8758db5017234de0))
* **cua-driver:** prevent silent ad-hoc local signing ([#2495](https://github.com/trycua/cua/issues/2495)) ([b680ff2](https://github.com/trycua/cua/commit/b680ff2db0c87407e188f6d8fdd28a6bc77228b0))
* **cua-driver:** show active-tab browser cursors on macOS ([#2493](https://github.com/trycua/cua/issues/2493)) ([c7675a0](https://github.com/trycua/cua/commit/c7675a04d5d3b53a0809db8347b11a23ac81ce63))
* **cua-driver:** verify desktop input effects and release modifiers ([#2492](https://github.com/trycua/cua/issues/2492)) ([5b68ef5](https://github.com/trycua/cua/commit/5b68ef596f9adf183121e864d19db5e0ee7ddd4d))

## [0.12.2](https://github.com/trycua/cua/compare/cua-driver-rs-v0.12.1...cua-driver-rs-v0.12.2) (2026-07-23)


### Bug Fixes

* **cua-driver:** tolerate fileno-less Python stdio ([#2482](https://github.com/trycua/cua/issues/2482)) ([d041f1a](https://github.com/trycua/cua/commit/d041f1a580d413bbe5da6645fd58b9088b2cdd4a))
* **cua-driver:** trust native macOS sentinel focus ([#2481](https://github.com/trycua/cua/issues/2481)) ([6c2bbcc](https://github.com/trycua/cua/commit/6c2bbccfe5ad6690ef0961c492b34a3493354e84))

## [0.12.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.12.0...cua-driver-rs-v0.12.1) (2026-07-23)


### Bug Fixes

* **cua-driver:** make macOS SDK load standalone ([#2477](https://github.com/trycua/cua/issues/2477)) ([457b17e](https://github.com/trycua/cua/commit/457b17eae8ea2d2ca1b45ad5b23fc342787769a7))

## [0.12.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.11.0...cua-driver-rs-v0.12.0) (2026-07-22)


### Features

* **cua-driver:** add client and modality telemetry ([#2441](https://github.com/trycua/cua/issues/2441)) ([5cd0000](https://github.com/trycua/cua/commit/5cd0000e2e018a835303a8f8bdd82a88ea483a6e))
* **cua-driver:** add true in-process SDK runtime ([#2461](https://github.com/trycua/cua/issues/2461)) ([617508a](https://github.com/trycua/cua/commit/617508a7ae123f277b203d31fca29933927a4636))
* **cua-driver:** add versioned native ABI ([b172afc](https://github.com/trycua/cua/commit/b172afc75f39832a4bdfaa9040d6d4f556449b49))
* **cua-driver:** expose macOS control state in window elements ([db281a3](https://github.com/trycua/cua/commit/db281a3b0d9bbabaf74f3c6847adf6abbb66995a))


### Bug Fixes

* **cua-driver:** advertise delivery mode capability ([7f6657c](https://github.com/trycua/cua/commit/7f6657c440cedf1f20c6307c849a89487f867b41)), closes [#2425](https://github.com/trycua/cua/issues/2425)
* **cua-driver:** avoid SIGCHLD handler in doctor ([31bbc07](https://github.com/trycua/cua/commit/31bbc074d75f59fe2c417cddc66cf4093bd8330b)), closes [#2348](https://github.com/trycua/cua/issues/2348)
* **cua-driver:** enforce scope for mouse button actions ([caa241b](https://github.com/trycua/cua/commit/caa241be5f801e2060d4f5823fde64f9e6dc2be4)), closes [#2368](https://github.com/trycua/cua/issues/2368)
* **cua-driver:** support Electron UniFFI buffers ([#2455](https://github.com/trycua/cua/issues/2455)) ([d3bf82a](https://github.com/trycua/cua/commit/d3bf82a2cbb27fd83cfa836c04f9f5678e3e3aad))

## [0.11.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.10.0...cua-driver-rs-v0.11.0) (2026-07-22)


### ⚠ BREAKING CHANGES

* **cua-driver:** replace language MCP clients with Rust SDKs ([#2341](https://github.com/trycua/cua/issues/2341))

### Features

* **cua-driver:** add persistent macOS interactive input sessions ([2dad3e5](https://github.com/trycua/cua/commit/2dad3e519e17b27eaa793151b8671957f578072c))
* **cua-driver:** add Rust-owned embedded host for SDK and MCP ([#2427](https://github.com/trycua/cua/issues/2427)) ([5016dc1](https://github.com/trycua/cua/commit/5016dc16bfe54c165e6678104ec521a6d85f76db))
* **cua-driver:** capture inactive tabs and retain modal controls ([#2426](https://github.com/trycua/cua/issues/2426)) ([c4d7ddc](https://github.com/trycua/cua/commit/c4d7ddc5bc7c00faf3e9102bee664ea47b2f5fac))
* **cua-driver:** replace language MCP clients with Rust SDKs ([#2341](https://github.com/trycua/cua/issues/2341)) ([b8a0f32](https://github.com/trycua/cua/commit/b8a0f32a06c75225ba24ebb5ab14f6507fa90d15))
* **cua-driver:** track update funnel telemetry ([#2392](https://github.com/trycua/cua/issues/2392)) ([994308a](https://github.com/trycua/cua/commit/994308a96649109c4e6334acba7179acc8542155))


### Bug Fixes

* **cua-driver:** classify health_report as read-only diagnostics ([#2408](https://github.com/trycua/cua/issues/2408)) ([16e7573](https://github.com/trycua/cua/commit/16e7573363adaf3cb6abcfbe8ebf04b7172ff160)), closes [#2399](https://github.com/trycua/cua/issues/2399)
* **cua-driver:** make macOS permission consent explicit and durable ([#2407](https://github.com/trycua/cua/issues/2407)) ([7ac41be](https://github.com/trycua/cua/commit/7ac41be61e6b1c0034cd9d4de48ac2d5f7bf6b13))
* **cua-driver:** request macOS permissions from running daemon ([#2414](https://github.com/trycua/cua/issues/2414)) ([231839d](https://github.com/trycua/cua/commit/231839de8161c85b63b86f8a54678a0cd9816335))
* **cua-driver:** separate local and release identities ([#2404](https://github.com/trycua/cua/issues/2404)) ([a8d8142](https://github.com/trycua/cua/commit/a8d8142bc1dfef641cae80680e0aa9c9230fffb8))

## [0.10.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.9.1...cua-driver-rs-v0.10.0) (2026-07-20)


### Features

* **cua-driver:** add protected permission modes and consent grants ([#2383](https://github.com/trycua/cua/issues/2383)) ([c75e606](https://github.com/trycua/cua/commit/c75e60636c11e21ef44f1ebbe1c1350339bae295))


### Bug Fixes

* **cua-driver:** bound tool telemetry volume ([#2382](https://github.com/trycua/cua/issues/2382)) ([99d4d61](https://github.com/trycua/cua/commit/99d4d613abc35a67753d206fcf3371673fb75edd))
* **cua-driver:** register bundle in LaunchServices before tccutil reset ([#2376](https://github.com/trycua/cua/issues/2376)) ([767acf2](https://github.com/trycua/cua/commit/767acf25f25ea668ffab428e4f2e8985896de98e))

## [0.9.1](https://github.com/trycua/cua/compare/cua-driver-rs-v0.9.0...cua-driver-rs-v0.9.1) (2026-07-20)


### Bug Fixes

* **cua-driver:** fail closed for unsupported browser and Wayland routes ([#2367](https://github.com/trycua/cua/pull/2367))
* **cua-driver:** harden exact-profile browser attachment across Chrome and Edge ([#2367](https://github.com/trycua/cua/pull/2367))
* **cua-driver:** restore focus after bounded browser setup ([#2367](https://github.com/trycua/cua/pull/2367))

## [0.9.0](https://github.com/trycua/cua/compare/cua-driver-rs-v0.8.3...cua-driver-rs-v0.9.0) (2026-07-19)


### Features

* **cua-driver-rs:** add Linux arm64 (aarch64) prebuilt support ([#1948](https://github.com/trycua/cua/issues/1948)) ([79884bd](https://github.com/trycua/cua/commit/79884bde1ea483affc907f2b6b264382023dbf17))
* **cua-driver-rs:** become own responsible process for true TCC status ([#1956](https://github.com/trycua/cua/issues/1956)) ([d61ce01](https://github.com/trycua/cua/commit/d61ce0197ee4f396220e4094da05745825a7b440))
* **cua-driver-rs:** caller-declared session identity + Streamable-HTTP transport for multi-agent parallelism ([#1798](https://github.com/trycua/cua/issues/1798)) ([e1e8c98](https://github.com/trycua/cua/commit/e1e8c98208f64c0e12d8683647091b1f264a7613))
* **cua-driver-rs:** check-update CLI verb + check_for_update MCP tool ([#1734](https://github.com/trycua/cua/issues/1734)) ([7d893ce](https://github.com/trycua/cua/commit/7d893ce827fe0d3730c696cef7eae70d98602bed))
* **cua-driver-rs:** daemon session identity — own + clean up session-scoped recording & config ([#1776](https://github.com/trycua/cua/issues/1776)) ([748e74a](https://github.com/trycua/cua/commit/748e74a84ef0581c98ff95e4a40b98ab28b07dae))
* **cua-driver-rs:** wire up --claude-code-computer-use-compat + make it default for claude ([#1678](https://github.com/trycua/cua/issues/1678)) ([ec07873](https://github.com/trycua/cua/commit/ec0787363da03595381b62c6a4781b1a0fcd955c))
* **cua-driver/macos:** implement page click_element + fix Chromium window targeting ([#2082](https://github.com/trycua/cua/issues/2082)) ([73fe822](https://github.com/trycua/cua/commit/73fe8227982c0b03795669e4cdf62384f0d54a34))
* **cua-driver:** add aggregate agent session telemetry ([aa41707](https://github.com/trycua/cua/commit/aa417076c7d31df9d78dc72e982b48b5506e1695))
* **cua-driver:** add aggregate agent session telemetry ([3a59246](https://github.com/trycua/cua/commit/3a5924640738e9881efc11a80b6e26ed6ef5ed0a))
* **cua-driver:** add bounded feature telemetry ([4972560](https://github.com/trycua/cua/commit/4972560226ea3ff81c5d07ca3e867fbaa5238f69))
* **cua-driver:** add bounded feature telemetry ([ebfb4eb](https://github.com/trycua/cua/commit/ebfb4eb7fa48e028d4a64ec94ddda2f466d8313d))
* **cua-driver:** add browser dialogs and uploads ([21ca689](https://github.com/trycua/cua/commit/21ca68928e546103a59ad851699a50e543ff601b))
* **cua-driver:** add browser telemetry contract ([fa13890](https://github.com/trycua/cua/commit/fa138903f779b33b4c8512c7d64bb960023161fe))
* **cua-driver:** add browser telemetry contract ([#2310](https://github.com/trycua/cua/issues/2310)) ([763a6ea](https://github.com/trycua/cua/commit/763a6ea21b86ad5f8a70ab2581edee1dd7370efa))
* **cua-driver:** add capability-aware browser tools ([#2257](https://github.com/trycua/cua/issues/2257)) ([0835daa](https://github.com/trycua/cua/commit/0835daa6d415c857c1d3ebefe2c29453a0bed923))
* **cua-driver:** add semantic browser snapshots ([1a9fbb4](https://github.com/trycua/cua/commit/1a9fbb480605f72c449d2c741c19ae32ed5659d8))
* **cua-driver:** add semantic browser snapshots ([#2301](https://github.com/trycua/cua/issues/2301)) ([e83d2d3](https://github.com/trycua/cua/commit/e83d2d3d6142fee78edca6352790db4336abacbb))
* **cua-driver:** add stable health_report MCP tool for end-to-end driver diagnostics ([be761fa](https://github.com/trycua/cua/commit/be761fac796d3f266d56ed7ce89c5a5ff6a89eac))
* **cua-driver:** complete browser mutations ([b4007a8](https://github.com/trycua/cua/commit/b4007a8442d3f3238226b5d5d11feda8da13c0af))
* **cua-driver:** complete telemetry lifecycle coverage ([f06b7cf](https://github.com/trycua/cua/commit/f06b7cf26f44721edd968f1dd072eb395212dd10))
* **cua-driver:** complete telemetry lifecycle coverage ([7ac5836](https://github.com/trycua/cua/commit/7ac5836714e99f945e13e840d400f0a637edf56d))
* **cua-driver:** complete the browser action surface ([#2323](https://github.com/trycua/cua/issues/2323)) ([01a9505](https://github.com/trycua/cua/commit/01a9505aeac5d2a3afc57a7b1ce98523b58929ae))
* **cua-driver:** desktop-scope Phase 1 — capture_scope config, get_desktop_state, Windows screen-absolute actions ([#1968](https://github.com/trycua/cua/issues/1968)) ([#2019](https://github.com/trycua/cua/issues/2019)) ([fc27185](https://github.com/trycua/cua/commit/fc271854149771adbb9f2e71ad64e58de5087de7))
* **cua-driver:** embedded mode — inherit the host app's TCC grants, never prompt ([#2102](https://github.com/trycua/cua/issues/2102)) ([b654f27](https://github.com/trycua/cua/commit/b654f27d609ecbac22ea63a000c868c90c0ee44d))
* **cua-driver:** fall back to key events when type-target is a terminal ([687d908](https://github.com/trycua/cua/commit/687d908f5efe19ddfd0915f6e654ffb9118bea01))
* **cua-driver:** Hermes-decoupling MCP surface + install UX ([e85cd87](https://github.com/trycua/cua/commit/e85cd878ae859e3c66f53ce83dd0060fdcb0528e))
* **cua-driver:** prepare ClawHub skill release ([#2265](https://github.com/trycua/cua/issues/2265)) ([393c984](https://github.com/trycua/cua/commit/393c984190b22543ed0d83ce457e7bfec0653492))
* **cua-driver:** standardize computer action telemetry ([#2318](https://github.com/trycua/cua/issues/2318)) ([9a29c8d](https://github.com/trycua/cua/commit/9a29c8dde15591713ddf8657050201894da3c2d8))
* **cua-driver:** support approved existing browser profiles ([#2261](https://github.com/trycua/cua/issues/2261)) ([8582630](https://github.com/trycua/cua/commit/8582630ca8f4d2d8ca0315d19dc5073b81a0fed9))
* **cua-driver:** unify tool telemetry ownership ([1435e84](https://github.com/trycua/cua/commit/1435e84a24f3d8de442091a37c229176faa2aba4))
* **cua-driver:** unify tool telemetry ownership ([ccdace9](https://github.com/trycua/cua/commit/ccdace9e7f6c01e08432e91e6eb8c882981c4d05))
* **cua-driver:** window-less desktop-scope click — macOS + Linux (unified interface) ([#2056](https://github.com/trycua/cua/issues/2056)) ([af2255c](https://github.com/trycua/cua/commit/af2255c78ba86dfdbdd49e1ce09e42b5101080b1))
* **cursor-overlay:** retina-aware rendering + arrow/teardrop selection ([c172e2a](https://github.com/trycua/cua/commit/c172e2acfa038ae437ca2d67795bf90c5c2c02e7))
* **driver:** add per-session capture scope ([#2329](https://github.com/trycua/cua/issues/2329)) ([db0ee87](https://github.com/trycua/cua/commit/db0ee870c200b5acc9a6542eabc84dc674b729c7))
* **driver:** add YAML and Rego permission policies ([#2235](https://github.com/trycua/cua/issues/2235)) ([afb25d7](https://github.com/trycua/cua/commit/afb25d740ba7f5b7bfd9970aee7b02919b10eb6e))
* **platform-linux:** native-Wayland parity (wlroots + portal + libei) ([#1966](https://github.com/trycua/cua/issues/1966)) ([519dfdf](https://github.com/trycua/cua/commit/519dfdfbd6c7cf8e10fa860b15201f84da73eb57))
* **release:** automate Driver and Lume attribution ([#2267](https://github.com/trycua/cua/issues/2267)) ([5019927](https://github.com/trycua/cua/commit/50199272cff60b11df0374dd26db365338be5744))
* **skills:** autodetect Hermes (NousResearch/hermes-agent) at ~/.hermes/skills ([#1963](https://github.com/trycua/cua/issues/1963)) ([9d90c81](https://github.com/trycua/cua/commit/9d90c815d31827f64a09d94c1d32d22c327f2770))
* **test-harness:** Linux GTK3 harness app + test (parity with macOS/Windows) ([#2050](https://github.com/trycua/cua/issues/2050)) ([aaa3f4c](https://github.com/trycua/cua/commit/aaa3f4c4ad0b88fda5f51763a200bb32863a96cd))
* **windows:** background input without z-raise + multi-cursor demos + overlay improvements ([#1809](https://github.com/trycua/cua/issues/1809)) ([53bb84c](https://github.com/trycua/cua/commit/53bb84cc71cba19f5a91c6cd99f80650a34c5c68))


### Bug Fixes

* **cua-driver-rs:** feature-gate portal+libei so bullseye CD publishes v0.6.1 ([#1967](https://github.com/trycua/cua/issues/1967)) ([5061c11](https://github.com/trycua/cua/commit/5061c11b3aa51f596f63838f87a2dca1991aa545))
* **cua-driver-rs:** make Cargo.toml the source of truth for release bumps ([#1907](https://github.com/trycua/cua/issues/1907)) ([dacde81](https://github.com/trycua/cua/commit/dacde8147e6c27ee15855e6060fe834c111ce616))
* **cua-driver-rs:** post-install + Skill hints route through mcp-config (not the broken `claude mcp add -- … --flag` line) ([#1681](https://github.com/trycua/cua/issues/1681)) ([ef7e2b6](https://github.com/trycua/cua/commit/ef7e2b605c4fa113bde25082812a2c10edb9de7a))
* **cua-driver-rs:** release installer unifies home on ~/.cua-driver + cleans up prior local install ([#1803](https://github.com/trycua/cua/issues/1803)) ([33a6893](https://github.com/trycua/cua/commit/33a6893634f47e809cf83eaed150f65304272948))
* **cua-driver-rs:** show the agent cursor by default ([#1955](https://github.com/trycua/cua/issues/1955)) ([1119035](https://github.com/trycua/cua/commit/11190356b3776f2003171872ef0f75c7f5d90d40))
* **cua-driver-rs:** wire/guide per-session cursors through the real mcp path + skills/docs ([#1787](https://github.com/trycua/cua/issues/1787)) ([18e2cbb](https://github.com/trycua/cua/commit/18e2cbb1c0c5ce221a2239abbdeb913a07777af9))
* **cua-driver/install.ps1:** resolve a valid temp dir when $env:TEMP is a missing 8.3 short path ([#1911](https://github.com/trycua/cua/issues/1911)) ([#1990](https://github.com/trycua/cua/issues/1990)) ([8395169](https://github.com/trycua/cua/commit/8395169dbe1c19a17ab4320a8e91066b1c9eefbf))
* **cua-driver/linux:** auto-discover XAUTHORITY for SSH-driven Wayland+Xwayland ([#1926](https://github.com/trycua/cua/issues/1926)) ([#1999](https://github.com/trycua/cua/issues/1999)) ([9091a30](https://github.com/trycua/cua/commit/9091a30fb4663dcadb65cdf800de774325c2deff))
* **cua-driver/linux:** bound X11 overlay render work ([#2331](https://github.com/trycua/cua/issues/2331)) ([428d7aa](https://github.com/trycua/cua/commit/428d7aa5364401c842a5e1428ba3b9ad7009e051))
* **cua-driver/linux:** fail loudly when X11 input can't be delivered on pure Wayland ([#1921](https://github.com/trycua/cua/issues/1921)) ([#1994](https://github.com/trycua/cua/issues/1994)) ([7c1d06b](https://github.com/trycua/cua/commit/7c1d06bf19d224e4690b6a537e85361cce8c81bb))
* **cua-driver/linux:** get_desktop_state screen size on pure Wayland ([#2047](https://github.com/trycua/cua/issues/2047)) ([6b2b262](https://github.com/trycua/cua/commit/6b2b2629debb2b19c57d0c0b2abdaf216ea41d3e))
* **cua-driver/linux:** glide the agent cursor to the desktop-scope click point ([#2061](https://github.com/trycua/cua/issues/2061)) ([7468487](https://github.com/trycua/cua/commit/7468487d303469b4993b960c8a2cb66289034bed))
* **cua-driver/linux:** remap a spare keycode for keysyms absent from the X keymap ([#2048](https://github.com/trycua/cua/issues/2048)) ([a139668](https://github.com/trycua/cua/commit/a139668f1c87b12bc2ce9a2d2c600252331557d9))
* **cua-driver/linux:** report dead input backend on KDE/GNOME Wayland instead of silent no-op ([#1982](https://github.com/trycua/cua/issues/1982)) ([#1992](https://github.com/trycua/cua/issues/1992)) ([3aff226](https://github.com/trycua/cua/commit/3aff22663a6409ecca1a42353ebbac3455256237))
* **cua-driver/linux:** retry root-only AT-SPI tree on cold Qt6 launch ([#1927](https://github.com/trycua/cua/issues/1927)) ([#1998](https://github.com/trycua/cua/issues/1998)) ([b64af30](https://github.com/trycua/cua/commit/b64af303f2f844f20e5de1d10214d6123bf7f680))
* **cua-driver/linux:** return structured launch_app result ([#2091](https://github.com/trycua/cua/issues/2091)) ([c0c6790](https://github.com/trycua/cua/commit/c0c67908167f3d0532683b005ad26659dcab8a34))
* **cua-driver/macos:** set_config accepts {key,value} shape (parity with Win/Linux) ([#2059](https://github.com/trycua/cua/issues/2059)) ([3def0d7](https://github.com/trycua/cua/commit/3def0d79df66b8a9d0b4dfeb71201ddebe672a1d))
* **cua-driver/windows:** retry transient BuildUpdatedCache failures instead of returning elements=0 ([#1881](https://github.com/trycua/cua/issues/1881)) ([#1996](https://github.com/trycua/cua/issues/1996)) ([7518f37](https://github.com/trycua/cua/commit/7518f37a3222761e4a3e391f0516c9ae8fe7fa34))
* **cua-driver/windows:** route DoubleClick/RightClick on Chromium targets via SendInput ([#1984](https://github.com/trycua/cua/issues/1984)) ([#1995](https://github.com/trycua/cua/issues/1995)) ([26d9298](https://github.com/trycua/cua/commit/26d9298e03cc2d6df5d470e9a3707eb21adde398))
* **cua-driver:** add DPI awareness manifest for Windows ([#1821](https://github.com/trycua/cua/issues/1821)) ([b286d9c](https://github.com/trycua/cua/commit/b286d9ccd8ea23d40da9e211dd5ad67fa69cd6a8))
* **cua-driver:** avoid opaque X11 cursor bloom ([#2328](https://github.com/trycua/cua/issues/2328)) ([e57fed5](https://github.com/trycua/cua/commit/e57fed576afba793db756d0b54e6ff6dde3387d6))
* **cua-driver:** default install.sh backend back to Swift ([#1762](https://github.com/trycua/cua/issues/1762)) ([af6bf41](https://github.com/trycua/cua/commit/af6bf41a491f39c28420aaf1abe70e257790678e))
* **cua-driver:** deliver background browser keystrokes ([a7b7413](https://github.com/trycua/cua/commit/a7b741317c86ccd3b1241421e411137f87115eb8))
* **cua-driver:** deliver trusted background browser clicks ([00f33c4](https://github.com/trycua/cua/commit/00f33c4cfaff223a0ade812bb16f4cdb16419d87))
* **cua-driver:** distinguish autostart query failures ([#2345](https://github.com/trycua/cua/issues/2345)) ([0b798a5](https://github.com/trycua/cua/commit/0b798a59cbe7f9e628ae488cb8023b9b6f990bd6))
* **cua-driver:** don't treat socket read-timeout (EAGAIN) as fatal in daemon proxy ([#1864](https://github.com/trycua/cua/issues/1864)) ([#1997](https://github.com/trycua/cua/issues/1997)) ([b651461](https://github.com/trycua/cua/commit/b651461eae8f44083e6d7e1257a4aa1031a05581))
* **cua-driver:** harden browser preview boundaries ([#2347](https://github.com/trycua/cua/pull/2347)) ([667646a](https://github.com/trycua/cua/commit/667646af2d6391d419ff2169e7b4ea3e8d7c9ffc))
* **cua-driver:** harden browser scroll and endpoint proof ([#2353](https://github.com/trycua/cua/pull/2353)) ([7510ed9](https://github.com/trycua/cua/commit/7510ed9c1f82f66c758e6d02e755350d705cacd5))
* **cua-driver:** harden existing browser attachment ([2ccb87c](https://github.com/trycua/cua/commit/2ccb87c8a9cbcaabc428243c8e7fbe809ac63709))
* **cua-driver:** harden Linux AT-SPI and input delivery ([3c63d71](https://github.com/trycua/cua/commit/3c63d712a5eab52103112cfab86fc2ca842442a3))
* **cua-driver:** harden Linux AT-SPI and input delivery ([ea599fd](https://github.com/trycua/cua/commit/ea599fdfd76f49f94a3fc4ddb5486dca68a3fbc4))
* **cua-driver:** harden macOS browser profile setup ([e6643f2](https://github.com/trycua/cua/commit/e6643f21e56e7fcee90c503f8fd39c7659d83b43))
* **cua-driver:** harden macOS input and capture delivery ([4e1aab4](https://github.com/trycua/cua/commit/4e1aab42ca4dba143aed20da72878a0ec4290739))
* **cua-driver:** harden macOS input and capture delivery ([ec908f7](https://github.com/trycua/cua/commit/ec908f74cb9f89cb6dbb7af14c18ff71105bd75a))
* **cua-driver:** harden telemetry release paths ([#2214](https://github.com/trycua/cua/issues/2214)) ([06fcc0f](https://github.com/trycua/cua/commit/06fcc0fb3bdf5d111069525d146dcb5aa2050e1b))
* **cua-driver:** harden Windows delivery and GUI validation ([5007f85](https://github.com/trycua/cua/commit/5007f85a37b4e29fea1d34c3fcc4590dd21f1e99))
* **cua-driver:** harden Windows delivery and GUI validation ([3c5c4c1](https://github.com/trycua/cua/commit/3c5c4c13552e349653e4d62e1f03e172e5cd5faa))
* **cua-driver:** Linux list_windows emits `bounds` for cross-platform parity ([#2017](https://github.com/trycua/cua/issues/2017)) ([#2018](https://github.com/trycua/cua/issues/2018)) ([9e84c1d](https://github.com/trycua/cua/commit/9e84c1d8826dc1bfba166456b34f86a9d6212e0d))
* **cua-driver:** Linux X11 and Wayland convergence ([#2182](https://github.com/trycua/cua/issues/2182)) ([51a8e25](https://github.com/trycua/cua/commit/51a8e2593fc88efd4f0678d9ab7bbba50c22c91b))
* **cua-driver:** macOS e2e convergence (conv2 3/7) ([#2183](https://github.com/trycua/cua/issues/2183)) ([1d0ff7c](https://github.com/trycua/cua/commit/1d0ff7cc3ef7cfcadbf86b8c4b96ab396e319317))
* **cua-driver:** make install-local TCC grants survive rebuilds and release↔local switches ([#2360](https://github.com/trycua/cua/pull/2360)) ([af75ca5](https://github.com/trycua/cua/commit/af75ca5e774e01efc0648a408726343e7133ccd1))
* **cua-driver:** model Linux dialog delivery ([31b4f85](https://github.com/trycua/cua/commit/31b4f85755da8d5f5e793745839e2b0639188b22))
* **cua-driver:** parse uninstall.sh under macOS /bin/bash (bash 3.2) ([#1723](https://github.com/trycua/cua/issues/1723)) ([d720891](https://github.com/trycua/cua/commit/d72089181db06d8530bf15023757fbc0a8a65c57))
* **cua-driver:** persist set_config to disk on Windows + Linux ([#2034](https://github.com/trycua/cua/issues/2034)) ([e08574c](https://github.com/trycua/cua/commit/e08574ca0b3c7ca5c0d9ae33e6ceeac9a45e0d20))
* **cua-driver:** preserve approved Windows CDP port proof ([2527e77](https://github.com/trycua/cua/commit/2527e771ca0ea5aaed0c3d62d52ff4b07322264a))
* **cua-driver:** preserve cross-platform browser posture ([6ea7806](https://github.com/trycua/cua/commit/6ea780690388c33498a8111bc618d7fd0bc8d196))
* **cua-driver:** report unknown browser tab selection ([6611622](https://github.com/trycua/cua/commit/6611622d6c6ef355661c80b6ecae765694088153))
* **cua-driver:** reset TCC grant on release/local signing transition ([fa309eb](https://github.com/trycua/cua/commit/fa309eb5ed0aac1e63c9eaf80dcb2a7749b8b472))
* **cua-driver:** retain country-only telemetry ([#2217](https://github.com/trycua/cua/issues/2217)) ([a705c2a](https://github.com/trycua/cua/commit/a705c2ac463392109063c171ca4586a29811103c))
* **cua-driver:** retry daemon socket writes on EAGAIN, write-side mirror of [#1997](https://github.com/trycua/cua/issues/1997) ([#2036](https://github.com/trycua/cua/issues/2036)) ([d524d97](https://github.com/trycua/cua/commit/d524d97b5a414a9df9d62767d627f24b17bb6353))
* **cua-driver:** retry transient Windows CDP discovery ([4f5abc2](https://github.com/trycua/cua/commit/4f5abc2a231e9a8565326d7f58e78477f09e2666))
* **cua-driver:** reuse self-signed local identity ([a27753e](https://github.com/trycua/cua/commit/a27753e457be1947728fcaa298f077bb306172e9))
* **cua-driver:** stabilize background browser tabs ([3348fc5](https://github.com/trycua/cua/commit/3348fc5778e5b0dfb9402d2c13048c301eda9f57))
* **cua-driver:** target page JavaScript exactly ([#2166](https://github.com/trycua/cua/issues/2166)) ([fb5bc19](https://github.com/trycua/cua/commit/fb5bc192a5311d0519447f1d301bdf0b0c93bbb0))
* **cua-driver:** uninstall.ps1 one-liner crashes iex with "Unexpected attribute 'CmdletBinding'" ([#1750](https://github.com/trycua/cua/issues/1750)) ([b8cbe85](https://github.com/trycua/cua/commit/b8cbe852b19e8b4de18f967636192e9175c91380))
* **cua-driver:** wait for background tab input readiness ([a19e909](https://github.com/trycua/cua/commit/a19e909db8bfd236c8f71ab56edfd4c3fdc7c807))
* **cua-driver:** Windows e2e convergence ([#2180](https://github.com/trycua/cua/issues/2180)) ([88f88e1](https://github.com/trycua/cua/commit/88f88e1b5a31810699781e49f2dd9b9733fbaa82))
* **driver:** remove current autostart services on uninstall ([#2358](https://github.com/trycua/cua/issues/2358)) ([4a492f3](https://github.com/trycua/cua/commit/4a492f36704eaf063a82eadd0469d08684c7a1f5))
* **driver:** require daemon-backed calls and stabilize E2E ([#2338](https://github.com/trycua/cua/issues/2338)) ([9251bb0](https://github.com/trycua/cua/commit/9251bb006018d829b452e7109e322eab3f8c9633))
* **get_window_state:** 30s timeout + 2000-node cap for heavy webview apps ([#1754](https://github.com/trycua/cua/issues/1754)) ([73a84f5](https://github.com/trycua/cua/commit/73a84f5d1f2092fbd58e3a53cd1d61f0f3c3807e))
* **release:** synchronize driver skill versions ([#2362](https://github.com/trycua/cua/pull/2362)) ([512e45a](https://github.com/trycua/cua/commit/512e45a03fc0b4390f3d29b6443db5821157f7a0))
