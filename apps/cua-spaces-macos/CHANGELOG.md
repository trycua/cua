# Changelog

## [0.47.3](https://github.com/trycua/cua/compare/cua-spaces-v0.47.2...cua-spaces-v0.47.3) (2027-01-02)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.92.2 in Cua Spaces ([#12029](https://github.com/trycua/cua/issues/12029)) ([d4fb0e0](https://github.com/trycua/cua/commit/d4fb0e083f8cf753592dcdc1ef8826d726ef8a96))

## [0.47.2](https://github.com/trycua/cua/compare/cua-spaces-v0.47.1...cua-spaces-v0.47.2) (2027-01-02)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.92.0 in Cua Spaces ([#11578](https://github.com/trycua/cua/issues/11578)) ([0277c22](https://github.com/trycua/cua/commit/0277c225e5c762024b94eb6fa7e92c5dfb16e925))

## [0.47.1](https://github.com/trycua/cua/compare/cua-spaces-v0.47.0...cua-spaces-v0.47.1) (2027-01-01)


### Bug Fixes

* **cua-spaces-web:** keep command blocks and nested lists inside list items in chat ([#12003](https://github.com/trycua/cua/issues/12003)) ([9a0c9bf](https://github.com/trycua/cua/commit/9a0c9bf8bb5f55133b76fc0692bf8163e75077b7))

## [0.47.0](https://github.com/trycua/cua/compare/cua-spaces-v0.46.80...cua-spaces-v0.47.0) (2027-01-01)


### Features

* **cua-relay:** cap all relayed traffic per month ([#11989](https://github.com/trycua/cua/issues/11989)) ([24fe780](https://github.com/trycua/cua/commit/24fe7809bad7f7a7e1d4556218803d79977852c2))
* **cua-sdk:** download a byte range of a guest file ([#11986](https://github.com/trycua/cua/issues/11986)) ([b67177a](https://github.com/trycua/cua/commit/b67177ac5fab1aaf79f0919c40e2d5f4dafb4911))


### Bug Fixes

* **cua-sdk:** report agent links without their Markdown markers ([#11966](https://github.com/trycua/cua/issues/11966)) ([330b733](https://github.com/trycua/cua/commit/330b73328e7efa796cbc57f3e7a96fb65c966dde))
* **cua-spaces-desktop:** keep the notifications poll alive and bounded when the daemon hangs ([#11984](https://github.com/trycua/cua/issues/11984)) ([71a8a57](https://github.com/trycua/cua/commit/71a8a57e17a0f7abdf3b68861797e8260ca815b4))

## [0.46.80](https://github.com/trycua/cua/compare/cua-spaces-v0.46.79...cua-spaces-v0.46.80) (2027-01-01)


### Bug Fixes

* **spaces-macos:** bundle cua 0.36.39 in Cua Spaces ([#11971](https://github.com/trycua/cua/issues/11971)) ([b5b3d0f](https://github.com/trycua/cua/commit/b5b3d0fe56fa519e63b630d22b877d3e6c13bca4))

## [0.46.79](https://github.com/trycua/cua/compare/cua-spaces-v0.46.78...cua-spaces-v0.46.79) (2027-01-01)


### Bug Fixes

* **cua-compat:** keep standard JWT claims when extra claims collide ([#11949](https://github.com/trycua/cua/issues/11949)) ([23d1c11](https://github.com/trycua/cua/commit/23d1c11d1030dd06b994f31e5441fc808e682988))
* **cua-python:** reset the agent-stream empty-poll watchdog when events arrive ([#11955](https://github.com/trycua/cua/issues/11955)) ([670a60f](https://github.com/trycua/cua/commit/670a60f8b56bde1479f2a4891522be9f4af9e749))
* **cua-spaces-desktop:** reject a bad epoch in teleport.thumbnail instead of crashing ([#11954](https://github.com/trycua/cua/issues/11954)) ([f8612a3](https://github.com/trycua/cua/commit/f8612a34c09b0ae4498009745198ddb176256f5d))
* **cua-spaces-web:** keep the port in this computer's own direct Space id ([#11958](https://github.com/trycua/cua/issues/11958)) ([2d84e14](https://github.com/trycua/cua/commit/2d84e1409680cd8c07cbb369bdf97d561e9d5e7c))
* **cua-spaces:** refuse a bad send_file subdirectory before reading files ([#11950](https://github.com/trycua/cua/issues/11950)) ([6e652ac](https://github.com/trycua/cua/commit/6e652ac0cf2288a192b1980a1083b99d8e08d99d))

## [0.46.78](https://github.com/trycua/cua/compare/cua-spaces-v0.46.77...cua-spaces-v0.46.78) (2027-01-01)


### Bug Fixes

* **cua-compat:** match Basic auth scheme case-insensitively in E2B envd requests ([#11944](https://github.com/trycua/cua/issues/11944)) ([9622f81](https://github.com/trycua/cua/commit/9622f81560dc48de25fba30bce5ea843871a2ee9))

## [0.46.77](https://github.com/trycua/cua/compare/cua-spaces-v0.46.76...cua-spaces-v0.46.77) (2027-01-01)


### Bug Fixes

* **cua-compat:** resolve numeric USER uids from /etc/passwd before su ([#11939](https://github.com/trycua/cua/issues/11939)) ([e8237bc](https://github.com/trycua/cua/commit/e8237bcac2cfee1cb52ea117192e39a5ea7ac2d5))

## [0.46.76](https://github.com/trycua/cua/compare/cua-spaces-v0.46.75...cua-spaces-v0.46.76) (2027-01-01)


### Bug Fixes

* **cua-spacesd-client:** wait on the flood signal, not a racing send-counter stall ([#11933](https://github.com/trycua/cua/issues/11933)) ([bb1abd9](https://github.com/trycua/cua/commit/bb1abd9838b38337fdfbc00e3f94c4061e1a37fb))
* **cua-spaces:** keep rootfs symlinks on ADD and setuid bits on COPY --chown ([#11932](https://github.com/trycua/cua/issues/11932)) ([86b07f7](https://github.com/trycua/cua/commit/86b07f7348fb30929967716b114eda93719da6a1))

## [0.46.75](https://github.com/trycua/cua/compare/cua-spaces-v0.46.74...cua-spaces-v0.46.75) (2027-01-01)


### Bug Fixes

* **cua-spaces-desktop:** hand the drop well's paths over once ([#11931](https://github.com/trycua/cua/issues/11931)) ([f39945f](https://github.com/trycua/cua/commit/f39945fca65e7e4e2cedf0a9d200c1d2fc198466))

## [0.46.74](https://github.com/trycua/cua/compare/cua-spaces-v0.46.73...cua-spaces-v0.46.74) (2027-01-01)


### Bug Fixes

* **cua-spaces-ext:** start a new agent home from a phone without a deleted home's access ([#11913](https://github.com/trycua/cua/issues/11913)) ([b0b0da4](https://github.com/trycua/cua/commit/b0b0da408d3d148bab2067a867ee0c5cacad5b90))
* **cua-spaces-web:** reject dot-dot segments in a typed repo's owner and name ([#11915](https://github.com/trycua/cua/issues/11915)) ([d84fe19](https://github.com/trycua/cua/commit/d84fe19f463a44a43f964fc14685ebf0980b7226))
* **cua:** hide the link of a Share when it is printed ([#11904](https://github.com/trycua/cua/issues/11904)) ([1148d39](https://github.com/trycua/cua/commit/1148d39037b2164585c5e801b002168899a8bd98))

## [0.46.73](https://github.com/trycua/cua/compare/cua-spaces-v0.46.72...cua-spaces-v0.46.73) (2027-01-01)


### Bug Fixes

* **spaces-macos:** bundle cua 0.36.36 in Cua Spaces ([#11925](https://github.com/trycua/cua/issues/11925)) ([a4fc4af](https://github.com/trycua/cua/commit/a4fc4af7b0be065fc8badbfcae4c6e1b55d715be))

## [0.46.72](https://github.com/trycua/cua/compare/cua-spaces-v0.46.71...cua-spaces-v0.46.72) (2027-01-01)


### Bug Fixes

* **cua-compat:** keep a stopped gateway from writing over the next one's state ([#11894](https://github.com/trycua/cua/issues/11894)) ([5cbca82](https://github.com/trycua/cua/commit/5cbca82ad721b820995599086e1a6300d4b34623))
* **cua-compat:** keep PATH and give WORKDIR its owner in Daytona builds ([#11899](https://github.com/trycua/cua/issues/11899)) ([7ac8eb2](https://github.com/trycua/cua/commit/7ac8eb213173ebc030730dd72b288a0822ac8780))
* **cua-spaces-web:** stop substring grants from auto-approving a different machine ([#11906](https://github.com/trycua/cua/issues/11906)) ([9e8253c](https://github.com/trycua/cua/commit/9e8253c67d9465a40aab04b92140c04125be8bc9))

## [0.46.71](https://github.com/trycua/cua/compare/cua-spaces-v0.46.70...cua-spaces-v0.46.71) (2027-01-01)


### Bug Fixes

* **cua-compat:** create no Space that the gateway could not journal ([#11853](https://github.com/trycua/cua/issues/11853)) ([a074726](https://github.com/trycua/cua/commit/a0747266f5a4076637396ebe0fc1ee27c22fecc8))
* **cua-compat:** give WORKDIR and the copied uv their owner in Modal image builds ([#11860](https://github.com/trycua/cua/issues/11860)) ([3a4f8e3](https://github.com/trycua/cua/commit/3a4f8e3248ec57c95860ac078af3d8f9abe81005))
* **cua-compat:** keep dollar signs in quoted values of Daytona builds ([#11826](https://github.com/trycua/cua/issues/11826)) ([e4b56cf](https://github.com/trycua/cua/commit/e4b56cfecff05fda59b64c1bb82ada73c2f345e8))
* **cua-compat:** keep the owner of an existing WORKDIR in E2B template builds ([#11834](https://github.com/trycua/cua/issues/11834)) ([33196e5](https://github.com/trycua/cua/commit/33196e5773c702c18421205caa9c0662273195c6))
* **cua-compat:** run Daytona build commands in the Dockerfile's SHELL ([#11873](https://github.com/trycua/cua/issues/11873)) ([743de58](https://github.com/trycua/cua/commit/743de5881a0baac1bdfb68ca3b21ac6bff42f3b6))
* **cua-compat:** set COPY owner and mode on the copied files only in Modal image builds ([#11816](https://github.com/trycua/cua/issues/11816)) ([49a42a3](https://github.com/trycua/cua/commit/49a42a3a04fa979202561dd3ade2bc45a2f70a39))
* **cua-image:** find Docker Hub logins kept in a credential helper ([#11837](https://github.com/trycua/cua/issues/11837)) ([5389676](https://github.com/trycua/cua/commit/5389676f629744924a84fb15388bb4fd44d0174c))
* **cua-python:** hide the credentials in a URL when a record is printed ([#11884](https://github.com/trycua/cua/issues/11884)) ([a2c143a](https://github.com/trycua/cua/commit/a2c143ab969b62ae5bd87f1f192f1c6066646e9a))
* **cua-python:** keep the downloaded CLI in one place when its path starts with ~ ([#11872](https://github.com/trycua/cua/issues/11872)) ([dc61128](https://github.com/trycua/cua/commit/dc61128169dc5b3e21a1f13adbd9ab7876ceb1b8))
* **cua-python:** name a CUA_CLI_BINARY that points at no file ([#11867](https://github.com/trycua/cua/issues/11867)) ([bd00a1b](https://github.com/trycua/cua/commit/bd00a1b4a201477ea71d40220e1d16650d6c6729))
* **cua-spaces-desktop:** follow a session that ends or changes outside the app ([#11892](https://github.com/trycua/cua/issues/11892)) ([cf14a2f](https://github.com/trycua/cua/commit/cf14a2f6d3bd3423a101f305ce04e9252f409c95))
* **cua-spaces-desktop:** keep this machine's sharing status after a slow read ([#11865](https://github.com/trycua/cua/issues/11865)) ([89fce0b](https://github.com/trycua/cua/commit/89fce0b7bae9cd576497e90ebcda37aa170c6563))
* **cua-spaces-desktop:** let the app set child Space budgets and control services ([#11880](https://github.com/trycua/cua/issues/11880)) ([f3a57f0](https://github.com/trycua/cua/commit/f3a57f020ffce7eb82e2c77247a51d67dbc89eb4))
* **cua-spaces-desktop:** say when a setting could not be saved ([#11859](https://github.com/trycua/cua/issues/11859)) ([e620d1a](https://github.com/trycua/cua/commit/e620d1aefe4af313b989064cb7deb4ee5ea265f6))
* **cua-spaces-desktop:** start a new agent home without a deleted home's access ([#11871](https://github.com/trycua/cua/issues/11871)) ([e4f3989](https://github.com/trycua/cua/commit/e4f3989585a53fe71865b26a4d479af80fb8e6e8))
* **cua-spaces-web:** cancel a copied join code when its settings change ([#11869](https://github.com/trycua/cua/issues/11869)) ([cc93d5f](https://github.com/trycua/cua/commit/cc93d5fab8b0447675f8dac46f1e0407d04ea697))
* **cua-spaces-web:** keep the order to try when the default Space changes ([#11856](https://github.com/trycua/cua/issues/11856)) ([d0bbaaa](https://github.com/trycua/cua/commit/d0bbaaa1a4eda59277e18ab3a1a67aa277521a32))
* **cua-spaces-web:** say when a code to add a computer could not be revoked ([#11852](https://github.com/trycua/cua/issues/11852)) ([975baff](https://github.com/trycua/cua/commit/975baff0d120866fa321f0c0ae6466f99d0d9ac6))
* **cua-spaces-web:** say when a saved sign-in could not be removed or renamed ([#11843](https://github.com/trycua/cua/issues/11843)) ([75aae62](https://github.com/trycua/cua/commit/75aae62110ddfb8c436e2c7e32d7787e5d428821))
* **cua-spaces-web:** say when Cua could not be taken out of a coding app ([#11878](https://github.com/trycua/cua/issues/11878)) ([606bd08](https://github.com/trycua/cua/commit/606bd084842dcb1643f25c1b1eff2f5f51954748))
* **cua-spaces-web:** say when who has access to the Volume could not be read ([#11830](https://github.com/trycua/cua/issues/11830)) ([8021d76](https://github.com/trycua/cua/commit/8021d760cef25b5b041c657a74cfa84c987fe8ea))
* **cua-spaces-web:** send a message again once from a "can't be woken" note ([#11896](https://github.com/trycua/cua/issues/11896)) ([20df606](https://github.com/trycua/cua/commit/20df606cdb1d4b16a770b5c210c44fecd3a9b350))
* **cua-spaces-web:** send messages typed while a job's Space is being made ([#11888](https://github.com/trycua/cua/issues/11888)) ([5d113f3](https://github.com/trycua/cua/commit/5d113f3cede3fc013c2fdeebc4b8fbe540a111fd))
* **cua-spaces:** give WORKDIR directories and unpacked ADD archives their owner ([#11887](https://github.com/trycua/cua/issues/11887)) ([7f88042](https://github.com/trycua/cua/commit/7f8804286e0e6694563c9ae89f5dd1efefe70d32))
* **cua-spaces:** keep the image's own directories as they are on COPY ([#11812](https://github.com/trycua/cua/issues/11812)) ([42829b1](https://github.com/trycua/cua/commit/42829b1efed4e655249cd35dd68b2d81fe6ca758))
* **spaces-macos:** bundle cua 0.36.34 in Cua Spaces ([#11845](https://github.com/trycua/cua/issues/11845)) ([b6618a2](https://github.com/trycua/cua/commit/b6618a2aa127a6add64b333c57d4e8bdbcff2dfd))

## [0.46.70](https://github.com/trycua/cua/compare/cua-spaces-v0.46.69...cua-spaces-v0.46.70) (2027-01-01)


### Bug Fixes

* **cua-cli:** keep a share daily cap under half a MiB from turning the cap off ([#11754](https://github.com/trycua/cua/issues/11754)) ([60be65c](https://github.com/trycua/cua/commit/60be65cd79e977f4b8dbfdcc928201fcc80db3fe))
* **cua-cli:** keep plus and minus keys in hotkeys ([#11744](https://github.com/trycua/cua/issues/11744)) ([a60666d](https://github.com/trycua/cua/commit/a60666d5e0e1715d28c3441bf07e3950170e8d35))
* **cua-compat:** apply every Dockerfile substitution form in Daytona builds ([#11757](https://github.com/trycua/cua/issues/11757)) ([c4fa19d](https://github.com/trycua/cua/commit/c4fa19d500ac1c88a6d27a1ce3ef205b50f62de0))
* **cua-compat:** keep dollar signs in quoted values of Modal images ([#11787](https://github.com/trycua/cua/issues/11787)) ([ce7de53](https://github.com/trycua/cua/commit/ce7de5306d8293f499299077023f085825c23736))
* **cua-compat:** press the plus key in Daytona hotkeys ([#11747](https://github.com/trycua/cua/issues/11747)) ([707a6b7](https://github.com/trycua/cua/commit/707a6b723c8d18d7e4592baba639f12d520c5d50))
* **cua-compat:** set COPY owner and mode on the copied files only in Daytona builds ([#11800](https://github.com/trycua/cua/issues/11800)) ([24a3e76](https://github.com/trycua/cua/commit/24a3e768e3a58f487369fa8fe5cabe6899690b5e))
* **cua-compat:** set COPY owner and mode on the copied files only in E2B template builds ([#11808](https://github.com/trycua/cua/issues/11808)) ([cf56916](https://github.com/trycua/cua/commit/cf569161ac8beaa94222ae5ed4dd080c3691ed35))
* **cua-contrib:** prevent poll count overflow on large durations ([#11732](https://github.com/trycua/cua/issues/11732)) ([7962e76](https://github.com/trycua/cua/commit/7962e768693f780f4e38ef21655ea9ed2743c65a))
* **cua-image:** read quoted WORKDIR, USER and COPY flags as Docker does ([#11792](https://github.com/trycua/cua/issues/11792)) ([68ef38e](https://github.com/trycua/cua/commit/68ef38e980902fb4e789a63e78099029c38559cf))
* **cua-media-codec:** guard zero rate and channels in audio timing ([#11739](https://github.com/trycua/cua/issues/11739)) ([a3ff846](https://github.com/trycua/cua/commit/a3ff8460d0c5716abbeaf1d05945efcb90e6b294))
* **cua-snapshot-sync:** reject colons in snapshot file names regardless of directory ([#11725](https://github.com/trycua/cua/issues/11725)) ([65cdf03](https://github.com/trycua/cua/commit/65cdf03cfbc09ddbbd594dec1e34f04c28118ad2))
* **cua-spaces-desktop:** keep experiments the CLI changed when the app saves settings ([#11780](https://github.com/trycua/cua/issues/11780)) ([198ba8d](https://github.com/trycua/cua/commit/198ba8de76d904f158a7f1f843e7318d1116a667))
* **cua-spaces-desktop:** keep the Windows tray app running when a viewer is the last window closed ([#11773](https://github.com/trycua/cua/issues/11773)) ([9a26dc8](https://github.com/trycua/cua/commit/9a26dc807a3c2105334c6250c497dff6f9992f1b))
* **cua-spaces-desktop:** prevent HOME_WIN regex from matching inside file:// URLs ([#11742](https://github.com/trycua/cua/issues/11742)) ([4db9994](https://github.com/trycua/cua/commit/4db99942d48c7fa731e6ed0eb04fbf69fb755ca5))
* **cua-spaces-desktop:** say when a change to this machine did not run ([#11817](https://github.com/trycua/cua/issues/11817)) ([de1c1d3](https://github.com/trycua/cua/commit/de1c1d3fd70e58410275b76704fbe8bb8cfbbc7b))
* **cua-spaces-desktop:** say when a Space could not be deleted ([#11804](https://github.com/trycua/cua/issues/11804)) ([6cabc4a](https://github.com/trycua/cua/commit/6cabc4a6deedbcc7906dd3b60e823ed99d617d7d))
* **cua-spaces-web:** avoid matching file:// scheme as a Windows drive in crash scrub ([#11741](https://github.com/trycua/cua/issues/11741)) ([371d0e8](https://github.com/trycua/cua/commit/371d0e8d66e32e0fd61f4c27652be3cbd22aa922))
* **cua-spaces-web:** don't call a large file failed while it is still being sent ([#11775](https://github.com/trycua/cua/issues/11775)) ([6d05b0c](https://github.com/trycua/cua/commit/6d05b0cff645018dd5ec5d63506c6bbb5c9118a6))
* **cua-spaces-web:** don't open every port when a typed one wasn't added ([#11789](https://github.com/trycua/cua/issues/11789)) ([161e3c8](https://github.com/trycua/cua/commit/161e3c89c9865c964f4d816e2760e9f1280a3ff0))
* **cua-spaces-web:** don't send a message when Enter confirms Japanese or Chinese input ([#11752](https://github.com/trycua/cua/issues/11752)) ([e70662e](https://github.com/trycua/cua/commit/e70662e22554e38ebd91a6262d83478204710ade))
* **cua-spaces-web:** include people from nested Spaces on the computer's card ([#11733](https://github.com/trycua/cua/issues/11733)) ([21ff291](https://github.com/trycua/cua/commit/21ff291612c41d9633599ff87c92ec0d4466e912))
* **cua-spaces-web:** keep a Home task and its reply when the computer refuses ([#11809](https://github.com/trycua/cua/issues/11809)) ([049f5a8](https://github.com/trycua/cua/commit/049f5a8200468f0beecb6ffc96e81303bed14d5e))
* **cua-spaces-web:** keep balanced parentheses in links agents write in chat ([#11738](https://github.com/trycua/cua/issues/11738)) ([b1367da](https://github.com/trycua/cua/commit/b1367da884373a36dd4909a5086648046567e95b))
* **cua-spaces-web:** keep CI Runners up to date when a refresh is slow ([#11745](https://github.com/trycua/cua/issues/11745)) ([abab663](https://github.com/trycua/cua/commit/abab663ce7acdb5a68cf087ea60e9f835451a6da))
* **cua-spaces-web:** say when this computer could not be removed or stop sharing ([#11813](https://github.com/trycua/cua/issues/11813)) ([43743a5](https://github.com/trycua/cua/commit/43743a5cc7ee4dc53c8edbe55e1d30e7569b8b98))
* **cua-spaces-web:** scrub exception type and module in crash reports ([#11723](https://github.com/trycua/cua/issues/11723)) ([944a1cc](https://github.com/trycua/cua/commit/944a1ccb955af53702367f152e4a98ec40ab1307))
* **cua-spaces-web:** try a failed job again on the computer it was placed on ([#11772](https://github.com/trycua/cua/issues/11772)) ([d791f01](https://github.com/trycua/cua/commit/d791f012aae383b161077cfb6f13a58dad93ace2))
* **cua-spaces:** apply the first .dockerignore pattern after a byte order mark ([#11763](https://github.com/trycua/cua/issues/11763)) ([ec47342](https://github.com/trycua/cua/commit/ec4734262b427ed124a32f25b14b68f71963c993))
* **cua-spaces:** use the scheme's port for stream URLs without one ([#11749](https://github.com/trycua/cua/issues/11749)) ([e034d08](https://github.com/trycua/cua/commit/e034d08e5f1d9e90358692d3f1fce33d14d7297e))
* **cua-volume:** keep replication running on Windows right after a boot ([#11777](https://github.com/trycua/cua/issues/11777)) ([19acb04](https://github.com/trycua/cua/commit/19acb0411121acfcb4c61fcc4d881c205b0c49c0))
* **spaces-macos:** bundle cua 0.36.33 in Cua Spaces ([#11726](https://github.com/trycua/cua/issues/11726)) ([a9becfd](https://github.com/trycua/cua/commit/a9becfd9ff67fa13ab41bcd9f43bce48e7527262))

## [0.46.69](https://github.com/trycua/cua/compare/cua-spaces-v0.46.68...cua-spaces-v0.46.69) (2026-12-31)


### Bug Fixes

* **cua-cli:** check ZIP format limits in ZipWriter before writing ([#11691](https://github.com/trycua/cua/issues/11691)) ([3c0ec8b](https://github.com/trycua/cua/commit/3c0ec8bc0219e6470bd6f3fe97b4dd9c4f8533f3))
* **cua-spaces-web:** wait for Wipe button to re-enable after Dismiss in keyvault test ([#11698](https://github.com/trycua/cua/issues/11698)) ([6d6c612](https://github.com/trycua/cua/commit/6d6c612a9a19b386ca801d1612e8090e7e1399d9))
* **cua-spaces:** parse bare-number sleep durations as seconds ([#11686](https://github.com/trycua/cua/issues/11686)) ([5a0a7b3](https://github.com/trycua/cua/commit/5a0a7b30054ce01f9dd06a2b0322c5d113d81777))


### Performance Improvements

* **cua-volume:** halve dirty-file lock contention on the mount's read path ([#11685](https://github.com/trycua/cua/issues/11685)) ([28bf833](https://github.com/trycua/cua/commit/28bf8330ba2fe61c356fad572c676ec6611bba5c))

## [0.46.68](https://github.com/trycua/cua/compare/cua-spaces-v0.46.67...cua-spaces-v0.46.68) (2026-12-31)


### Bug Fixes

* **cua-agents:** do not skip event data when read_page is called with max=0 ([#11682](https://github.com/trycua/cua/issues/11682)) ([ece4dae](https://github.com/trycua/cua/commit/ece4dae222c69ba6ad6a2139a98b8ebbedf604b2))
* **cua-compat:** keep accents, CJK and emoji whole in Modal and E2B logs ([#11672](https://github.com/trycua/cua/issues/11672)) ([e160613](https://github.com/trycua/cua/commit/e16061327b0f23735608755f4f25d9e0f209893e))
* **cua-sdk:** add a group chat reply once when polls overlap ([#11665](https://github.com/trycua/cua/issues/11665)) ([c06f79b](https://github.com/trycua/cua/commit/c06f79b64e44023bacc29a8f1b030a4ceee8472c))
* **cua-spaces-web:** keep the chosen reasoning level across page reloads ([#11678](https://github.com/trycua/cua/issues/11678)) ([c2fd947](https://github.com/trycua/cua/commit/c2fd947893f2921da7dbdd438386370d811032fd))
* **cua-spaces-web:** keep the underscores in names agents write in chat ([#11637](https://github.com/trycua/cua/issues/11637)) ([31b9723](https://github.com/trycua/cua/commit/31b9723c8140c3b75a48fedae2a7e55bd10c4a4c))
* **cua-spaces-web:** name finished tool calls and keep subagent text out of runs ([#11647](https://github.com/trycua/cua/issues/11647)) ([ee2b819](https://github.com/trycua/cua/commit/ee2b819e7f90752f5e85c5625f69980d1eb7f4e7))
* **cua-spaces-web:** normalize line endings inside inline code spans ([#11684](https://github.com/trycua/cua/issues/11684)) ([d2f01b0](https://github.com/trycua/cua/commit/d2f01b0f6f89d9f9e70975391b3c69621e471bb1))
* **cua-spaces-web:** show jobs from nested Spaces on Home's computer cards ([#11667](https://github.com/trycua/cua/issues/11667)) ([50381b6](https://github.com/trycua/cua/commit/50381b66c2e762eaeed2455904ae3c572e4a54ed))
* **cua-spaces-web:** stop agents quoting the message right above them ([#11654](https://github.com/trycua/cua/issues/11654)) ([e0681e5](https://github.com/trycua/cua/commit/e0681e54d01009c30d3c5f3729384936ac5f1dfe))
* **cua-spaces:** open a working window when the app is launched again while it starts ([#11666](https://github.com/trycua/cua/issues/11666)) ([2d4559a](https://github.com/trycua/cua/commit/2d4559a27f61f415b4ab18967a893eb61763a08a))
* **cua-spaces:** send no crash reports when a usage data switch is set to an unknown word ([#11640](https://github.com/trycua/cua/issues/11640)) ([fdb87a0](https://github.com/trycua/cua/commit/fdb87a073e6bd74b99eeed3a5b8c78d07ab5987d))
* **cua-spaces:** send no crash reports when a usage data switch is set to an unknown word ([#11640](https://github.com/trycua/cua/issues/11640)) ([6cbdde1](https://github.com/trycua/cua/commit/6cbdde1745e16a78dc91528ecd527f2e991552c9))
* **cua-vmm:** keep multi-byte characters whole in container console logs ([#11679](https://github.com/trycua/cua/issues/11679)) ([880a53a](https://github.com/trycua/cua/commit/880a53afb9741b2f63acb4ed9f91efdf64e224d4))
* **cua:** bound the queues of viewer input, media control and replica links ([#11655](https://github.com/trycua/cua/issues/11655)) ([2f7ef8e](https://github.com/trycua/cua/commit/2f7ef8e493abb6dac966bde9787057f8db03cc6e))
* **spaces-macos:** bundle cua 0.36.32 in Cua Spaces ([#11622](https://github.com/trycua/cua/issues/11622)) ([2bf5a6d](https://github.com/trycua/cua/commit/2bf5a6dd5b106391078f2aaab7ffcaed798a3c49))


### Performance Improvements

* **cua-sdk:** read scrolled agent transcripts 7 times faster or more ([#11642](https://github.com/trycua/cua/issues/11642)) ([aa9f123](https://github.com/trycua/cua/commit/aa9f123f93ce8827112421b7931d2203da48655f))
* **cua-spaces-web:** place each Space on its machine once per list ([#11636](https://github.com/trycua/cua/issues/11636)) ([d49ef35](https://github.com/trycua/cua/commit/d49ef3552648d572a3d68a3a930ab738939a87c2))
* **cua-spacesd,cua-compat:** find form upload boundaries 20 times faster ([#11624](https://github.com/trycua/cua/issues/11624)) ([ac45880](https://github.com/trycua/cua/commit/ac4588081a39e3f166f68bd22f3b6980181c40a7))
* **cua-spaces:** read new thread messages 9 to 20 times faster ([#11649](https://github.com/trycua/cua/issues/11649)) ([5a243cb](https://github.com/trycua/cua/commit/5a243cba2e969e4e1e90a00d375e6ed2666051c2))
* **cua-volume:** scan agent files for secrets 4 to 8 times faster ([#11631](https://github.com/trycua/cua/issues/11631)) ([c1a0421](https://github.com/trycua/cua/commit/c1a04218e9497113c6ef37f885ee7d964d806d75))
* **cua-volume:** scan agent files for secrets 4 to 8 times faster ([#11631](https://github.com/trycua/cua/issues/11631)) ([e3e7dfb](https://github.com/trycua/cua/commit/e3e7dfb6536085df237ab6044711e4a5f5defda4))

## [0.46.67](https://github.com/trycua/cua/compare/cua-spaces-v0.46.66...cua-spaces-v0.46.67) (2026-12-31)


### Bug Fixes

* **cua:** keep quotes and words with spaces in commands for Windows guests ([#11604](https://github.com/trycua/cua/issues/11604)) ([9d0cf69](https://github.com/trycua/cua/commit/9d0cf6987d98ddb5c54bfba37e906d2df6ecb5e9)), closes [#11557](https://github.com/trycua/cua/issues/11557) [#11560](https://github.com/trycua/cua/issues/11560)
* **deps:** bump glob to 15.0.14 and minimatch to 11.0.31 ([#11605](https://github.com/trycua/cua/issues/11605)) ([3cdc180](https://github.com/trycua/cua/commit/3cdc18044b7ab68931269dc47e2dac3e618e9f64))
* **spaces-macos:** bundle cua 0.36.31 in Cua Spaces ([#11599](https://github.com/trycua/cua/issues/11599)) ([511602b](https://github.com/trycua/cua/commit/511602b025d27a9909ae9bea6502dcc994b9f77e))

## [0.46.66](https://github.com/trycua/cua/compare/cua-spaces-v0.46.65...cua-spaces-v0.46.66) (2026-12-31)


### Bug Fixes

* **spaces-macos:** bundle cua 0.36.30 in Cua Spaces ([#11589](https://github.com/trycua/cua/issues/11589)) ([535038d](https://github.com/trycua/cua/commit/535038d222dbaa011cc38985a460b56d8cbaac7c))

## [0.46.65](https://github.com/trycua/cua/compare/cua-spaces-v0.46.64...cua-spaces-v0.46.65) (2026-12-31)


### Performance Improvements

* **cua:** convert video frames between BGRA and I420 by row ([#11586](https://github.com/trycua/cua/issues/11586)) ([23d3095](https://github.com/trycua/cua/commit/23d309531e5d9c25e812854497e5ce876f173fd2))

## [0.46.64](https://github.com/trycua/cua/compare/cua-spaces-v0.46.63...cua-spaces-v0.46.64) (2026-12-31)


### Performance Improvements

* **cua:** copy Python SDK payloads to Rust in bulk ([#11573](https://github.com/trycua/cua/issues/11573)) ([76a950f](https://github.com/trycua/cua/commit/76a950fc5e1e630af8f3624bd53353cd9b8cdef3))

## [0.46.63](https://github.com/trycua/cua/compare/cua-spaces-v0.46.62...cua-spaces-v0.46.63) (2026-12-31)


### Bug Fixes

* **spaces-macos:** bundle cua 0.36.29 in Cua Spaces ([#11552](https://github.com/trycua/cua/issues/11552)) ([6d4e1bf](https://github.com/trycua/cua/commit/6d4e1bf2b3d909f728d68f182d09af6df3b6313b))

## [0.46.62](https://github.com/trycua/cua/compare/cua-spaces-v0.46.61...cua-spaces-v0.46.62) (2026-12-31)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.90.0 in Cua Spaces ([#11493](https://github.com/trycua/cua/issues/11493)) ([e00e6d9](https://github.com/trycua/cua/commit/e00e6d97dc9779e82f287da60cc1d9bb01bc72c4))

## [0.46.61](https://github.com/trycua/cua/compare/cua-spaces-v0.46.60...cua-spaces-v0.46.61) (2026-12-30)


### Bug Fixes

* **cua-sdk:** close data-loss, secret-leak and hang bugs in the TypeScript SDK ([#11544](https://github.com/trycua/cua/issues/11544)) ([5de17e3](https://github.com/trycua/cua/commit/5de17e30af5b58101fbd4965d3d4e96fb0e82850))

## [0.46.60](https://github.com/trycua/cua/compare/cua-spaces-v0.46.59...cua-spaces-v0.46.60) (2026-12-30)


### Bug Fixes

* **cluster:** refuse jobs no host runs, and bound pool snapshots ([#11536](https://github.com/trycua/cua/issues/11536)) ([b0c7b53](https://github.com/trycua/cua/commit/b0c7b53e8bfaf08cf042149e01dd5a5292aae194))
* **compat,daemon:** bound what guests make the gateway hold, retry the last volume save, check a home's pinned runs ([#11531](https://github.com/trycua/cua/issues/11531)) ([295bb24](https://github.com/trycua/cua/commit/295bb24c1127b3c722b18c9349e510b84929ff72))
* **cua-agents:** keep waiting through a lost connection and skip an endless event line ([#11513](https://github.com/trycua/cua/issues/11513)) ([f44b801](https://github.com/trycua/cua/commit/f44b8018bf44b5181db05f505ed18b5b31ef5022))
* **cua-byoc:** keep sandboxes out of the share edge's open firewall and stop sweeping live edges ([#11512](https://github.com/trycua/cua/issues/11512)) ([b80605e](https://github.com/trycua/cua/commit/b80605e19146a9ef0540ef124e0354a138a4e7c2))
* **cua-disk:** keep build outputs that VMs are backed by ([#11518](https://github.com/trycua/cua/issues/11518)) ([6f967f3](https://github.com/trycua/cua/commit/6f967f3c305a58f23cd92d27ed85cbd8aaae07b1))
* **cua-host:** keep a stopped direct host stopped after a login or update ([#11542](https://github.com/trycua/cua/issues/11542)) ([9cde840](https://github.com/trycua/cua/commit/9cde840c579a489cfa9eb1702b6681d8518cff0c))
* **cua-icon-cache,cua-media-client:** keep names a Space chooses out of long-lived memory ([#11525](https://github.com/trycua/cua/issues/11525)) ([3edd3a6](https://github.com/trycua/cua/commit/3edd3a612ab62789ee517095c1439186a89649fd))
* **cua-spaces-ext:** keep the work of an agent run that died before its save ([#11526](https://github.com/trycua/cua/issues/11526)) ([6022def](https://github.com/trycua/cua/commit/6022defd516e709bc35903a6855d84aafaa1cf7a))
* **cua-spaces:** keep an existing Space when a create reuses its name, and fail unshare when shares can't be read ([#11533](https://github.com/trycua/cua/issues/11533)) ([0b57d15](https://github.com/trycua/cua/commit/0b57d150dfbdffdafe0d900352f411771264dfaf))
* **cua-spaces:** send only picked files with Teleport and keep damaged settings ([#11543](https://github.com/trycua/cua/issues/11543)) ([385b6bb](https://github.com/trycua/cua/commit/385b6bb25a28e8e77c50e680a332ae0aa1a4452c))
* **cua-vmm:** fail closed on guest secrets, keep VM state private, bound hostile images ([#11511](https://github.com/trycua/cua/issues/11511)) ([b9cd4f2](https://github.com/trycua/cua/commit/b9cd4f2cfb0c685539069b2240e7c31b5df3b48c))
* **cua:** bound what remotes make snapshot copies, the repo cache and the viewer do ([#11519](https://github.com/trycua/cua/issues/11519)) ([b31ec5f](https://github.com/trycua/cua/commit/b31ec5f4ad2a80578c7ef162ee186f3213d1f4c4))
* **cua:** keep sandbox tokens, exec words and guest output within bounds ([#11524](https://github.com/trycua/cua/issues/11524)) ([e59ecd7](https://github.com/trycua/cua/commit/e59ecd793f102a7f6ef805eab6cb2340ef542f31))
* **spaces-macos:** bundle cua 0.36.28 in Cua Spaces ([#11514](https://github.com/trycua/cua/issues/11514)) ([1e7c381](https://github.com/trycua/cua/commit/1e7c38159abf664c509e32a689b718cbbc4fc3e9))
* **spacesd-html5:** stop endless conflict copies and bound browser audio ([#11506](https://github.com/trycua/cua/issues/11506)) ([dcb9319](https://github.com/trycua/cua/commit/dcb931950cd49719300d866f56757e08feff43f7))
* **teleport:** erase wiped localStorage from disk and keep private data home ([#11507](https://github.com/trycua/cua/issues/11507)) ([12a0d2e](https://github.com/trycua/cua/commit/12a0d2e6ec8b2e0c4eb4d722f35ec01aa2ed1251))

## [0.46.59](https://github.com/trycua/cua/compare/cua-spaces-v0.46.58...cua-spaces-v0.46.59) (2026-12-30)


### Bug Fixes

* **cua-spaces,cua-snapshot-sync:** bound what an editor's checkpoint copy can reach ([#11500](https://github.com/trycua/cua/issues/11500)) ([7d22f54](https://github.com/trycua/cua/commit/7d22f547dcb52c4f7714adc596711d61aa0d1a1e))
* **cua-volume:** keep conflict copies of long names and answer large conditional writes ([#11502](https://github.com/trycua/cua/issues/11502)) ([1cdffa4](https://github.com/trycua/cua/commit/1cdffa4289dd435862fb2695bbe97c9370610810))
* **host,daemon:** keep account tokens to their own relay, fit any error in a status ([#11505](https://github.com/trycua/cua/issues/11505)) ([8236758](https://github.com/trycua/cua/commit/8236758d1fee8b751accc135b8bf1c5439fcdd23))
* **keyvault:** keep sign-in requests to signing in ([#11499](https://github.com/trycua/cua/issues/11499)) ([db7af78](https://github.com/trycua/cua/commit/db7af783da163aa91c4e06e209c63d80bbd3ec0a))

## [0.46.58](https://github.com/trycua/cua/compare/cua-spaces-v0.46.57...cua-spaces-v0.46.58) (2026-12-30)


### Bug Fixes

* **cua-auth:** keep deleted keys deleted, sessions alive on a 401 and local tokens local ([#11496](https://github.com/trycua/cua/issues/11496)) ([b7c44cd](https://github.com/trycua/cua/commit/b7c44cd4c5ca4c37797c811396bcff1de72e7d01))
* **cua-spaces:** leave no host Space running unrecorded or undeletable ([#11495](https://github.com/trycua/cua/issues/11495)) ([2df6911](https://github.com/trycua/cua/commit/2df69119daa65a460bb7811beadd6b355bfc8ccc))
* **spacesd-client:** bound gRPC-Web frames, keep TLS for any scheme spelling, hide secrets ([#11497](https://github.com/trycua/cua/issues/11497)) ([07e45da](https://github.com/trycua/cua/commit/07e45dac86c505b527e1f1be42723c3666a96f2e))

## [0.46.57](https://github.com/trycua/cua/compare/cua-spaces-v0.46.56...cua-spaces-v0.46.57) (2026-12-30)


### Bug Fixes

* **deps:** bump minimatch to 11.0.25 and postcss-selector-parser to 7.1.8 ([#11486](https://github.com/trycua/cua/issues/11486)) ([8927c95](https://github.com/trycua/cua/commit/8927c95bdcfd5785a47435b7c8f526490da6a3d0))
* **spaces-macos:** bundle cua 0.36.27 in Cua Spaces ([#11482](https://github.com/trycua/cua/issues/11482)) ([78effb6](https://github.com/trycua/cua/commit/78effb68b967e47c418bbbce840795e81ff6e5d5))

## [0.46.56](https://github.com/trycua/cua/compare/cua-spaces-v0.46.55...cua-spaces-v0.46.56) (2026-12-30)


### Bug Fixes

* **cua-spaces-app-core:** keep names and hosts out of reports and respect cancelled steps ([#11463](https://github.com/trycua/cua/issues/11463)) ([4269da8](https://github.com/trycua/cua/commit/4269da829f7f055f4ad1dc428ab6dee8232e4799))
* **cua-spaces:** tell the page every change, keep unseen messages unread ([#11469](https://github.com/trycua/cua/issues/11469)) ([097d5c9](https://github.com/trycua/cua/commit/097d5c91401b571c80dfc6b5624b204ad235d089))
* **cua-vmm:** keep a Space's network settings, pending forks and tree address ([#11461](https://github.com/trycua/cua/issues/11461)) ([dbb7ba2](https://github.com/trycua/cua/commit/dbb7ba28b065361fc632233f033b5603dd0210d9))

## [0.46.55](https://github.com/trycua/cua/compare/cua-spaces-v0.46.54...cua-spaces-v0.46.55) (2026-12-30)


### Bug Fixes

* **cua-byoc:** keep live hosts on a failed sweep read, serve the AWS share edge's real name ([#11458](https://github.com/trycua/cua/issues/11458)) ([65f0f11](https://github.com/trycua/cua/commit/65f0f115d3c17d72f5d07c9e95c1586d5438479f))
* **cua-host,cua-cli,cua-sdk:** keep relay tokens on their relay and settings from being lost ([#11442](https://github.com/trycua/cua/issues/11442)) ([d5efda7](https://github.com/trycua/cua/commit/d5efda7a2b561990c9fbc9d4325d6e0f89934708))
* **media:** keep audio in sync, slow keyframes and the last encoder ([#11456](https://github.com/trycua/cua/issues/11456)) ([9712216](https://github.com/trycua/cua/commit/9712216cfb86d3b8fbb788cf3b09b091eda2b516))
* **spaces-macos:** bundle cua 0.36.25 in Cua Spaces ([#11457](https://github.com/trycua/cua/issues/11457)) ([b7fed24](https://github.com/trycua/cua/commit/b7fed24832d8da499b17cc15a359251498ac9e61))
* **spaces:** stop duplicated appends, mixed downloads and lost shared state ([#11444](https://github.com/trycua/cua/issues/11444)) ([6acd1c2](https://github.com/trycua/cua/commit/6acd1c2f3563dbbe9d404926132eb82be3dc8235))
* **teleport:** ask before every credential export and send complete databases ([#11455](https://github.com/trycua/cua/issues/11455)) ([d7b3434](https://github.com/trycua/cua/commit/d7b3434713468806618c3951b4773a44bc38b7e3))

## [0.46.54](https://github.com/trycua/cua/compare/cua-spaces-v0.46.53...cua-spaces-v0.46.54) (2026-12-30)


### Bug Fixes

* **agents:** keep Codex config comments, refresh every skill copy, name finished tool calls ([#11436](https://github.com/trycua/cua/issues/11436)) ([7fb2097](https://github.com/trycua/cua/commit/7fb209746d6d612fcbcd1a0d0e391489ff68276e))
* **cua-image,cua-disk,cua-daemon-core:** keep image values, build containers and VM consoles intact ([#11430](https://github.com/trycua/cua/issues/11430)) ([ee40e50](https://github.com/trycua/cua/commit/ee40e50748aed59c0900646afcb7716031d9b875))
* **cua-repo-cache,cua-push,cua-logging,cua-icon-cache:** keep downloads, alerts and logs when processes overlap or state goes stale ([#11438](https://github.com/trycua/cua/issues/11438)) ([7dbeb66](https://github.com/trycua/cua/commit/7dbeb6676a321e5c6bb11dc94304d706dbc8f169))
* **cua:** recover mesh links and pool takeovers after restarts and repeated submits ([#11437](https://github.com/trycua/cua/issues/11437)) ([c8b7259](https://github.com/trycua/cua/commit/c8b72598cdc880a9cfb36c1b6a6d28bdfa817762))
* **spaces-macos:** bundle Cua Driver 0.89.0 in Cua Spaces ([#11243](https://github.com/trycua/cua/issues/11243)) ([0ef6e44](https://github.com/trycua/cua/commit/0ef6e44f7da7fdd233d4f2caf1605c7199cda3cb))
* **spaces:** keep viewer input, presence and media streams working ([#11433](https://github.com/trycua/cua/issues/11433)) ([433d1a6](https://github.com/trycua/cua/commit/433d1a6b75afa2bd1e9744e673d55f12f5ef2060))

## [0.46.53](https://github.com/trycua/cua/compare/cua-spaces-v0.46.52...cua-spaces-v0.46.53) (2026-12-30)


### Bug Fixes

* **cua-auth,cua-keyvault:** end the whole session on sign-out and keep a cut audit log reported ([#11421](https://github.com/trycua/cua/issues/11421)) ([eaf07e9](https://github.com/trycua/cua/commit/eaf07e903d95f98e095f146641f185d91b7ce82e))
* **cua-volume:** keep names, order and access straight in mounts, sync and replicas ([#11424](https://github.com/trycua/cua/issues/11424)) ([e55257b](https://github.com/trycua/cua/commit/e55257b739e835126484c93089a58e3d7decfbeb))
* **spaces-macos:** bundle cua 0.36.23 in Cua Spaces ([#11426](https://github.com/trycua/cua/issues/11426)) ([ce60781](https://github.com/trycua/cua/commit/ce60781260ba4df538f9619a7275a1ba8493af7e))

## [0.46.52](https://github.com/trycua/cua/compare/cua-spaces-v0.46.51...cua-spaces-v0.46.52) (2026-12-30)


### Bug Fixes

* **cua:** keep media streams going through rate changes, losses and bad packets ([#11422](https://github.com/trycua/cua/issues/11422)) ([8465444](https://github.com/trycua/cua/commit/84654444deb2792c12fb804f4586c8edc305119b))
* **teleport:** only let a bundle write its own app's session files ([#11418](https://github.com/trycua/cua/issues/11418)) ([a91c8e4](https://github.com/trycua/cua/commit/a91c8e41929af303ab6006a82df51f70a5f3ea31))

## [0.46.51](https://github.com/trycua/cua/compare/cua-spaces-v0.46.50...cua-spaces-v0.46.51) (2026-12-30)


### Bug Fixes

* **cua-sdk:** keep teleport consent, transcripts and previews with what they belong to ([#11405](https://github.com/trycua/cua/issues/11405)) ([a8e9029](https://github.com/trycua/cua/commit/a8e9029ffdf9214ce6210b82457f097ddc6164f0))
* **cua-snapshot-sync:** never ask a cloud metadata service for snapshot files ([#11413](https://github.com/trycua/cua/issues/11413)) ([bd0b64e](https://github.com/trycua/cua/commit/bd0b64ee9e34ccdf97f194d6c51a323d53655320))
* **cua-vmm,cua-byoc:** block every cloud's metadata endpoints from one list ([#11414](https://github.com/trycua/cua/issues/11414)) ([f3d32d8](https://github.com/trycua/cua/commit/f3d32d8f9114e356d5411b2e64bdcb3cad8774c3))

## [0.46.50](https://github.com/trycua/cua/compare/cua-spaces-v0.46.49...cua-spaces-v0.46.50) (2026-12-30)


### Bug Fixes

* **cua-python:** stop `import cua` downloading the CLI, and close CLI and SDK error gaps ([#11403](https://github.com/trycua/cua/issues/11403)) ([6de6d18](https://github.com/trycua/cua/commit/6de6d186c57cb49d90ed5ab139db5259b2916c12))
* **netgw,vz,bench:** block more metadata endpoints, keep VM identities and make the bench tools safe to run ([#11408](https://github.com/trycua/cua/issues/11408)) ([9ac7ad9](https://github.com/trycua/cua/commit/9ac7ad9dcd2b87e3ed0351e77e55fbead967023e))
* **spaces-macos:** bundle cua 0.36.22 in Cua Spaces ([#11410](https://github.com/trycua/cua/issues/11410)) ([29ec108](https://github.com/trycua/cua/commit/29ec1086c480faa2c56ad57d3b34c3749d579f50))
* **spaces:** harden the desktop apps' processes, crash reports, launch entries and bridge arguments ([#11404](https://github.com/trycua/cua/issues/11404)) ([d5c4c91](https://github.com/trycua/cua/commit/d5c4c9107e88b7d07cb87762b6179a61a26fdb2d))

## [0.46.49](https://github.com/trycua/cua/compare/cua-spaces-v0.46.48...cua-spaces-v0.46.49) (2026-12-30)


### Bug Fixes

* **cua-daemon,cua-volume:** keep warm Spaces, sandbox names and volume access apart ([#11386](https://github.com/trycua/cua/issues/11386)) ([2b18147](https://github.com/trycua/cua/commit/2b181474c5e4bc318468a4a0e1b100f77140ce07))
* **cua:** keep stopped sandboxes, volume commits and sites apart ([#11391](https://github.com/trycua/cua/issues/11391)) ([03b632a](https://github.com/trycua/cua/commit/03b632a07dba1acac4c27b5eab370857be073945))
* **spaces:** keep push tokens out of debug output and fix seven app bugs ([#11390](https://github.com/trycua/cua/issues/11390)) ([8f97ea8](https://github.com/trycua/cua/commit/8f97ea8f805a6fcc37e5e079da38c8df2982978b))

## [0.46.48](https://github.com/trycua/cua/compare/cua-spaces-v0.46.47...cua-spaces-v0.46.48) (2026-12-30)


### Bug Fixes

* **cua-auth,cua-keyvault:** keep good sessions and every saved value ([#11383](https://github.com/trycua/cua/issues/11383)) ([a16d0bb](https://github.com/trycua/cua/commit/a16d0bba6e6a6a3ed687b715db8a3b3e1234dd87))
* **cua-sdk:** keep agent results, placement and network settings right ([#11374](https://github.com/trycua/cua/issues/11374)) ([4fca68f](https://github.com/trycua/cua/commit/4fca68f9b3a6c8693a18619f7c2e0b5d9a4607ec))
* **cua:** carry exact Keychain secrets and complete browser copies in teleport, keep device names and git references ([#11377](https://github.com/trycua/cua/issues/11377)) ([361a6ac](https://github.com/trycua/cua/commit/361a6acc72c5b1a97a742caa751099dd92213edf))
* **cua:** recover stream quality after a network change and keep web audio in step ([#11382](https://github.com/trycua/cua/issues/11382)) ([a0a3863](https://github.com/trycua/cua/commit/a0a3863eaa712766cdbd41986bb753bfd2dea110))
* **spaces-macos:** bundle cua 0.36.21 in Cua Spaces ([#11385](https://github.com/trycua/cua/issues/11385)) ([8fa3b12](https://github.com/trycua/cua/commit/8fa3b1286cd9711b095a48529753dc7d5c66e5f9))
* **spaces:** bound batch, submit and tool-list requests, and stop hiding threads and Volume errors ([#11378](https://github.com/trycua/cua/issues/11378)) ([4d1b360](https://github.com/trycua/cua/commit/4d1b360de3b70dca0f005f0a88e12163df21195f))
* **spaces:** stop trusting what a guest says, and never lose a failure ([#11369](https://github.com/trycua/cua/issues/11369)) ([422da54](https://github.com/trycua/cua/commit/422da5467d8f3035aa4b1138bfc7d924d1914c3f))

## [0.46.47](https://github.com/trycua/cua/compare/cua-spaces-v0.46.46...cua-spaces-v0.46.47) (2026-12-30)


### Bug Fixes

* **cua-sdk,cua-cli:** hide secrets in printed TypeScript records and exit 128 + n on any signal ([#11372](https://github.com/trycua/cua/issues/11372)) ([deb32cc](https://github.com/trycua/cua/commit/deb32ccc2873188920f8606d644b8f5208b7c048))
* **sdk:** close secret leaks and edge-case failures in the language bindings ([#11366](https://github.com/trycua/cua/issues/11366)) ([0105046](https://github.com/trycua/cua/commit/0105046b98155cc6595da50de29a3d3adddc9a91))

## [0.46.46](https://github.com/trycua/cua/compare/cua-spaces-v0.46.45...cua-spaces-v0.46.46) (2026-12-30)


### Bug Fixes

* **core-crates:** close opt-out, crash scrubbing, start-up and cache cleanup gaps ([#11359](https://github.com/trycua/cua/issues/11359)) ([6fa3ea0](https://github.com/trycua/cua/commit/6fa3ea0aff7ac02bb18a502c1372949a00689f94))
* **cua-byoc:** keep each region's shared cloud parts and never redirect sign-in tokens ([#11365](https://github.com/trycua/cua/issues/11365)) ([953627c](https://github.com/trycua/cua/commit/953627c4d52769e49346bf0f118f789f3aeab169))
* **cua-image,cua-vmm,cua-snapshot-sync:** unpack image layers whole and keep build env values out of logs ([#11362](https://github.com/trycua/cua/issues/11362)) ([bc9f140](https://github.com/trycua/cua/commit/bc9f14055594bd2ff34d1546b0cc2912de405c3c))
* **transcript:** make the Rust and Swift renderers follow the terminal and agree ([#11356](https://github.com/trycua/cua/issues/11356)) ([e94174e](https://github.com/trycua/cua/commit/e94174ef89e118bf0681e81c8e2cd23991c34863))

## [0.46.45](https://github.com/trycua/cua/compare/cua-spaces-v0.46.44...cua-spaces-v0.46.45) (2026-12-30)


### Bug Fixes

* **cua-viewer,cua-spacesd-html5:** keep long text, key releases and sound intact in the viewers ([#11352](https://github.com/trycua/cua/issues/11352)) ([6460e16](https://github.com/trycua/cua/commit/6460e164306ca424dce8e696641ebdec5d7ba82f))
* **cua:** keep deleted sign-ins out of Spaces and device sign-in alive ([#11349](https://github.com/trycua/cua/issues/11349)) ([843b5a8](https://github.com/trycua/cua/commit/843b5a846bb307d641104f9528b20893e89619a7))
* **volume, sandbox, cli:** keep secrets out of journals and job snapshots, uploads and machines intact ([#11345](https://github.com/trycua/cua/issues/11345)) ([2a22974](https://github.com/trycua/cua/commit/2a229740b53199e3d0fed5ec68204660557f4c37))

## [0.46.44](https://github.com/trycua/cua/compare/cua-spaces-v0.46.43...cua-spaces-v0.46.44) (2026-12-30)


### Bug Fixes

* **cua-spaces-web, installers:** drop late answers and install, update and remove cleanly ([#11321](https://github.com/trycua/cua/issues/11321)) ([e77de4f](https://github.com/trycua/cua/commit/e77de4f9a7c54010d9d2ed3257c2cbf34a4de5f6))
* **spaces-macos:** bundle cua 0.36.18 in Cua Spaces ([#11315](https://github.com/trycua/cua/issues/11315)) ([e8a1603](https://github.com/trycua/cua/commit/e8a16039a778f09789bb4965bd9a16c770332adf))
* **spaces-swift:** keep replaced tokens, run metadata and printed secrets safe in the Swift packages ([#11318](https://github.com/trycua/cua/issues/11318)) ([48eebb9](https://github.com/trycua/cua/commit/48eebb9771ce7eb0fd4888e5e61f0f99443ecb8e))

## [0.46.43](https://github.com/trycua/cua/compare/cua-spaces-v0.46.42...cua-spaces-v0.46.43) (2026-12-29)


### Bug Fixes

* **cua-spaces:** keep late answers and the last account out of the Spaces apps ([#11303](https://github.com/trycua/cua/issues/11303)) ([44590e2](https://github.com/trycua/cua/commit/44590e29772074cb6c3d1067b1ef4a8eaebaedfa))

## [0.46.42](https://github.com/trycua/cua/compare/cua-spaces-v0.46.41...cua-spaces-v0.46.42) (2026-12-29)


### Bug Fixes

* **cua:** close privacy, memory and file-safety gaps in six crates ([#11291](https://github.com/trycua/cua/issues/11291)) ([1fc145d](https://github.com/trycua/cua/commit/1fc145dc8ca01852d417750095f708755e5a3e28))

## [0.46.41](https://github.com/trycua/cua/compare/cua-spaces-v0.46.40...cua-spaces-v0.46.41) (2026-12-29)


### Bug Fixes

* **cua-ci, cua-spaces:** keep fork jobs under egress policy and clean up after failures ([#11296](https://github.com/trycua/cua/issues/11296)) ([13f6c81](https://github.com/trycua/cua/commit/13f6c81b486da9fde5a8df21cf055dd6aeb0ea50))
* **cua-sdk:** keep files and images in use through renames and cache cleanup ([#11289](https://github.com/trycua/cua/issues/11289)) ([76722a1](https://github.com/trycua/cua/commit/76722a111250cc8d6a34efa227a92fe1e47055b7))
* **cua:** correct child budgets, share stops and session exports ([#11284](https://github.com/trycua/cua/issues/11284)) ([b12b5d6](https://github.com/trycua/cua/commit/b12b5d6d4c593f0c137fa2ea4c4194cb2b02dd54))
* **cua:** harden sign-in, Keyvault prompts, and share sockets ([#11285](https://github.com/trycua/cua/issues/11285)) ([83778b5](https://github.com/trycua/cua/commit/83778b5f74ee751d967bc23be49b241171593ba4))
* **cua:** keep cloud tokens, config secrets and agent words apart ([#11290](https://github.com/trycua/cua/issues/11290)) ([c282d55](https://github.com/trycua/cua/commit/c282d5506560e80039685a7e95b82de9fd7a83c8))
* **cua:** report cut tunnels as cut, keep tickets out of logs, finish long downloads ([#11288](https://github.com/trycua/cua/issues/11288)) ([65ae03e](https://github.com/trycua/cua/commit/65ae03e670cd5a4edb1a887497fc30181c2e136c))
* **deps:** bump tar override to 8.2.3 ([#11297](https://github.com/trycua/cua/issues/11297)) ([1ed4fea](https://github.com/trycua/cua/commit/1ed4feaa668f605459817478abd890758bc98ce1))
* **spaces-macos:** bundle cua 0.36.17 in Cua Spaces ([#11292](https://github.com/trycua/cua/issues/11292)) ([7a7f1df](https://github.com/trycua/cua/commit/7a7f1df0eebc6481377b061ddaf469b9806a0c3f))

## [0.46.40](https://github.com/trycua/cua/compare/cua-spaces-v0.46.39...cua-spaces-v0.46.40) (2026-12-29)


### Bug Fixes

* **cua-sdk,cua-sandbox-core,cua-host:** redact secrets in Debug, close checkpoint races, and bound the permission check ([#11280](https://github.com/trycua/cua/issues/11280)) ([c4e2f99](https://github.com/trycua/cua/commit/c4e2f996d231abd911e2a92dcd5612eb11f34f47))

## [0.46.39](https://github.com/trycua/cua/compare/cua-spaces-v0.46.38...cua-spaces-v0.46.39) (2026-12-29)


### Bug Fixes

* **cua-cli, cua-spaces-cli:** keep recordings private, terminals safe and reads bounded ([#11010](https://github.com/trycua/cua/issues/11010)) ([a69d405](https://github.com/trycua/cua/commit/a69d405e1f015a571f585594dd7abb0944c04f5a))
* **cua-spaces:** keep cancelled updates open, late reads out and phone keys whole ([#11271](https://github.com/trycua/cua/issues/11271)) ([a484811](https://github.com/trycua/cua/commit/a4848114342fb52085f43221fec97842733d6b49))

## [0.46.38](https://github.com/trycua/cua/compare/cua-spaces-v0.46.37...cua-spaces-v0.46.38) (2026-12-29)


### Bug Fixes

* **spaces-macos:** bundle cua 0.36.15 in Cua Spaces ([#11267](https://github.com/trycua/cua/issues/11267)) ([14d4abe](https://github.com/trycua/cua/commit/14d4abeed3cfafbef7f095139f300cf3038e54b0))

## [0.46.37](https://github.com/trycua/cua/compare/cua-spaces-v0.46.36...cua-spaces-v0.46.37) (2026-12-29)


### Bug Fixes

* **cua-spaces:** recover failed updates, stale window state and late reads ([#11257](https://github.com/trycua/cua/issues/11257)) ([7579325](https://github.com/trycua/cua/commit/7579325a77ee5857fd26d123cfdb2d9e5b35cc30))

## [0.46.36](https://github.com/trycua/cua/compare/cua-spaces-v0.46.35...cua-spaces-v0.46.36) (2026-12-29)


### Bug Fixes

* **cua:** keep the user's images in cleanup and replace damaged cached layers ([#11252](https://github.com/trycua/cua/issues/11252)) ([53691d1](https://github.com/trycua/cua/commit/53691d1f56114e22096be99682591dd854b20730))

## [0.46.35](https://github.com/trycua/cua/compare/cua-spaces-v0.46.34...cua-spaces-v0.46.35) (2026-12-29)


### Bug Fixes

* **cua-cluster, cua-spaces-app-core:** keep job results, GPU requests, limits and approvals correct ([#11216](https://github.com/trycua/cua/issues/11216)) ([640057b](https://github.com/trycua/cua/commit/640057be6f44440a3e8027813a797f3acff74713))

## [0.46.34](https://github.com/trycua/cua/compare/cua-spaces-v0.46.33...cua-spaces-v0.46.34) (2026-12-29)


### Bug Fixes

* **cua-keyvault, cua-teleport, cua-daemon:** ask about what is really used, and say what is left running ([#11209](https://github.com/trycua/cua/issues/11209)) ([2b2ca0c](https://github.com/trycua/cua/commit/2b2ca0ce9b6e8b5f53c33e3590b214fce2770de8))
* **cua-viewer,cua-spacesd-html5:** keep stopped, oversized and cross-port transfers in bounds ([#11221](https://github.com/trycua/cua/issues/11221)) ([5d71d74](https://github.com/trycua/cua/commit/5d71d749bd63654596da0a913cc4debb1a9538a1))
* **cua:** keep compat gateway keys, files and volumes apart and media streams recoverable ([#11222](https://github.com/trycua/cua/issues/11222)) ([20a2089](https://github.com/trycua/cua/commit/20a208907f7554f67706fb5659863f7ac1c32016))
* **cua:** keep Keyvault history readable, shred leftovers and carry browser data exactly ([#11212](https://github.com/trycua/cua/issues/11212)) ([f5bca91](https://github.com/trycua/cua/commit/f5bca911f02a7846f2afe103dddb57ea948f5949))
* **cua:** keep Space limits, pools and cleanup correct when a read fails or state changes ([#11213](https://github.com/trycua/cua/issues/11213)) ([01c40fb](https://github.com/trycua/cua/commit/01c40fb47f550eae4bd6335e425cc7aa7ac52415))
* **cua:** report cut job results, keep unshares and damaged records safe ([#11232](https://github.com/trycua/cua/issues/11232)) ([02eeffb](https://github.com/trycua/cua/commit/02eeffbc6995395e61987720c8e89468350e6ff1))
* **spaces-macos:** bundle cua 0.36.13 in Cua Spaces ([#11235](https://github.com/trycua/cua/issues/11235)) ([401579c](https://github.com/trycua/cua/commit/401579c5b62acd9e12a6cd0b64fc04d8990e3edc))

## [0.46.33](https://github.com/trycua/cua/compare/cua-spaces-v0.46.32...cua-spaces-v0.46.33) (2026-12-29)


### Bug Fixes

* **agents,push:** keep secrets out of run logs and refuse malformed push tokens ([#11207](https://github.com/trycua/cua/issues/11207)) ([66eeb3d](https://github.com/trycua/cua/commit/66eeb3d6b0d39530d1c5afef7e6b2f07941c5219))
* **cua-bench-rl, cua-s1, cua-vmm:** keep episodes, form fields and warm-start templates apart ([#11185](https://github.com/trycua/cua/issues/11185)) ([dadf422](https://github.com/trycua/cua/commit/dadf422a7f39daa62c758ab93f88cf65e29cb5f8))
* **cua-spaces-ext:** bind push approvals to the listed files, import only picked secrets, keep agent rights ([#11201](https://github.com/trycua/cua/issues/11201)) ([b9f1b5d](https://github.com/trycua/cua/commit/b9f1b5d0eabec608ebe1dc747ce1de0d6d6842e5))
* **cua-spaces:** keep every network block when an agent changes a Space, and judge exits by address ([#11191](https://github.com/trycua/cua/issues/11191)) ([1ea18e1](https://github.com/trycua/cua/commit/1ea18e188c40711c899c9ae9deacfeff6a25f6a3))
* **cua:** harden snapshot copies, cloud host guards and pool handoff ([#11193](https://github.com/trycua/cua/issues/11193)) ([7edccc9](https://github.com/trycua/cua/commit/7edccc95d26978ac16a8e623f29eaf0b861f2fe3))
* **cua:** keep guest network rules, bulk lanes, mirrors and thread logs correct across changes and crashes ([#11194](https://github.com/trycua/cua/issues/11194)) ([25e055e](https://github.com/trycua/cua/commit/25e055e915e0803850a02f196d927260e415d278))
* **cua:** never lose or misreport machines in your own cloud ([#11206](https://github.com/trycua/cua/issues/11206)) ([c21c89b](https://github.com/trycua/cua/commit/c21c89b4543ba396c89c11c689eb16061d88eaa2))
* harden the viewers and agent setup against bad peers and configs ([#11203](https://github.com/trycua/cua/issues/11203)) ([0ca335e](https://github.com/trycua/cua/commit/0ca335ebe7fb28c85fc9b6d1f72c74be404dc219))
* **spaces-macos:** stop crashes, lost streams and hidden failures in the Mac app and Swift SDK ([#11192](https://github.com/trycua/cua/issues/11192)) ([a35a24c](https://github.com/trycua/cua/commit/a35a24c14f8665214987608dcd8c7ff9e28d1f9c))
* **volume, cli, spacesd:** keep files, output and the access log whole when something fails ([#11183](https://github.com/trycua/cua/issues/11183)) ([24bdae3](https://github.com/trycua/cua/commit/24bdae381197a146e6e3c655aecd24c2c8e5d82a))

## [0.46.32](https://github.com/trycua/cua/compare/cua-spaces-v0.46.31...cua-spaces-v0.46.32) (2026-12-29)


### Bug Fixes

* **cua-daemon:** end deleted Space state and enforce provider network rules ([#11172](https://github.com/trycua/cua/issues/11172)) ([b4d85bc](https://github.com/trycua/cua/commit/b4d85bcf2c5ac6435def69f0b1a7e4971d96d431))
* **cua-spaces:** unblock stuck phone messages and clear a signed-out account's Spaces ([#11184](https://github.com/trycua/cua/issues/11184)) ([99a0530](https://github.com/trycua/cua/commit/99a05306884b9531ce78fab266c30e0ae47e8939))
* **cua:** keep keys, pools, sessions and durable Spaces across races and re-creation ([#11169](https://github.com/trycua/cua/issues/11169)) ([e03ec82](https://github.com/trycua/cua/commit/e03ec821de14be9a1ac21df1626a5461a43f5aa4))
* **cua:** one site grouping for teleport and Keyvault, check chaos kill targets ([#11165](https://github.com/trycua/cua/issues/11165)) ([7b89c02](https://github.com/trycua/cua/commit/7b89c02ee27ad504a0da2facd6a2632bfbeec01d))
* **spaces-macos:** bundle cua 0.36.11 in Cua Spaces ([#11170](https://github.com/trycua/cua/issues/11170)) ([f4bc167](https://github.com/trycua/cua/commit/f4bc167f854a5a71a4523005e6247be4dcc95ea2))

## [0.46.31](https://github.com/trycua/cua/compare/cua-spaces-v0.46.30...cua-spaces-v0.46.31) (2026-12-29)


### Bug Fixes

* **spaces:** release the notch keyboard, drop pictures of deleted Spaces, keep risky-action answers whole ([#11160](https://github.com/trycua/cua/issues/11160)) ([c1565cb](https://github.com/trycua/cua/commit/c1565cb3e139e635ccf41896e77e233bd0578c79))

## [0.46.30](https://github.com/trycua/cua/compare/cua-spaces-v0.46.29...cua-spaces-v0.46.30) (2026-12-29)


### Bug Fixes

* **cua-daemon-core:** leave no port open, share live or permission behind for a deleted Space ([#11157](https://github.com/trycua/cua/issues/11157)) ([32ed318](https://github.com/trycua/cua/commit/32ed3180888bcb21bcf68b1e6af72f38503e9a5d))

## [0.46.29](https://github.com/trycua/cua/compare/cua-spaces-v0.46.28...cua-spaces-v0.46.29) (2026-12-29)


### Bug Fixes

* **cua-daemon,cua-teleport:** confine child Space images and budgets, keep private browser data out ([#11113](https://github.com/trycua/cua/issues/11113)) ([c904222](https://github.com/trycua/cua/commit/c904222b809dec8944e866646728cc3233b49dff))
* **cua-mesh,cua-viewer,cua-media-transport:** bound what peers can make a node hold, send and retry ([#11086](https://github.com/trycua/cua/issues/11086)) ([7f91b5c](https://github.com/trycua/cua/commit/7f91b5c32d94942f27c2d77187b55bbe5f8c3fbd))
* **cua-sdk:** stop workspace data loss and harden the TypeScript and Swift SDKs ([#11112](https://github.com/trycua/cua/issues/11112)) ([2e3ebd4](https://github.com/trycua/cua/commit/2e3ebd41264de23d70ff566a0cb3dde9517be710))
* **cua-spaces,cua-spaces-ext,cua-spaces-cli:** keep prompts, pauses, builds and deliveries to what was asked ([#11141](https://github.com/trycua/cua/issues/11141)) ([c585340](https://github.com/trycua/cua/commit/c5853404b14aa01dec6829f61458e1cc4636f7c1))
* **cua-spaces:** keep one account's data off the next one's screen and never lose what was typed ([#11147](https://github.com/trycua/cua/issues/11147)) ([0c2a03c](https://github.com/trycua/cua/commit/0c2a03cfcc73a1b910d426d95fafb4232664a44a))
* **cua:** harden keyvault, auth, host setup and repo cache recovery ([#11111](https://github.com/trycua/cua/issues/11111)) ([9f08d55](https://github.com/trycua/cua/commit/9f08d55e488483454d24c6b3ee0ceca96196b039))
* **cua:** harden site grouping, usage unlinking, cloud links and chaos tooling ([#11115](https://github.com/trycua/cua/issues/11115)) ([b6b5bb0](https://github.com/trycua/cua/commit/b6b5bb0b9f2ddf39677c0c7c99b7de4accf3eb78))
* **cua:** keep process input, audio tracks and cloud host installs reliable ([#11075](https://github.com/trycua/cua/issues/11075)) ([18b1918](https://github.com/trycua/cua/commit/18b1918071e5a1218581783f93d4bdc375c55f34))
* **spaces-macos:** bundle cua 0.36.10 in Cua Spaces ([#11146](https://github.com/trycua/cua/issues/11146)) ([1a8bfd9](https://github.com/trycua/cua/commit/1a8bfd934ae653a8ba2452529196e73713cc38e6))
* **spaces:** harden sign-out, updates, Keyvault and Teleport in the desktop apps ([#11116](https://github.com/trycua/cua/issues/11116)) ([7809648](https://github.com/trycua/cua/commit/7809648f75f646c90624049638b1456c551b0173))

## [0.46.28](https://github.com/trycua/cua/compare/cua-spaces-v0.46.27...cua-spaces-v0.46.28) (2026-12-29)


### Bug Fixes

* **cua-daemon-core,cua-teleport-bundle,cua-crash:** stop leaks, lost Spaces and dead logins ([#11091](https://github.com/trycua/cua/issues/11091)) ([d82574c](https://github.com/trycua/cua/commit/d82574c735aa1897caebc0df123170aac5b97f82))
* **cua-spaces,cua-compat:** carry delivery choices to the Space, keep tool calls off one giant stack frame, number input once ([#11104](https://github.com/trycua/cua/issues/11104)) ([6b1e35c](https://github.com/trycua/cua/commit/6b1e35cdcf943ac671e0cec41fa0f55e0a8b4f8a))
* **cua:** keep live VM state, tree addresses and port connections safe ([#11114](https://github.com/trycua/cua/issues/11114)) ([c5d8b57](https://github.com/trycua/cua/commit/c5d8b573b911fb21a913e3f1771218cf50df7378))
* keep cluster hosts, volumes and local forwards safe and usable ([#11106](https://github.com/trycua/cua/issues/11106)) ([94d927a](https://github.com/trycua/cua/commit/94d927ad7daf6049abc9a35f45d9e2adf6ffc113))
* **spaces-macos:** bundle Cua Driver 0.88.0 in Cua Spaces ([#11105](https://github.com/trycua/cua/issues/11105)) ([de49a6d](https://github.com/trycua/cua/commit/de49a6d1a4c16c3226dad968421b91a5937ea9da))

## [0.46.27](https://github.com/trycua/cua/compare/cua-spaces-v0.46.26...cua-spaces-v0.46.27) (2026-12-29)


### Bug Fixes

* **agents:** keep every message to an agent run and serve files with odd dates ([#11083](https://github.com/trycua/cua/issues/11083)) ([12455dd](https://github.com/trycua/cua/commit/12455dd2d4b153038f6c23d696b3ee37e8701d8a))
* **cua-cli:** build command futures on the heap, not in the dispatcher's stack frame ([#11073](https://github.com/trycua/cua/issues/11073)) ([b181fad](https://github.com/trycua/cua/commit/b181fade9eac52b3645035dc56529c1f9275f0b2))
* **cua-spaces:** keep sharing, alerts and lists true when answers are late or fail ([#11098](https://github.com/trycua/cua/issues/11098)) ([379e66e](https://github.com/trycua/cua/commit/379e66e9325c46714417a4ccfc121d9cb1e86ff7))
* **cua:** harden CI runner pools, PCM audio bounds and provider credential storage ([#11072](https://github.com/trycua/cua/issues/11072)) ([98cdc26](https://github.com/trycua/cua/commit/98cdc2657eeebfa68ce629abb0772ff5b839b137))

## [0.46.26](https://github.com/trycua/cua/compare/cua-spaces-v0.46.25...cua-spaces-v0.46.26) (2026-12-29)


### Bug Fixes

* **agents:** harden agent runs, setup, chat listing and push delivery ([#11050](https://github.com/trycua/cua/issues/11050)) ([4052f3a](https://github.com/trycua/cua/commit/4052f3a73a397e81c07b0f36aadf261be2b5e053))
* **cua-auth:** never follow redirects with account credentials ([#11062](https://github.com/trycua/cua/issues/11062)) ([f08f238](https://github.com/trycua/cua/commit/f08f23848fb72b2678cb5c960520feb485fec4e6))
* **cua-cli,cua-compat:** stop two tests that failed now and then on busy Linux runners ([#11060](https://github.com/trycua/cua/issues/11060)) ([f5c2f55](https://github.com/trycua/cua/commit/f5c2f559919075d0648fd3fb87a5bcfc1a0dacfc))
* **cua-cli:** keep sandbox commands off one giant stack frame, end port test race ([#11063](https://github.com/trycua/cua/issues/11063)) ([361aa2d](https://github.com/trycua/cua/commit/361aa2d6e7a43999f20ee627469ed4995fe02fd8))
* **cua-keyvault,cua-auth:** keep saved files, device keys, sign-outs and long lists intact ([#11043](https://github.com/trycua/cua/issues/11043)) ([6075152](https://github.com/trycua/cua/commit/607515289b7374cc432fab2a3d692288521ffc49))
* **cua-mesh,cua-share,cua-daemon-core:** end stale shares and access, bound what peers and agents can hold ([#11048](https://github.com/trycua/cua/issues/11048)) ([aa4c7b7](https://github.com/trycua/cua/commit/aa4c7b737b7b4efc3bbd795c0de0b17c14b161c1))
* **cua-spaces,cua-keyvault:** refuse endless Space lifetimes and carry teleport choices through the Keyvault ([#11061](https://github.com/trycua/cua/issues/11061)) ([fcc0e38](https://github.com/trycua/cua/commit/fcc0e38545cc6d88423272b5cff2c06cbc76227d))
* **cua-spacesd-server,cua-spaces:** free ended teleport uploads at once and never hold up the Space list for team names ([#11045](https://github.com/trycua/cua/issues/11045)) ([33b721e](https://github.com/trycua/cua/commit/33b721e14291e00ce4483a14787371b797219205))
* **cua-spacesd:** keep shared files, held input and doctor cleanup safe ([#11065](https://github.com/trycua/cua/issues/11065)) ([42eea96](https://github.com/trycua/cua/commit/42eea96cfaa08e95b9cfe5dec32c65cbb6685e36))
* **cua-spaces:** enforce agent permissions and keep telemetry on exit ([#11057](https://github.com/trycua/cua/issues/11057)) ([34b6968](https://github.com/trycua/cua/commit/34b6968264c9d7a5e9a55038c00df715b2ec2cf7))
* **cua-vmm,cua-repo-cache,cua-host:** bound waits, disk use and logs, and escape ids ([#11058](https://github.com/trycua/cua/issues/11058)) ([aa9e875](https://github.com/trycua/cua/commit/aa9e87532932554811ed23771bfc57f492fbbb7b))
* **cua:** harden sandbox lifetimes, state files, addresses and teleport ([#11051](https://github.com/trycua/cua/issues/11051)) ([8483b03](https://github.com/trycua/cua/commit/8483b03543a3876582c8cd99245074aaee6b9643))
* **cua:** harden the media transport, client and viewer ([#11052](https://github.com/trycua/cua/issues/11052)) ([50d62c5](https://github.com/trycua/cua/commit/50d62c58721c9770e29e1be6f5b90f9d020380ea))
* **cua:** keep hosts, sessions and process input working through faults ([#11054](https://github.com/trycua/cua/issues/11054)) ([b5abefc](https://github.com/trycua/cua/commit/b5abefcd63f6aa983cff60a6c6076fd132ea4dc2))
* harden cua-spaces-cli and cua-logging against data loss, leaks and hangs ([#11066](https://github.com/trycua/cua/issues/11066)) ([b0e8c82](https://github.com/trycua/cua/commit/b0e8c829f0fdb2b0535cbbe7db516024cbf8a620))
* harden cua-volume, cua-teleport and cua-byoc against data loss, leaks and orphans ([#11049](https://github.com/trycua/cua/issues/11049)) ([2f8b6a2](https://github.com/trycua/cua/commit/2f8b6a2dbfaa141a941a51bdff6ee31629f6a4c7))
* **transcript:** make the Rust and Swift renderers follow the terminal in five cases ([#11044](https://github.com/trycua/cua/issues/11044)) ([58d79cd](https://github.com/trycua/cua/commit/58d79cde49e2363694ddcbc084b55c662ebb3c45))

## [0.46.25](https://github.com/trycua/cua/compare/cua-spaces-v0.46.24...cua-spaces-v0.46.25) (2026-12-29)


### Bug Fixes

* **cua-compat,cua-connections:** keep keys apart and state whole in the E2B, Daytona and Modal gateway ([#11026](https://github.com/trycua/cua/issues/11026)) ([af1a749](https://github.com/trycua/cua/commit/af1a74954d48daa8b1295b2e12b677513e487292))
* **cua-host,cua-telemetry,cua-crash,cua-icon-cache:** keep credentials, opt-outs and other processes safe ([#11018](https://github.com/trycua/cua/issues/11018)) ([0b9adbe](https://github.com/trycua/cua/commit/0b9adbe7ff60059c3b9aee42b748f226cecebe14))
* **cua-netgw:** bound what a guest can use, apply changes to open connections and end cleanly ([#11037](https://github.com/trycua/cua/issues/11037)) ([9bc038f](https://github.com/trycua/cua/commit/9bc038fb075312c06761fde029e3e3a64635c5e4))
* **cua-spaces-macos,spaces-sdk-swift:** keep accounts, streams, teleports and subprocesses from acting on stale state ([#11019](https://github.com/trycua/cua/issues/11019)) ([820f69c](https://github.com/trycua/cua/commit/820f69c530dc33179e0a25c87d3e812c2d99deb2))
* harden the microVM init, transcript renderer and spacesd doctor ([#11025](https://github.com/trycua/cua/issues/11025)) ([87e6cbc](https://github.com/trycua/cua/commit/87e6cbc5bcbc9409e2e623dca223a4473426facf))

## [0.46.24](https://github.com/trycua/cua/compare/cua-spaces-v0.46.23...cua-spaces-v0.46.24) (2026-12-28)


### Bug Fixes

* **agents:** harden agent setup, chat history and agent runs ([#11008](https://github.com/trycua/cua/issues/11008)) ([1ab9dbb](https://github.com/trycua/cua/commit/1ab9dbbcf0f0396c48a8c84b23c4a5a517c12cfd))
* **cluster:** keep cancels, results and credentials safe in the job runner and pool coordinator ([#11007](https://github.com/trycua/cua/issues/11007)) ([988e5e5](https://github.com/trycua/cua/commit/988e5e5a06ce49791551cc1656c3b5b646f23631))
* **cua-auth:** keep tokens and machine keys safe from hostile answers and races ([#10985](https://github.com/trycua/cua/issues/10985)) ([88d9fa2](https://github.com/trycua/cua/commit/88d9fa2e1b5b468b58e7478224184ba6bf42466b))
* **cua-daemon:** keep child budgets, VM records and local sockets safe from hostile input and races ([#11001](https://github.com/trycua/cua/issues/11001)) ([b9d8d90](https://github.com/trycua/cua/commit/b9d8d90f5ad62e67b4f8a5176c747ecf58424823))
* **cua-hotspot:** keep one connection from holding up or exhausting the peer ([#10981](https://github.com/trycua/cua/issues/10981)) ([fd85bfe](https://github.com/trycua/cua/commit/fd85bfe376ab9f6e66393785df569aa9f8f254dc))
* **cua-keyvault, cua-home:** close gaps in Keyvault consent, storage and site grouping ([#10990](https://github.com/trycua/cua/issues/10990)) ([f9a73d3](https://github.com/trycua/cua/commit/f9a73d37cdc5879171fdd1c0bf106f8fce21b672))
* **cua-mesh,cua-byoc:** harden peers, cloud share rules and stored state ([#11002](https://github.com/trycua/cua/issues/11002)) ([2167711](https://github.com/trycua/cua/commit/2167711fa85326c8598cbb360e696a45eafc25a5))
* **cua-spaces-app-core:** gate teleport confirm on site list, pin approvals and redact secrets ([#11004](https://github.com/trycua/cua/issues/11004)) ([d28ffbb](https://github.com/trycua/cua/commit/d28ffbba9f07e08e8f11c30b26b20aff3c11c187))
* **cua-spaces, cua-sdk:** bound what a Space can cost this host and keep keys out of logs and redirects ([#11009](https://github.com/trycua/cua/issues/11009)) ([d202e34](https://github.com/trycua/cua/commit/d202e34cf06ed3f19e3882e677be3bac4c57f06e))
* **cua-spaces:** bound and check what a Space or a browser profile hands us ([#10992](https://github.com/trycua/cua/issues/10992)) ([f98ce18](https://github.com/trycua/cua/commit/f98ce18a83386a8db97f551eca821c504f2b7fc5))
* **cua-spaces:** drop answers that arrive too late and wait for people ([#11011](https://github.com/trycua/cua/issues/11011)) ([01358d3](https://github.com/trycua/cua/commit/01358d3a5d3e583b98379666fd913f8f13f24c17))
* **cua-viewer:** recover from stalled servers and bound media input ([#10994](https://github.com/trycua/cua/issues/10994)) ([5292436](https://github.com/trycua/cua/commit/529243667397abaec5f178035920cc041aed98c6))
* **cua-vmm, cua-sandbox-core:** bound guest and network input, close proxies fully, keep tokens local ([#11005](https://github.com/trycua/cua/issues/11005)) ([40cd540](https://github.com/trycua/cua/commit/40cd540eb7e0c819f50c9bb862fb93f66795204b))
* **cua-volume,cua-share:** harden share lifetimes, key compare, sync and replication ([#10996](https://github.com/trycua/cua/issues/10996)) ([4b25e9d](https://github.com/trycua/cua/commit/4b25e9dc123ecf122762ffe450d678a230b3627f))
* **cua:** bound media, push and repo cache input from remote hosts ([#11012](https://github.com/trycua/cua/issues/11012)) ([b899d18](https://github.com/trycua/cua/commit/b899d1872e214a99f082274049f670adc7a3bfdc))
* **cua:** bound Space responses in cua-spacesd-client and html5 viewer ([#10998](https://github.com/trycua/cua/issues/10998)) ([d634f93](https://github.com/trycua/cua/commit/d634f93eeb4337328d45f21f89e4447bf2db051f))
* **teleport:** keep session secrets private while they are captured and sent ([#10986](https://github.com/trycua/cua/issues/10986)) ([39124b7](https://github.com/trycua/cua/commit/39124b7f792fdeede7d92398eac6152795eb24cf))

## [0.46.23](https://github.com/trycua/cua/compare/cua-spaces-v0.46.22...cua-spaces-v0.46.23) (2026-12-28)


### Bug Fixes

* **cua-keyvault:** keep power cuts from locking the vault and refuse unreadable rollback counters ([#10959](https://github.com/trycua/cua/issues/10959)) ([d1ed3cb](https://github.com/trycua/cua/commit/d1ed3cbe1c04be3c286ceb3b831f7aaa87dc32f2))
* **cua-spaces:** ask before every delete, let the user time updates and keep agents apart ([#10941](https://github.com/trycua/cua/issues/10941)) ([e1cd0ce](https://github.com/trycua/cua/commit/e1cd0ce91584baf04f56c28f3f04be8e1dc398e6))
* **cua-spacesd:** open private and team shares for people with non-ASCII names ([#10965](https://github.com/trycua/cua/issues/10965)) ([9180791](https://github.com/trycua/cua/commit/918079137b49707727cb9dd8cc19f2084c8426e0))
* **cua-spaces:** keep shell profiles and saved settings, confirm shares and cancel closed joins ([#10947](https://github.com/trycua/cua/issues/10947)) ([4130d32](https://github.com/trycua/cua/commit/4130d327ada9255a38536fa7b06a37f7125347cd))
* **cua-vmm:** identify VM processes, lock state changes and survive interrupted checkpoints ([#10942](https://github.com/trycua/cua/issues/10942)) ([c1a9985](https://github.com/trycua/cua/commit/c1a9985e2ddfd58b8b90c6bb4b3dc40c58a0b151))
* **cua-vmm:** keep VM admission sums from wrapping and check WHPX setup by code ([#10952](https://github.com/trycua/cua/issues/10952)) ([78676f6](https://github.com/trycua/cua/commit/78676f699feff0a6c8663adaa2356c4c9d61e4b4))
* **spaces-macos:** bundle cua 0.36.8 in Cua Spaces ([#10951](https://github.com/trycua/cua/issues/10951)) ([bad816c](https://github.com/trycua/cua/commit/bad816c62c8a8ae861fcce16984b6648a7c261b3))

## [0.46.22](https://github.com/trycua/cua/compare/cua-spaces-v0.46.21...cua-spaces-v0.46.22) (2026-12-28)


### Bug Fixes

* **cua-auth:** drop outdated staged keychain copies on every write ([#10934](https://github.com/trycua/cua/issues/10934)) ([c20ddc7](https://github.com/trycua/cua/commit/c20ddc7c08f8856a20e2654fa6921d01129999cd))
* **cua-vmm:** keep container egress rules, files and secrets apart and safe ([#10927](https://github.com/trycua/cua/issues/10927)) ([9874a1e](https://github.com/trycua/cua/commit/9874a1ee78fb01db26fd6e3f29c28ba499493c8b))

## [0.46.21](https://github.com/trycua/cua/compare/cua-spaces-v0.46.20...cua-spaces-v0.46.21) (2026-12-28)


### Bug Fixes

* **cua-agent-setup:** lock the setup state and swap skills in whole ([#10913](https://github.com/trycua/cua/issues/10913)) ([01484bd](https://github.com/trycua/cua/commit/01484bdc3d1867cdd111e6dbb2a245e368fa12f0))
* **cua-keyvault:** bound Windows peer checks and keep no items from a refused approval ([#10914](https://github.com/trycua/cua/issues/10914)) ([995d280](https://github.com/trycua/cua/commit/995d2803d930ed0d51c02caa91412874411c0237))
* **cua-netgw:** judge reverse DNS by the rules, follow the host's name servers and bound the event log ([#10917](https://github.com/trycua/cua/issues/10917)) ([d35b565](https://github.com/trycua/cua/commit/d35b56596d9d0320bb63ee40fef388bf8ff5662c))
* **cua-teleport:** bound bundles and uploads, and clean up staged sessions ([#10915](https://github.com/trycua/cua/issues/10915)) ([518091e](https://github.com/trycua/cua/commit/518091ec2c45e8c48a0dad23ec66fe3e53d2d568))
* **cua-vmm:** bound microVM output, publish images atomically and harden checkpoints ([#10908](https://github.com/trycua/cua/issues/10908)) ([e692855](https://github.com/trycua/cua/commit/e6928556a2dbec60e379673ec63e613c088ce608))
* **cua-volume:** keep versions in the store, audit events visible and scanned copies exact ([#10916](https://github.com/trycua/cua/issues/10916)) ([b447726](https://github.com/trycua/cua/commit/b44772687115bdd9eccc94fa5eb24c56934d6e37))
* **cua:** keep provider tokens from web pages and local forwards alive ([#10907](https://github.com/trycua/cua/issues/10907)) ([97534bb](https://github.com/trycua/cua/commit/97534bb166f0735be36334857a8d38ccf8729bc7))
* **daemon:** scope env credentials, keep encoded paths and bound MCP sessions ([#10891](https://github.com/trycua/cua/issues/10891)) ([7f9460a](https://github.com/trycua/cua/commit/7f9460ae85f4dcef3ddd26571105baed6193a807))
* **lume:** keep pulled images on NAT and verify manifest digests ([#10905](https://github.com/trycua/cua/issues/10905)) ([d1d0521](https://github.com/trycua/cua/commit/d1d0521bccab89d0bdac259425e5d37e733724b1))

## [0.46.20](https://github.com/trycua/cua/compare/cua-spaces-v0.46.19...cua-spaces-v0.46.20) (2026-12-28)


### Bug Fixes

* **cua-auth:** keep sign-out and account switches from being undone ([#10899](https://github.com/trycua/cua/issues/10899)) ([d6a5123](https://github.com/trycua/cua/commit/d6a5123fb73c6eb791e74caa8e7fa19a28c855e6))
* **cua-cli:** confirm AWS host teardown and keep the captioning key off argv ([#10885](https://github.com/trycua/cua/issues/10885)) ([4b9e058](https://github.com/trycua/cua/commit/4b9e0583a15e83a24357357cc03155fcae0d6085))
* **cua-compat:** pin tsx and the Modal client runtime to locked hashes ([#10890](https://github.com/trycua/cua/issues/10890)) ([4e95e99](https://github.com/trycua/cua/commit/4e95e9960d8307a71fa80ce154c0aa3daca0c1e3))
* **cua-netgw:** make allowed names work under none, recheck dials and cap flows ([#10896](https://github.com/trycua/cua/issues/10896)) ([6b9b9d4](https://github.com/trycua/cua/commit/6b9b9d4df06ab3c565018aeff6742e851b3cd323))
* **cua-repo-cache:** keep the repo cache read-only and apart from job caches ([#10882](https://github.com/trycua/cua/issues/10882)) ([f606d05](https://github.com/trycua/cua/commit/f606d053e96049c3f6bd264fbe8cbf04d5d677c1))
* **cua-spaces-web:** read Markdown in linear time and keep local data per account ([#10906](https://github.com/trycua/cua/issues/10906)) ([938efb2](https://github.com/trycua/cua/commit/938efb2f9284af7754e22ea5c706eade161bcebd))
* **cua-vmm:** pin the SSH host key of the Hyper-V runtime VM ([#10898](https://github.com/trycua/cua/issues/10898)) ([5a93df0](https://github.com/trycua/cua/commit/5a93df019961964fe4c13b0be6969e2d396388c8))
* **cua-vmm:** verify who serves the Windows engine pipe and cap dockerd.log ([#10902](https://github.com/trycua/cua/issues/10902)) ([8eeb261](https://github.com/trycua/cua/commit/8eeb2612100091bc714c9cf92549a77b93dd995f))
* **cua:** never delete QEMU disk layers a VM may still need ([#10894](https://github.com/trycua/cua/issues/10894)) ([5850612](https://github.com/trycua/cua/commit/5850612f8c3ee4379161f4c646c53a7c7aadd639))
* **cua:** verify downloaded tools against pinned SHA-256 digests ([#10886](https://github.com/trycua/cua/issues/10886)) ([38eedc1](https://github.com/trycua/cua/commit/38eedc11aeeb2b870ff61cf58d74f39b6cf59aaf))
* **cua:** verify the host service, gVisor, Lume and CI installs against pinned identities ([#10887](https://github.com/trycua/cua/issues/10887)) ([c3195c3](https://github.com/trycua/cua/commit/c3195c3a26f2623a7849e0ab8f87fc22c7384488))

## [0.46.19](https://github.com/trycua/cua/compare/cua-spaces-v0.46.18...cua-spaces-v0.46.19) (2026-12-28)


### Bug Fixes

* **cua-spaces,cua-daemon-core,cua-share:** tighten viewer proxy, exit, share and snapshot source checks ([#10879](https://github.com/trycua/cua/issues/10879)) ([f362b15](https://github.com/trycua/cua/commit/f362b15dcd58ad58f32fdbcc2970eefd7bdbb19d))

## [0.46.18](https://github.com/trycua/cua/compare/cua-spaces-v0.46.17...cua-spaces-v0.46.18) (2026-12-28)


### Bug Fixes

* **spaces:** harden desktop links, page policy and the TypeScript HTTP transport ([#10875](https://github.com/trycua/cua/issues/10875)) ([a8329ac](https://github.com/trycua/cua/commit/a8329acc0a08aff051e932fd7ef373b036466c17))

## [0.46.17](https://github.com/trycua/cua/compare/cua-spaces-v0.46.16...cua-spaces-v0.46.17) (2026-12-28)


### Bug Fixes

* **cua-cli,cua-spacesd-client:** stop the trajectory viewer without killing by pid, keep downloads private ([#10862](https://github.com/trycua/cua/issues/10862)) ([8fc9dd2](https://github.com/trycua/cua/commit/8fc9dd2896f78c14663fbc4e4b0335289dc5c411))
* **cua-compat:** isolate builds, storage and credentials between gateway users ([#10873](https://github.com/trycua/cua/issues/10873)) ([b82e967](https://github.com/trycua/cua/commit/b82e967b9c1ee58b3b67783ee9150b16ad141241))
* **cua-spaces:** keep every saved routine and never fire one twice ([#10847](https://github.com/trycua/cua/issues/10847)) ([2616b99](https://github.com/trycua/cua/commit/2616b995e7c3800eeb5e7600425c2dc08f9ef854))
* **cua-spaces:** send only approved teleport items and open them where they landed ([#10857](https://github.com/trycua/cua/issues/10857)) ([a82c0c2](https://github.com/trycua/cua/commit/a82c0c2c4a5d02bf5c4a560000a0069b14150373))
* **cua:** delete the Space when a thread fails to start, and ask before an unencrypted teleport ([#10855](https://github.com/trycua/cua/issues/10855)) ([08e85a0](https://github.com/trycua/cua/commit/08e85a0dd2776193917ae55ff038dd089f0e61ab))
* **cua:** enforce sealed delivery for request_site_login and harden TOFU pin validation ([#10819](https://github.com/trycua/cua/issues/10819)) ([4730a08](https://github.com/trycua/cua/commit/4730a08ecfe8fdae618d2f5be54a40e96930942c))
* **cua:** keep shared-host jobs apart from the host's owner and each other ([#10856](https://github.com/trycua/cua/issues/10856)) ([244e949](https://github.com/trycua/cua/commit/244e9495eed235e59786319974d82562091cbed3))
* **daemon:** scope service credentials and contain redirects ([#10864](https://github.com/trycua/cua/issues/10864)) ([ba73a43](https://github.com/trycua/cua/commit/ba73a43243cd39c331e3f0ee47f3f2d004d30bdc))
* **pi-durable:** isolate Spaces per log, enforce epoch fencing, and harden recovery ([#10851](https://github.com/trycua/cua/issues/10851)) ([35a1339](https://github.com/trycua/cua/commit/35a1339ec0f90d91dc8595385fa64fba37eba5d8))

## [0.46.16](https://github.com/trycua/cua/compare/cua-spaces-v0.46.15...cua-spaces-v0.46.16) (2026-12-28)


### Bug Fixes

* **cua-agent-setup:** verify config backups before trusting them ([#10816](https://github.com/trycua/cua/issues/10816)) ([9a09d83](https://github.com/trycua/cua/commit/9a09d83dc4961ce2fedeaab3490e5e8f462a9e2e))
* **cua-cli:** authenticate the cua skills record WebSocket ([#10827](https://github.com/trycua/cua/issues/10827)) ([300f009](https://github.com/trycua/cua/commit/300f00945e11ee5fa1837e27a0fa2441fda5bf47))
* **cua-cli:** reconnect sb port-forward when the daemon stops or restarts ([#10826](https://github.com/trycua/cua/issues/10826)) ([30b1d6f](https://github.com/trycua/cua/commit/30b1d6fd99945b90a313d82ae39b685e331faf4b)), closes [#10727](https://github.com/trycua/cua/issues/10727)
* **cua-cli:** require Host, Origin, and token validation for local trajectory viewer server ([#10821](https://github.com/trycua/cua/issues/10821)) ([2b391a4](https://github.com/trycua/cua/commit/2b391a45e69bf58b86a8dadf7fba0186a4f946e0))
* **cua-keyvault:** check the passphrase for real when it stands in for the owner ([#10824](https://github.com/trycua/cua/issues/10824)) ([f87a27e](https://github.com/trycua/cua/commit/f87a27e025190efdbf44e54f2e1f87d35a8cd221))
* **cua-spaces:** enforce caller isolation on shared-host Space creation, images, forks, cancels, and trees ([#10764](https://github.com/trycua/cua/issues/10764)) ([88fdfd1](https://github.com/trycua/cua/commit/88fdfd1a2dd160758d779220f0da180b832fc54d))
* **cua-vmm:** never delete the Windows Linux runtime's disk during setup ([#10829](https://github.com/trycua/cua/issues/10829)) ([56fbf4d](https://github.com/trycua/cua/commit/56fbf4dd9e4facf9ae2d7c27ac6dbc5c61147791))
* **cua-volume:** authenticate local mounts and enforce atomic rename flags ([#10801](https://github.com/trycua/cua/issues/10801)) ([d67ef0c](https://github.com/trycua/cua/commit/d67ef0c1422c4cff7fb1daedf6f8f6430f95313a))
* **lume:** require bearer auth on HTTP server and move daemon logs to private user directories ([#10796](https://github.com/trycua/cua/issues/10796)) ([f8189f9](https://github.com/trycua/cua/commit/f8189f949942bb3990f4668c1a326484d96cfce6))
* **sandbox:** preserve machine identity across Space restarts ([#10820](https://github.com/trycua/cua/issues/10820)) ([689fe07](https://github.com/trycua/cua/commit/689fe077a480c9a7d40cf1ec96670d0329a05015)), closes [#10781](https://github.com/trycua/cua/issues/10781)
* **spaces-macos:** bundle cua 0.36.7 in Cua Spaces ([#10812](https://github.com/trycua/cua/issues/10812)) ([6ba4e58](https://github.com/trycua/cua/commit/6ba4e580b4b48cba1ff3f4491f20de9226423e8b))
* **spaces-macos:** preserve local volume data on uninstall and verify cua-spacesd Developer ID signature ([#10818](https://github.com/trycua/cua/issues/10818)) ([2eefbe4](https://github.com/trycua/cua/commit/2eefbe454db8ce907bd9d115d8bab80de4f2a45f))
* **spaces:** lock and atomically write agent-home grants.json across Desktop and macOS apps ([#10810](https://github.com/trycua/cua/issues/10810)) ([b7672ac](https://github.com/trycua/cua/commit/b7672ace8443c47fc340066440d3766064b055da))
* **spaces:** restrict cloud budget changes to the local user ([#10797](https://github.com/trycua/cua/issues/10797)) ([64a0a2f](https://github.com/trycua/cua/commit/64a0a2f9968bf137b97840a28ead22c0e151f8a6))
* **spaces:** sync local clipboard before forwarding paste in app viewers ([#10834](https://github.com/trycua/cua/issues/10834)) ([a6ed7fa](https://github.com/trycua/cua/commit/a6ed7fa06c7d8badcd3433d66b1b99bbc31d16f6)), closes [#10800](https://github.com/trycua/cua/issues/10800)

## [0.46.15](https://github.com/trycua/cua/compare/cua-spaces-v0.46.14...cua-spaces-v0.46.15) (2026-12-28)


### Bug Fixes

* **cua-daemon,cua-share:** require OS user presence for team/public shares and harden file serving against symlink swaps ([#10786](https://github.com/trycua/cua/issues/10786)) ([0932a43](https://github.com/trycua/cua/commit/0932a43ea1166b5c3ef337bdcf6f050bfc0e2c39))
* **spaces-desktop:** elevate System32 wsl.exe directly, drop root in Linux prerm, and preserve agent backups ([#10803](https://github.com/trycua/cua/issues/10803)) ([a94075c](https://github.com/trycua/cua/commit/a94075cda918f836671eecd79607cb8935e31227))

## [0.46.14](https://github.com/trycua/cua/compare/cua-spaces-v0.46.13...cua-spaces-v0.46.14) (2026-12-28)


### Bug Fixes

* **cua-cli:** keep read-only MCP grants from writing to the host or canceling runs ([#10788](https://github.com/trycua/cua/issues/10788)) ([04c72be](https://github.com/trycua/cua/commit/04c72be45359b78efc82f3c043df6cee9b35687c))
* **cua-vmm,cua-image:** bind registry credentials strictly to matching registry hosts ([#10785](https://github.com/trycua/cua/issues/10785)) ([e587aaa](https://github.com/trycua/cua/commit/e587aaad1ae9bcdee3fd016d8483e82fc1a52418))

## [0.46.13](https://github.com/trycua/cua/compare/cua-spaces-v0.46.12...cua-spaces-v0.46.13) (2026-12-28)


### Bug Fixes

* **cua-image:** run WSL Windows installer QMP over stdio pipes and harden staging scripts ([#10763](https://github.com/trycua/cua/issues/10763)) ([019aa0e](https://github.com/trycua/cua/commit/019aa0ec02cd45c7ebe867a84e866cbf5d24fe05))
* **cua-keyvault:** bind deliveries, grants, and rules to immutable 128-bit Space instance IDs ([#10740](https://github.com/trycua/cua/issues/10740)) ([2dc0fce](https://github.com/trycua/cua/commit/2dc0fce99d7f397f5ac985114099d7005a1e1776))
* **cua-spaces-ext:** fail closed on missing or truncated persistent home saves ([#10753](https://github.com/trycua/cua/issues/10753)) ([71e9272](https://github.com/trycua/cua/commit/71e9272fc74d34f68bf9c882e30850bfd59256d2))
* **cua-spacesd:** length-prefix signed file links and harden volume mountpoint resolution ([#10768](https://github.com/trycua/cua/issues/10768)) ([974f309](https://github.com/trycua/cua/commit/974f3093ee459fcf6bba8e5da343809e1d3c1f04))
* **cua-vmm:** verify container and Lume VM ownership before lifecycle and exec operations ([#10755](https://github.com/trycua/cua/issues/10755)) ([67a2845](https://github.com/trycua/cua/commit/67a2845da1b10b919562180d633f4289f46b93a7))
* **cua-volume:** fail closed on damaged oplogs, harden replica elections, and prevent join divergence ([#10782](https://github.com/trycua/cua/issues/10782)) ([011dd2d](https://github.com/trycua/cua/commit/011dd2d0a59b0ed57ec6528e09b7a2d9a97962cb))
* **cua:** fail closed in QEMU layer collection and harden rootfs layer unpacking ([#10769](https://github.com/trycua/cua/issues/10769)) ([23a6f09](https://github.com/trycua/cua/commit/23a6f09ae6ff6b4d1f56a4ab13895a224d8d50f0))
* **cua:** fail closed on relay seal pins and enforce network rules on build and checkpoint forks ([#10772](https://github.com/trycua/cua/issues/10772)) ([76b5581](https://github.com/trycua/cua/commit/76b558151b8f44807b061edb757b538a6e67a539))
* **spaces-macos:** bundle cua 0.36.5 in Cua Spaces ([#10773](https://github.com/trycua/cua/issues/10773)) ([c44e4b1](https://github.com/trycua/cua/commit/c44e4b1c7dcc37dfabf24f6d3fed260ce8633085))

## [0.46.12](https://github.com/trycua/cua/compare/cua-spaces-v0.46.11...cua-spaces-v0.46.12) (2026-12-27)


### Bug Fixes

* **cua-daemon:** isolate child-channel tool calls, pool runs, and cloud placement ([#10754](https://github.com/trycua/cua/issues/10754)) ([8adb10b](https://github.com/trycua/cua/commit/8adb10b0c4b4dbb8154e0875f0c1ea37e634fabb))
* **cua-sandbox-core:** keep a sandbox's lifetime out of its checkpoints and forks ([#10743](https://github.com/trycua/cua/issues/10743)) ([dfabc57](https://github.com/trycua/cua/commit/dfabc57e3f8f73ba0506dfb31b7b42034a13a82d))
* **cua-spaces:** validate host download paths cross-platform and harden Volume ACL and VFS name checks ([#10749](https://github.com/trycua/cua/issues/10749)) ([33f5c47](https://github.com/trycua/cua/commit/33f5c47cccfd1134e7100d8ae4569d8bae94e6b7))
* **cua-vmm:** never remove a golden QEMU disk that a VM is layered on, and refuse foreign /dev/shm directories ([#10744](https://github.com/trycua/cua/issues/10744)) ([4a9df50](https://github.com/trycua/cua/commit/4a9df504ecdb484367d612d4ee0a9972aafa9c92))
* **cua-vmm:** strip smuggled xattrs file in squashfs and harden init path checks ([#10735](https://github.com/trycua/cua/issues/10735)) ([ec31c93](https://github.com/trycua/cua/commit/ec31c9321b8d369e41a98a285b1b22003025aada))

## [0.46.11](https://github.com/trycua/cua/compare/cua-spaces-v0.46.10...cua-spaces-v0.46.11) (2026-12-27)


### Bug Fixes

* **cua-spaces:** enforce live fail-closed Space network rules on manual hotspots ([#10737](https://github.com/trycua/cua/issues/10737)) ([95e8b6c](https://github.com/trycua/cua/commit/95e8b6c0a5ae9fb9f2ec7913a27208615521715d))

## [0.46.10](https://github.com/trycua/cua/compare/cua-spaces-v0.46.9...cua-spaces-v0.46.10) (2026-12-27)


### Bug Fixes

* **cua-cli:** allowlist MCP --out extensions and refuse overwrites ([#10741](https://github.com/trycua/cua/issues/10741)) ([165cbe0](https://github.com/trycua/cua/commit/165cbe026b8a803ef7d2c18e33619deeb204bc33))

## [0.46.9](https://github.com/trycua/cua/compare/cua-spaces-v0.46.8...cua-spaces-v0.46.9) (2026-12-27)


### Bug Fixes

* **cua-byoc:** serialize state.json with OS file lock, atomic host promotion, and fail-closed autosweep ([#10736](https://github.com/trycua/cua/issues/10736)) ([be32a95](https://github.com/trycua/cua/commit/be32a9538c5cfef7f87fc6f56dd00d599f62c1b6))

## [0.46.8](https://github.com/trycua/cua/compare/cua-spaces-v0.46.7...cua-spaces-v0.46.8) (2026-12-27)


### Bug Fixes

* **cua-sandbox-core:** preserve and fail closed on network settings across forks and checkpoints ([#10731](https://github.com/trycua/cua/issues/10731)) ([7e60d9d](https://github.com/trycua/cua/commit/7e60d9ddca77cc4e90f4dba435565c0255f7d656))
* **cua-spaces:** require affirmative relay evidence before deleting pool hosts in elastic_reconcile ([#10730](https://github.com/trycua/cua/issues/10730)) ([2164516](https://github.com/trycua/cua/commit/216451601b6667372863f6a3c2c54e44e603bceb))
* **cua-vmm:** fail closed on unreadable or invalid Lume network.json and persist durable policy ([#10726](https://github.com/trycua/cua/issues/10726)) ([4a806b9](https://github.com/trycua/cua/commit/4a806b92b5642610d51d301da38c4c2fbb2ea364))
* **cua-vmm:** validate untrusted disk image headers in Rust before qemu-img and enforce checkpoint containment ([#10724](https://github.com/trycua/cua/issues/10724)) ([7116b50](https://github.com/trycua/cua/commit/7116b500cc93419b486370c98ea5f2d651cef6a7))
* **spaces-macos:** bundle cua 0.36.3 in Cua Spaces ([#10732](https://github.com/trycua/cua/issues/10732)) ([0f0ccd5](https://github.com/trycua/cua/commit/0f0ccd5b36aa9e8948df1032fe6663b192b206c1))

## [0.46.7](https://github.com/trycua/cua/compare/cua-spaces-v0.46.6...cua-spaces-v0.46.7) (2026-12-27)


### Bug Fixes

* **cua-spacesd:** prevent Move overwrite data loss with atomic swap and safe cross-device relocation ([#10711](https://github.com/trycua/cua/issues/10711)) ([6da94fa](https://github.com/trycua/cua/commit/6da94fa0398e814132a2eadbdb5943f855389fba))

## [0.46.6](https://github.com/trycua/cua/compare/cua-spaces-v0.46.5...cua-spaces-v0.46.6) (2026-12-27)


### Bug Fixes

* **cua-spaces-cluster:** harden gang dual-execution fencing across partitions, host removal, and coordinator takeover ([#10713](https://github.com/trycua/cua/issues/10713)) ([96355e6](https://github.com/trycua/cua/commit/96355e69f3e2fa6b0dd287fb1375e8b8cda4e9f1))
* **cua-vmm:** build microVM ext4 rootfs in-process from an in-memory OCI layer tree ([#10716](https://github.com/trycua/cua/issues/10716)) ([1f3b11d](https://github.com/trycua/cua/commit/1f3b11d1d7bd6b2bcf597d598f26e94477f16390))


### Performance Improvements

* **cua-compat:** use O(1) id lookup in Daytona::find and isolate overhead guard ([#10719](https://github.com/trycua/cua/issues/10719)) ([f701978](https://github.com/trycua/cua/commit/f701978d4af895aa4c5a35a0332bed0eff764bba))

## [0.46.5](https://github.com/trycua/cua/compare/cua-spaces-v0.46.4...cua-spaces-v0.46.5) (2026-12-27)


### Bug Fixes

* **cua-spaces:** fail closed on exit policy errors, apply live rule updates, and isolate hotspot ownership ([#10712](https://github.com/trycua/cua/issues/10712)) ([bce0c20](https://github.com/trycua/cua/commit/bce0c20b39e6210c6bf09055fa23deafdb822faf))

## [0.46.4](https://github.com/trycua/cua/compare/cua-spaces-v0.46.3...cua-spaces-v0.46.4) (2026-12-27)


### Bug Fixes

* **cua-daemon-core:** unlock InstanceLock on drop ([#10705](https://github.com/trycua/cua/issues/10705)) ([a949a6a](https://github.com/trycua/cua/commit/a949a6ab5ae3f482d42ac5785bc1367faf6ddcbc))
* **cua-volume:** release replica state lock during owner disk I/O and harden takeover recovery ([#10709](https://github.com/trycua/cua/issues/10709)) ([8f7330a](https://github.com/trycua/cua/commit/8f7330ab16135a9ef160e361e500557883f136ca))
* **spaces-macos:** bundle cua 0.36.0 in Cua Spaces ([#10696](https://github.com/trycua/cua/issues/10696)) ([c94d724](https://github.com/trycua/cua/commit/c94d724db3c618f538d2c1769ab4d4bc97912771))
* **spaces-macos:** bundle cua 0.36.1 in Cua Spaces ([#10706](https://github.com/trycua/cua/issues/10706)) ([d3fe2bc](https://github.com/trycua/cua/commit/d3fe2bc03e4f906ea0c72f19374b444dd9024efc))

## [0.46.3](https://github.com/trycua/cua/compare/cua-spaces-v0.46.2...cua-spaces-v0.46.3) (2026-12-27)


### Bug Fixes

* **cua-compat:** support daytona 2.x v0-sdk and 0.233+ multi-node surface ([#10684](https://github.com/trycua/cua/issues/10684)) ([b91c003](https://github.com/trycua/cua/commit/b91c0034fbc54d9da1c45c0a243e59e5e877b575))
* **cua-daemon-core:** strip ai.cua.create label in warm-pool templates ([#10682](https://github.com/trycua/cua/issues/10682)) ([35a32ee](https://github.com/trycua/cua/commit/35a32ee728e1964759c90a13b2e1e308c692b400))
* **cua-vmm:** pass -config in Lume fake_running_gateway test fixture ([#10690](https://github.com/trycua/cua/issues/10690)) ([6b88de1](https://github.com/trycua/cua/commit/6b88de16e2a8c6c3d7c17bf75d4f9089bc87fd45))
* **cua-vmm:** use compact /24 tree subnets and surface rollout guard failures ([#10685](https://github.com/trycua/cua/issues/10685)) ([219f69a](https://github.com/trycua/cua/commit/219f69a0c9cd1766d1ef8d5b8615e128042ffc3f))

## [0.46.2](https://github.com/trycua/cua/compare/cua-spaces-v0.46.1...cua-spaces-v0.46.2) (2026-12-27)


### Bug Fixes

* **cua-volume:** surface fs listing errors and tighten supervision ([#10680](https://github.com/trycua/cua/issues/10680)) ([a15e986](https://github.com/trycua/cua/commit/a15e986283ebdbca3d9063521731fa60b4eb7b97))

## [0.46.1](https://github.com/trycua/cua/compare/cua-spaces-v0.46.0...cua-spaces-v0.46.1) (2026-12-27)


### Bug Fixes

* **cua-cli:** fail closed on unavailable --steps and decouple linux push from docker ([#10673](https://github.com/trycua/cua/issues/10673)) ([1a51bb6](https://github.com/trycua/cua/commit/1a51bb6fe4d8ea1f51bc3ab7b1298f64ee921a16))
* **cua-relay:** settle mesh joins and revocations under one lock order ([#10675](https://github.com/trycua/cua/issues/10675)) ([05f2442](https://github.com/trycua/cua/commit/05f24421a12a26740a33c149d9f28dfd07eb7e9d))
* **cua-volume:** eliminate shipper lost wakeup, RTT poisoning, and sim races ([#10668](https://github.com/trycua/cua/issues/10668)) ([02a1689](https://github.com/trycua/cua/commit/02a168930ab23c71b0e8ae1faa2bb0cd0e2ba29d))

## [0.46.0](https://github.com/trycua/cua/compare/cua-spaces-v0.45.30...cua-spaces-v0.46.0) (2026-12-27)


### ⚠ BREAKING CHANGES

* **cua-driver:** reduce the binary to a clap CLI and daemon shell ([#10628](https://github.com/trycua/cua/issues/10628))

### Features

* **cua-driver:** reduce the binary to a clap CLI and daemon shell ([#10628](https://github.com/trycua/cua/issues/10628)) ([116adc6](https://github.com/trycua/cua/commit/116adc68e7d2311299e45740f2650f03cc4b0697))


### Bug Fixes

* **cua-spaces:** avoid duplicate sample when starting resources loop ([#10654](https://github.com/trycua/cua/issues/10654)) ([dd596c5](https://github.com/trycua/cua/commit/dd596c5f2d8f69b18aa08516d2ce310a27dbe730))
* **cua-vmm:** trust the host's proxy CA in the built-in Linux runtime ([#10643](https://github.com/trycua/cua/issues/10643)) ([d948d03](https://github.com/trycua/cua/commit/d948d03a665329ce911ead95da6e54da49d037de)), closes [#7964](https://github.com/trycua/cua/issues/7964)
* **cua-volume:** only a new acknowledgement makes writes wait for a machine again ([#10652](https://github.com/trycua/cua/issues/10652)) ([638e048](https://github.com/trycua/cua/commit/638e048b19b99186c0d95bd3aa6b12661a52871d))
* **keyvault:** avoid SUN_LEN staging overflow and surface reclaim retry errors ([#10653](https://github.com/trycua/cua/issues/10653)) ([a39c9f6](https://github.com/trycua/cua/commit/a39c9f6cd0ee7c7f3958411af17eee2b5030f96e))
* **spaces-web:** wait for Settings tabs to settle before measuring layout ([#10650](https://github.com/trycua/cua/issues/10650)) ([4ab49bf](https://github.com/trycua/cua/commit/4ab49bfbcd69ddb6b4c3906c020da0fb919d8059)), closes [#6172](https://github.com/trycua/cua/issues/6172)

## [0.45.30](https://github.com/trycua/cua/compare/cua-spaces-v0.45.29...cua-spaces-v0.45.30) (2026-12-27)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.87.0 in Cua Spaces ([#10631](https://github.com/trycua/cua/issues/10631)) ([679d368](https://github.com/trycua/cua/commit/679d368e5b26c6d6366e4b9492d20559716586ba))

## [0.45.29](https://github.com/trycua/cua/compare/cua-spaces-v0.45.28...cua-spaces-v0.45.29) (2026-12-27)


### Bug Fixes

* **spaces-macos:** bundle cua 0.35.14 in Cua Spaces ([#10626](https://github.com/trycua/cua/issues/10626)) ([4ef5575](https://github.com/trycua/cua/commit/4ef55757216d8aee148508416592f2ae57212178))

## [0.45.28](https://github.com/trycua/cua/compare/cua-spaces-v0.45.27...cua-spaces-v0.45.28) (2026-12-27)


### Bug Fixes

* **cua-spaces-web:** use detected host OS in ask-first picker ([#10630](https://github.com/trycua/cua/issues/10630)) ([b436f89](https://github.com/trycua/cua/commit/b436f897544dd55aa4fbe384c5317b09c04772a2)), closes [#6214](https://github.com/trycua/cua/issues/6214)

## [0.45.27](https://github.com/trycua/cua/compare/cua-spaces-v0.45.26...cua-spaces-v0.45.27) (2026-12-27)


### Bug Fixes

* **cua-cluster:** use portable PCI fixture dir names in sysinfo test ([#10611](https://github.com/trycua/cua/issues/10611)) ([ed1651e](https://github.com/trycua/cua/commit/ed1651ec84dbf3780a24e9c22a2add2c85c5ed8a)), closes [#6744](https://github.com/trycua/cua/issues/6744)
* **cua-spaces:** list agent runs without starting a process ([#10605](https://github.com/trycua/cua/issues/10605)) ([ce8d0dc](https://github.com/trycua/cua/commit/ce8d0dc4dcf1454bd52b59fdef205e8c38a8a8e2)), closes [#10341](https://github.com/trycua/cua/issues/10341)
* **cua-spaces:** report real unreachable cause instead of missing cua-spacesd ([#10609](https://github.com/trycua/cua/issues/10609)) ([c59eef9](https://github.com/trycua/cua/commit/c59eef9ecf7db2a0edf806c9db6cbb01d9d26569)), closes [#6339](https://github.com/trycua/cua/issues/6339)
* **spaces-macos:** bundle cua 0.35.13 in Cua Spaces ([#10610](https://github.com/trycua/cua/issues/10610)) ([e98ae2d](https://github.com/trycua/cua/commit/e98ae2dfa2b055c1c4591db6405977d8a819b784))

## [0.45.26](https://github.com/trycua/cua/compare/cua-spaces-v0.45.25...cua-spaces-v0.45.26) (2026-12-27)


### Bug Fixes

* **cua-spaces:** stop agent menu settings sync loop ([#10603](https://github.com/trycua/cua/issues/10603)) ([332ddd3](https://github.com/trycua/cua/commit/332ddd3ae177f0d6f636d4819a4ffa1ad4ccbf66)), closes [#10423](https://github.com/trycua/cua/issues/10423)
* **cua:** clean up orphaned Lume dirs on delete and Linux pre-create failure ([#10597](https://github.com/trycua/cua/issues/10597)) ([9716724](https://github.com/trycua/cua/commit/9716724769427ecaac00c6a1f308a05908708850)), closes [#10331](https://github.com/trycua/cua/issues/10331)

## [0.45.25](https://github.com/trycua/cua/compare/cua-spaces-v0.45.24...cua-spaces-v0.45.25) (2026-12-27)


### Bug Fixes

* **spaces-macos:** bundle cua 0.35.12 in Cua Spaces ([#10584](https://github.com/trycua/cua/issues/10584)) ([99b2eaf](https://github.com/trycua/cua/commit/99b2eafcb2e11b1c71dffa1ee09e834abe34f302))

## [0.45.24](https://github.com/trycua/cua/compare/cua-spaces-v0.45.23...cua-spaces-v0.45.24) (2026-12-26)


### Bug Fixes

* **agents:** stop overwriting saved Hermes configuration ([#10566](https://github.com/trycua/cua/issues/10566)) ([2ba6c31](https://github.com/trycua/cua/commit/2ba6c31596599a2939dbc3c17992d4786b900ad3))

## [0.45.23](https://github.com/trycua/cua/compare/cua-spaces-v0.45.22...cua-spaces-v0.45.23) (2026-12-26)


### Bug Fixes

* **spaces-macos:** bundle cua 0.35.11 in Cua Spaces ([#10557](https://github.com/trycua/cua/issues/10557)) ([5bce56c](https://github.com/trycua/cua/commit/5bce56c022a4f12bd46ea218a57e1358a05b824f))

## [0.45.22](https://github.com/trycua/cua/compare/cua-spaces-v0.45.21...cua-spaces-v0.45.22) (2026-12-26)


### Bug Fixes

* **cua-cli:** run cua do shell in cmd.exe on Windows and say why it failed ([#10529](https://github.com/trycua/cua/issues/10529)) ([2254557](https://github.com/trycua/cua/commit/225455703074e7fd7addc10f8a494401756d1e38))
* **cua-daemon:** stop background writers from recreating deleted homes ([#10534](https://github.com/trycua/cua/issues/10534)) ([53b7e12](https://github.com/trycua/cua/commit/53b7e12267795a20765ab8bf33c6507fb0e740d7))

## [0.45.21](https://github.com/trycua/cua/compare/cua-spaces-v0.45.20...cua-spaces-v0.45.21) (2026-12-26)


### Bug Fixes

* **spaces-macos:** bundle cua 0.35.10 in Cua Spaces ([#10523](https://github.com/trycua/cua/issues/10523)) ([adfb5df](https://github.com/trycua/cua/commit/adfb5df53d740082be76fc1779f723cfe658b9ec))

## [0.45.20](https://github.com/trycua/cua/compare/cua-spaces-v0.45.19...cua-spaces-v0.45.20) (2026-12-26)


### Bug Fixes

* **cua:** skip answered bridge calls after supervisor restart ([#10514](https://github.com/trycua/cua/issues/10514)) ([9ea7298](https://github.com/trycua/cua/commit/9ea7298bd0ff2228fd0034935ead55bb312c0a54))

## [0.45.19](https://github.com/trycua/cua/compare/cua-spaces-v0.45.18...cua-spaces-v0.45.19) (2026-12-26)


### Bug Fixes

* **cua-cli:** encode member credential names for storage ([#10503](https://github.com/trycua/cua/issues/10503)) ([61f8d5a](https://github.com/trycua/cua/commit/61f8d5ad8154cd34dbcca5379f38ae0ae2e632a5))
* **cua-sdk:** accept unset runtime paths in doctor ([#10502](https://github.com/trycua/cua/issues/10502)) ([ffeb7c8](https://github.com/trycua/cua/commit/ffeb7c8939055bf7c5e13ab1ef885d9af9770057))
* **cua-volume:** read current content on a bucket without versioning ([#10506](https://github.com/trycua/cua/issues/10506)) ([ab9484b](https://github.com/trycua/cua/commit/ab9484b71e478f5b15c3f5ab88e12ae77f77620a))
* **cua:** unblock agent home save and restore in macOS Spaces ([#10505](https://github.com/trycua/cua/issues/10505)) ([5ad88b9](https://github.com/trycua/cua/commit/5ad88b9257f6fe0433bfec6671421b9836fc3bf7))
* **runtime:** setup lume starts the pinned built-in Lume its plan names ([#10504](https://github.com/trycua/cua/issues/10504)) ([02985d0](https://github.com/trycua/cua/commit/02985d05642c1c7f482ad7c7ffbf46362040ece4))

## [0.45.18](https://github.com/trycua/cua/compare/cua-spaces-v0.45.17...cua-spaces-v0.45.18) (2026-12-26)


### Bug Fixes

* **agents:** suppress replayed history when resuming ACP sessions ([#10491](https://github.com/trycua/cua/issues/10491)) ([25f3ccf](https://github.com/trycua/cua/commit/25f3ccf3a662397e530745a4e422c6eda9149597))

## [0.45.17](https://github.com/trycua/cua/compare/cua-spaces-v0.45.16...cua-spaces-v0.45.17) (2026-12-26)


### Bug Fixes

* **cua-spaces:** clarify sign-in sharing in local and remote Spaces ([#10493](https://github.com/trycua/cua/issues/10493)) ([00af768](https://github.com/trycua/cua/commit/00af768bab17f7fa4df0850d68dfa97b9371e32a))
* **cua-spaces:** restore file selection in teleport dialog ([#10492](https://github.com/trycua/cua/issues/10492)) ([c775201](https://github.com/trycua/cua/commit/c7752015eb05206c2c870f112e60fb3a83ca6ed7))

## [0.45.16](https://github.com/trycua/cua/compare/cua-spaces-v0.45.15...cua-spaces-v0.45.16) (2026-12-26)


### Bug Fixes

* **spaces-macos:** bundle cua 0.35.8 in Cua Spaces ([#10479](https://github.com/trycua/cua/issues/10479)) ([6c31810](https://github.com/trycua/cua/commit/6c31810b209e2a3a1b36448bba198262534c8665))

## [0.45.15](https://github.com/trycua/cua/compare/cua-spaces-v0.45.14...cua-spaces-v0.45.15) (2026-12-26)


### Bug Fixes

* **cua-cluster:** share scarcity-gated host memory pressure via cua-home ([#10465](https://github.com/trycua/cua/issues/10465)) ([ccd7401](https://github.com/trycua/cua/commit/ccd74011d84a044e9acea51bfd6feb9dfac723bf))

## [0.45.14](https://github.com/trycua/cua/compare/cua-spaces-v0.45.13...cua-spaces-v0.45.14) (2026-12-26)


### Bug Fixes

* **spaces-macos:** bundle cua 0.35.7 in Cua Spaces ([#10440](https://github.com/trycua/cua/issues/10440)) ([b24669d](https://github.com/trycua/cua/commit/b24669d4bc14c704eee5d961aa9cf3bec049c1f2))

## [0.45.13](https://github.com/trycua/cua/compare/cua-spaces-v0.45.12...cua-spaces-v0.45.13) (2026-12-25)


### Performance Improvements

* **keyvault:** save the index once per delivery ([#10353](https://github.com/trycua/cua/issues/10353)) ([482f9c0](https://github.com/trycua/cua/commit/482f9c037a5c6c77ca2048f53a5414d7cf51ffc6))

## [0.45.12](https://github.com/trycua/cua/compare/cua-spaces-v0.45.11...cua-spaces-v0.45.12) (2026-12-25)


### Bug Fixes

* **spaces-macos:** bundle cua 0.35.6 in Cua Spaces ([#10412](https://github.com/trycua/cua/issues/10412)) ([b9e99b0](https://github.com/trycua/cua/commit/b9e99b04c5be58465606fe83770bb3c8b5acfc0e))

## [0.45.11](https://github.com/trycua/cua/compare/cua-spaces-v0.45.10...cua-spaces-v0.45.11) (2026-12-25)


### Bug Fixes

* **spaces:** start Linux with the GPU off after the GPU process fails ([#9002](https://github.com/trycua/cua/issues/9002)) ([39c052c](https://github.com/trycua/cua/commit/39c052c4ce6fc3b6f87abc2c4f64f7bcbfd0164e))

## [0.45.10](https://github.com/trycua/cua/compare/cua-spaces-v0.45.9...cua-spaces-v0.45.10) (2026-12-25)


### Performance Improvements

* **cua-cli:** stop loading the system certificates in every command ([#10348](https://github.com/trycua/cua/issues/10348)) ([54508c4](https://github.com/trycua/cua/commit/54508c4e2d0f79311071ee10650dddd7c9dc1bcb))

## [0.45.9](https://github.com/trycua/cua/compare/cua-spaces-v0.45.8...cua-spaces-v0.45.9) (2026-12-25)


### Bug Fixes

* **cua:** defer Lume start metadata until the VM exists ([#10393](https://github.com/trycua/cua/issues/10393)) ([8fd0647](https://github.com/trycua/cua/commit/8fd0647a582631508764f226ae37d8e8a8479495))

## [0.45.8](https://github.com/trycua/cua/compare/cua-spaces-v0.45.7...cua-spaces-v0.45.8) (2026-12-25)


### Bug Fixes

* **sdk:** say "not found" once when a Volume path is missing ([#6276](https://github.com/trycua/cua/issues/6276)) ([e3cd39a](https://github.com/trycua/cua/commit/e3cd39a17f757a3e970202dba876ce303721b8ba))

## [0.45.7](https://github.com/trycua/cua/compare/cua-spaces-v0.45.6...cua-spaces-v0.45.7) (2026-12-25)


### Bug Fixes

* **cua:** secure container starts probe the engine host once, and the RL-rollout guard times cold creates ([#9149](https://github.com/trycua/cua/issues/9149)) ([7f42da4](https://github.com/trycua/cua/commit/7f42da4161e167e36430207ccea0d4be9284438c)), closes [#7624](https://github.com/trycua/cua/issues/7624)

## [0.45.6](https://github.com/trycua/cua/compare/cua-spaces-v0.45.5...cua-spaces-v0.45.6) (2026-12-25)


### Bug Fixes

* **bench:** report peak running count for density runs ([#9922](https://github.com/trycua/cua/issues/9922)) ([c847bdd](https://github.com/trycua/cua/commit/c847bdd0378e9f7032e23066b8b2afb3db34df04))

## [0.45.5](https://github.com/trycua/cua/compare/cua-spaces-v0.45.4...cua-spaces-v0.45.5) (2026-12-25)


### Bug Fixes

* **cua-daemon-core:** cut a long error to fit in a status ([#9203](https://github.com/trycua/cua/issues/9203)) ([41f2453](https://github.com/trycua/cua/commit/41f2453a5d93a39080f6f35cf0d21223403d64a7))

## [0.45.4](https://github.com/trycua/cua/compare/cua-spaces-v0.45.3...cua-spaces-v0.45.4) (2026-12-25)


### Bug Fixes

* **spaces-macos:** bundle cua 0.35.1 in Cua Spaces ([#10347](https://github.com/trycua/cua/issues/10347)) ([3156548](https://github.com/trycua/cua/commit/3156548cee86e9ad18c24a9cb7489913c1d2e822))

## [0.45.3](https://github.com/trycua/cua/compare/cua-spaces-v0.45.2...cua-spaces-v0.45.3) (2026-12-25)


### Bug Fixes

* **cua-vmm:** correct Windows host wording in runtime diagnostics ([#10243](https://github.com/trycua/cua/issues/10243)) ([0ec86d2](https://github.com/trycua/cua/commit/0ec86d245877a4c4b9a640d39db73b7d2bbcf18b))

## [0.45.2](https://github.com/trycua/cua/compare/cua-spaces-v0.45.1...cua-spaces-v0.45.2) (2026-12-25)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.86.0 in Cua Spaces ([#10253](https://github.com/trycua/cua/issues/10253)) ([333aa60](https://github.com/trycua/cua/commit/333aa606dcb1590bdc4acc989d3995ef40108465))

## [0.45.1](https://github.com/trycua/cua/compare/cua-spaces-v0.45.0...cua-spaces-v0.45.1) (2026-12-24)


### Bug Fixes

* **spaces-macos:** bundle cua 0.35.0 in Cua Spaces ([#10323](https://github.com/trycua/cua/issues/10323)) ([9448a04](https://github.com/trycua/cua/commit/9448a04ec525338855d6a042f924f9a64f12978e))

## [0.45.0](https://github.com/trycua/cua/compare/cua-spaces-v0.44.14...cua-spaces-v0.45.0) (2026-12-23)


### ⚠ BREAKING CHANGES

* **cua-driver:** Use browser CDP for pages, click and press_key for gestures, get_desktop_state for display and pointer metadata, and set_agent_cursor for live cursor updates. Migrate Spaces, generated SDK bindings, CLI documentation, and test clients together.

### Features

* **cua-driver:** retire the page stack and consolidate desktop tools ([#10280](https://github.com/trycua/cua/issues/10280)) ([d283957](https://github.com/trycua/cua/commit/d2839575820c9eb8339412f42b1a704d81ee2919))

## [0.44.14](https://github.com/trycua/cua/compare/cua-spaces-v0.44.13...cua-spaces-v0.44.14) (2026-12-23)


### Bug Fixes

* **cua-cli:** clarify which AWS resources receive --tag (CUA-5356) ([#10267](https://github.com/trycua/cua/issues/10267)) ([4b8c778](https://github.com/trycua/cua/commit/4b8c77837acc4cf1922890d20fbbd46e7814ee68)), closes [#8808](https://github.com/trycua/cua/issues/8808)

## [0.44.13](https://github.com/trycua/cua/compare/cua-spaces-v0.44.12...cua-spaces-v0.44.13) (2026-12-23)


### Bug Fixes

* **keyvault:** verify Linux AppImage peers via FUSE mount and bundle pin (CUA-5356) ([#10259](https://github.com/trycua/cua/issues/10259)) ([4cf5e5d](https://github.com/trycua/cua/commit/4cf5e5d46ad7956aba10407a97cf8f5b27dd437f)), closes [#9231](https://github.com/trycua/cua/issues/9231)

## [0.44.12](https://github.com/trycua/cua/compare/cua-spaces-v0.44.11...cua-spaces-v0.44.12) (2026-12-23)


### Bug Fixes

* **cua-vmm:** track, stop, and reap orphaned pasta helpers ([#10237](https://github.com/trycua/cua/issues/10237)) ([c81f596](https://github.com/trycua/cua/commit/c81f5964a2d1607f2ac29edba30c44fc98ffd28c)), closes [#9320](https://github.com/trycua/cua/issues/9320)
* **relay,mesh:** eliminate mesh netmap recomputation stalls and delivery gaps ([#10240](https://github.com/trycua/cua/issues/10240)) ([af4ccfb](https://github.com/trycua/cua/commit/af4ccfb9309918c896e761d7e67f69b453fcda02)), closes [#6041](https://github.com/trycua/cua/issues/6041)

## [0.44.11](https://github.com/trycua/cua/compare/cua-spaces-v0.44.10...cua-spaces-v0.44.11) (2026-12-23)


### Bug Fixes

* **spaces:** list persisted local sandboxes not yet in spaces.json ([#10235](https://github.com/trycua/cua/issues/10235)) ([d3dbcaa](https://github.com/trycua/cua/commit/d3dbcaab0ad56bbd686fcb347a9d84d7c2766888)), closes [#4819](https://github.com/trycua/cua/issues/4819)

## [0.44.10](https://github.com/trycua/cua/compare/cua-spaces-v0.44.9...cua-spaces-v0.44.10) (2026-12-23)


### Bug Fixes

* **spaces,cluster:** resolve locally provided durable Spaces and recover single-host pending state ([#10224](https://github.com/trycua/cua/issues/10224)) ([0ae900d](https://github.com/trycua/cua/commit/0ae900d3151c3d6248b48ae99bb28958e2d772c7)), closes [#6257](https://github.com/trycua/cua/issues/6257)

## [0.44.9](https://github.com/trycua/cua/compare/cua-spaces-v0.44.8...cua-spaces-v0.44.9) (2026-12-23)


### Bug Fixes

* **cua-cli:** exit 4 from cua auth whoami when no session is stored ([#10210](https://github.com/trycua/cua/issues/10210)) ([5ab5050](https://github.com/trycua/cua/commit/5ab5050fec5b831f5b076e9bf8fa5278f8c58bac)), closes [#4705](https://github.com/trycua/cua/issues/4705)
* **spaces:** classify direct hosts as computers and surface host lookup errors ([#10201](https://github.com/trycua/cua/issues/10201)) ([97b11b7](https://github.com/trycua/cua/commit/97b11b76e16bea3952639aefbeb81e6a089504ae))

## [0.44.8](https://github.com/trycua/cua/compare/cua-spaces-v0.44.7...cua-spaces-v0.44.8) (2026-12-23)


### Bug Fixes

* **daemon:** enforce single-instance takeover and stop concurrent launches ([#10196](https://github.com/trycua/cua/issues/10196)) ([be9186d](https://github.com/trycua/cua/commit/be9186dced1c6c61cc287adf025a77daef66e62b))

## [0.44.7](https://github.com/trycua/cua/compare/cua-spaces-v0.44.6...cua-spaces-v0.44.7) (2026-12-23)


### Bug Fixes

* **release:** ship cua-netgw.exe in Windows CLI and Spaces releases ([#10199](https://github.com/trycua/cua/issues/10199)) ([1728ebb](https://github.com/trycua/cua/commit/1728ebb5e6685de18766767e4d0ab2165e6949fb)), closes [#9182](https://github.com/trycua/cua/issues/9182)

## [0.44.6](https://github.com/trycua/cua/compare/cua-spaces-v0.44.5...cua-spaces-v0.44.6) (2026-12-23)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.84.1 in Cua Spaces ([#9846](https://github.com/trycua/cua/issues/9846)) ([db61eee](https://github.com/trycua/cua/commit/db61eeead0ac4980d8a6f0bd8866a942af8d21db))

## [0.44.5](https://github.com/trycua/cua/compare/cua-spaces-v0.44.4...cua-spaces-v0.44.5) (2026-12-23)


### Bug Fixes

* **cua-vmm:** resolve Podman bridge interfaces and preserve probe errors ([#10194](https://github.com/trycua/cua/issues/10194)) ([55c7baf](https://github.com/trycua/cua/commit/55c7baf331d87f823c50291e25ba8cfa8eaae876)), closes [#9643](https://github.com/trycua/cua/issues/9643)

## [0.44.4](https://github.com/trycua/cua/compare/cua-spaces-v0.44.3...cua-spaces-v0.44.4) (2026-12-23)


### Bug Fixes

* **cua-daemon,cua-spaces:** refresh endpoints and re-attach volume/relay on restart ([#10179](https://github.com/trycua/cua/issues/10179)) ([ccfeea9](https://github.com/trycua/cua/commit/ccfeea943b2501302181f83459afe3eb9aa4cde7))

## [0.44.3](https://github.com/trycua/cua/compare/cua-spaces-v0.44.2...cua-spaces-v0.44.3) (2026-12-23)


### Bug Fixes

* **teleport:** deliver all matched site items in one grant use ([#10177](https://github.com/trycua/cua/issues/10177)) ([1a83fdd](https://github.com/trycua/cua/commit/1a83fddc295473f2f871a56fdf171eaa9646c529)), closes [#5717](https://github.com/trycua/cua/issues/5717)

## [0.44.2](https://github.com/trycua/cua/compare/cua-spaces-v0.44.1...cua-spaces-v0.44.2) (2026-12-23)


### Bug Fixes

* **cua-sdk:** pin Node runtime Cargo dependencies with a lockfile ([#10169](https://github.com/trycua/cua/issues/10169)) ([af485b0](https://github.com/trycua/cua/commit/af485b05fdfbd552e6fab1711ef10b5ece315d86)), closes [#5941](https://github.com/trycua/cua/issues/5941)

## [0.44.1](https://github.com/trycua/cua/compare/cua-spaces-v0.44.0...cua-spaces-v0.44.1) (2026-12-22)


### Bug Fixes

* **cua-cli:** enable aws feature in SDK release CLI builds ([#10153](https://github.com/trycua/cua/issues/10153)) ([e2390c6](https://github.com/trycua/cua/commit/e2390c66e95a7ee465784851d3e4045942134f22)), closes [#7911](https://github.com/trycua/cua/issues/7911)

## [0.44.0](https://github.com/trycua/cua/compare/cua-spaces-v0.43.16...cua-spaces-v0.44.0) (2026-12-22)


### ⚠ BREAKING CHANGES

* **cua-driver:** event-driven BrowserState + raw CDP browser tool, remove legacy browser engine ([#9974](https://github.com/trycua/cua/issues/9974))

### Features

* **cua-driver:** event-driven BrowserState + raw CDP browser tool, remove legacy browser engine ([#9974](https://github.com/trycua/cua/issues/9974)) ([f1a0978](https://github.com/trycua/cua/commit/f1a09780fea94d093874b042f4d350a4b752a1d8))


### Bug Fixes

* **cua-host,cua-spaces:** confirm host restarts on configure/resume and align stopped-service UI ([#10144](https://github.com/trycua/cua/issues/10144)) ([ed2fc9f](https://github.com/trycua/cua/commit/ed2fc9f861fa7c8687b941859751e19e84380c72)), closes [#9842](https://github.com/trycua/cua/issues/9842)
* **cua:** allow checkpoint-fork labels and reconcile Lume checkpoint state and gateways ([#10131](https://github.com/trycua/cua/issues/10131)) ([293e387](https://github.com/trycua/cua/commit/293e38765feaeb6a6e31289124fce0396de8a962)), closes [#8258](https://github.com/trycua/cua/issues/8258)

## [0.43.16](https://github.com/trycua/cua/compare/cua-spaces-v0.43.15...cua-spaces-v0.43.16) (2026-12-22)


### Bug Fixes

* **cua-spacesd:** declare no frame reordering in the macOS H.264 SPS ([#10128](https://github.com/trycua/cua/issues/10128)) ([d4daf0c](https://github.com/trycua/cua/commit/d4daf0c8abc7c9ca33d7666fd35b908a1b8af703))
* **cua-vmm:** run macOS guest commands over the gateway's SSH forward ([#10127](https://github.com/trycua/cua/issues/10127)) ([0112373](https://github.com/trycua/cua/commit/011237321e3939d2358e38372faeb19516f5b78d))
* **cua-vmm:** treat CUA_MESH as host infrastructure on non-Linux VM guests ([#10126](https://github.com/trycua/cua/issues/10126)) ([b23104c](https://github.com/trycua/cua/commit/b23104ccf6332d50903eeb05ec14961b8ba53f13)), closes [#8805](https://github.com/trycua/cua/issues/8805)

## [0.43.15](https://github.com/trycua/cua/compare/cua-spaces-v0.43.14...cua-spaces-v0.43.15) (2026-12-22)


### Bug Fixes

* **cua:** preserve Windows guest OS for catalog refs and report full timeout budget ([#10116](https://github.com/trycua/cua/issues/10116)) ([cc7cf81](https://github.com/trycua/cua/commit/cc7cf8140a6ec62b1d72c015ae420189ba2790c6)), closes [#8395](https://github.com/trycua/cua/issues/8395)

## [0.43.14](https://github.com/trycua/cua/compare/cua-spaces-v0.43.13...cua-spaces-v0.43.14) (2026-12-22)


### Bug Fixes

* **cua-cli:** bundle and sign cua-netgw in SDK release archives ([#10114](https://github.com/trycua/cua/issues/10114)) ([247e42e](https://github.com/trycua/cua/commit/247e42e68637dffca6ca75ac35857aea9292d87c)), closes [#7904](https://github.com/trycua/cua/issues/7904)

## [0.43.13](https://github.com/trycua/cua/compare/cua-spaces-v0.43.12...cua-spaces-v0.43.13) (2026-12-22)


### Bug Fixes

* **cua-vmm:** support split-/usr engines in the privileged helper ([#10103](https://github.com/trycua/cua/issues/10103)) ([a9e25c9](https://github.com/trycua/cua/commit/a9e25c9eb03928efb8723e8ebb8c4ced940ddeae)), closes [#8713](https://github.com/trycua/cua/issues/8713)

## [0.43.12](https://github.com/trycua/cua/compare/cua-spaces-v0.43.11...cua-spaces-v0.43.12) (2026-12-22)


### Bug Fixes

* **cua-cluster:** honor cancels while recording job acceptance ([#10078](https://github.com/trycua/cua/issues/10078)) ([47e018b](https://github.com/trycua/cua/commit/47e018b0e031e14f5a50e5c96aa44f0552871b7a))

## [0.43.11](https://github.com/trycua/cua/compare/cua-spaces-v0.43.10...cua-spaces-v0.43.11) (2026-12-22)


### Bug Fixes

* **cua-spacesd:** restore repeated viewer clipboard pastes ([#10083](https://github.com/trycua/cua/issues/10083)) ([adecd24](https://github.com/trycua/cua/commit/adecd24fbb904ebf0426f3504e30840630d57680))

## [0.43.10](https://github.com/trycua/cua/compare/cua-spaces-v0.43.9...cua-spaces-v0.43.10) (2026-12-22)


### Bug Fixes

* **spaces-macos:** bundle cua 0.33.5 in Cua Spaces ([#10058](https://github.com/trycua/cua/issues/10058)) ([dbd171a](https://github.com/trycua/cua/commit/dbd171a9184ec63ffdca7c5f82adf45f89add962))

## [0.43.9](https://github.com/trycua/cua/compare/cua-spaces-v0.43.8...cua-spaces-v0.43.9) (2026-12-22)


### Bug Fixes

* **spaces-macos:** bundle cua 0.33.4 in Cua Spaces ([#10041](https://github.com/trycua/cua/issues/10041)) ([84f6a07](https://github.com/trycua/cua/commit/84f6a071b371befae53683f7d433cc1c58f321cc))

## [0.43.8](https://github.com/trycua/cua/compare/cua-spaces-v0.43.7...cua-spaces-v0.43.8) (2026-12-22)


### Bug Fixes

* **cluster:** let a sleeping NVIDIA GPU sleep through status reports ([#9940](https://github.com/trycua/cua/issues/9940)) ([da1fcf6](https://github.com/trycua/cua/commit/da1fcf607d734f08d49dfe9b54d71ead3966db0d)), closes [#9925](https://github.com/trycua/cua/issues/9925)

## [0.43.7](https://github.com/trycua/cua/compare/cua-spaces-v0.43.6...cua-spaces-v0.43.7) (2026-12-22)


### Bug Fixes

* **deps:** clear npm/pnpm Medium Dependabot alerts ([#10009](https://github.com/trycua/cua/issues/10009)) ([6b0b9b7](https://github.com/trycua/cua/commit/6b0b9b7de168379b3b95150e529f35c3ab7534d0)), closes [#9781](https://github.com/trycua/cua/issues/9781)

## [0.43.6](https://github.com/trycua/cua/compare/cua-spaces-v0.43.5...cua-spaces-v0.43.6) (2026-12-22)


### Bug Fixes

* **spaces-macos:** bundle cua 0.33.2 in Cua Spaces ([#10002](https://github.com/trycua/cua/issues/10002)) ([b200618](https://github.com/trycua/cua/commit/b2006189ff7c2ce16ce3309204165e6b8417b542))

## [0.43.5](https://github.com/trycua/cua/compare/cua-spaces-v0.43.4...cua-spaces-v0.43.5) (2026-12-22)


### Bug Fixes

* **cua-host:** guard unix mode assertions in host unit test for Windows ([#10003](https://github.com/trycua/cua/issues/10003)) ([ab545e4](https://github.com/trycua/cua/commit/ab545e446afd923f2c56ad902bacadb2a3cff0cf))

## [0.43.4](https://github.com/trycua/cua/compare/cua-spaces-v0.43.3...cua-spaces-v0.43.4) (2026-12-22)


### Bug Fixes

* **cua-host:** confirm Windows service restarts with verified-PID exit wait and rollback ([#9993](https://github.com/trycua/cua/issues/9993)) ([2c41069](https://github.com/trycua/cua/commit/2c410692fd7d2a09386de85d80a9337214782429))

## [0.43.3](https://github.com/trycua/cua/compare/cua-spaces-v0.43.2...cua-spaces-v0.43.3) (2026-12-22)


### Bug Fixes

* **spaces-macos:** bundle cua 0.33.1 in Cua Spaces ([#9975](https://github.com/trycua/cua/issues/9975)) ([3c180e4](https://github.com/trycua/cua/commit/3c180e4e311181d10494131c723df0de74c2df5c))

## [0.43.2](https://github.com/trycua/cua/compare/cua-spaces-v0.43.1...cua-spaces-v0.43.2) (2026-12-21)


### Bug Fixes

* **cua:** retire cua-agent package and remove workspace dependencies ([#9806](https://github.com/trycua/cua/issues/9806)) ([8efbf70](https://github.com/trycua/cua/commit/8efbf7065cc2f3a302331cc053cd9aebbef1e4c7))
* **security:** upgrade http-cache-semantics to &gt;=4.3.0 (GHSA-f27v-pv5m-c5g6) ([#9966](https://github.com/trycua/cua/issues/9966)) ([8539d17](https://github.com/trycua/cua/commit/8539d176f2c516a5fea5a45fe752d6295a432124))

## [0.43.1](https://github.com/trycua/cua/compare/cua-spaces-v0.43.0...cua-spaces-v0.43.1) (2026-12-21)


### Bug Fixes

* **spaces-macos:** bundle cua 0.33.0 in Cua Spaces ([#9910](https://github.com/trycua/cua/issues/9910)) ([3873a99](https://github.com/trycua/cua/commit/3873a995209c1c13786c5ea702c26e5fd37fb67d))

## [0.43.0](https://github.com/trycua/cua/compare/cua-spaces-v0.42.0...cua-spaces-v0.43.0) (2026-12-21)


### ⚠ BREAKING CHANGES

* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903))

### Features

* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903)) ([cac33bb](https://github.com/trycua/cua/commit/cac33bb5539dcc09d25b077e517ff92372b89ab2))

## [0.42.0](https://github.com/trycua/cua/compare/cua-spaces-v0.41.79...cua-spaces-v0.42.0) (2026-12-19)


### Features

* **spaces:** prepare installers for cua-spaces CLI and cua-spaces-app GUI ([#9831](https://github.com/trycua/cua/issues/9831)) ([618b5ee](https://github.com/trycua/cua/commit/618b5ee7e4fbf28a22a90fc645048a247b545dc8))

## [0.41.79](https://github.com/trycua/cua/compare/cua-spaces-v0.41.78...cua-spaces-v0.41.79) (2026-12-19)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.28 in Cua Spaces ([#9782](https://github.com/trycua/cua/issues/9782)) ([e0180c4](https://github.com/trycua/cua/commit/e0180c42181de5ec7239e2458e1322f104570a30))
* **spaces-macos:** bundle Cua Driver 0.78.0 in Cua Spaces ([#9637](https://github.com/trycua/cua/issues/9637)) ([040202e](https://github.com/trycua/cua/commit/040202e6f5ce7053bcd77991a141865d216b82f4))

## [0.41.78](https://github.com/trycua/cua/compare/cua-spaces-v0.41.77...cua-spaces-v0.41.78) (2026-12-19)


### Bug Fixes

* **deps:** remediate open High/Critical Dependabot alerts (litellm, dhcp) and clear Medium Python lockfile alerts [CUA-5212] ([#9759](https://github.com/trycua/cua/issues/9759)) ([cbc91d3](https://github.com/trycua/cua/commit/cbc91d3ab2a93b615a37df27f266eb955e5ba1df))

## [0.41.77](https://github.com/trycua/cua/compare/cua-spaces-v0.41.76...cua-spaces-v0.41.77) (2026-12-18)


### Bug Fixes

* **deps:** upgrade vite to close CVE-2026-140097 ([#9754](https://github.com/trycua/cua/issues/9754)) ([e307416](https://github.com/trycua/cua/commit/e3074163fb2cf10deaa868175044567357d36eab))

## [0.41.76](https://github.com/trycua/cua/compare/cua-spaces-v0.41.75...cua-spaces-v0.41.76) (2026-12-14)


### Bug Fixes

* **cua:** keep a stopped Space's network, and start a Space whose network was removed ([#9622](https://github.com/trycua/cua/issues/9622)) ([2f82b8f](https://github.com/trycua/cua/commit/2f82b8f2ff58fed019c5afc3db9de4006f0f5797)), closes [#9621](https://github.com/trycua/cua/issues/9621)

## [0.41.75](https://github.com/trycua/cua/compare/cua-spaces-v0.41.74...cua-spaces-v0.41.75) (2026-12-13)


### Bug Fixes

* **cua:** make the supercomputer skill description valid YAML ([#9576](https://github.com/trycua/cua/issues/9576)) ([b152f07](https://github.com/trycua/cua/commit/b152f071518ac5e58d0d11cac0c5b3b6ddad8811))

## [0.41.74](https://github.com/trycua/cua/compare/cua-spaces-v0.41.73...cua-spaces-v0.41.74) (2026-12-13)


### Bug Fixes

* **cua-volume:** report head counts when the batch replication test times out ([#9540](https://github.com/trycua/cua/issues/9540)) ([a9238b8](https://github.com/trycua/cua/commit/a9238b84ca42e86c2f5416d0655562b545931bf3))

## [0.41.73](https://github.com/trycua/cua/compare/cua-spaces-v0.41.72...cua-spaces-v0.41.73) (2026-12-12)


### Bug Fixes

* **cua:** collect warm-pool images across the macOS runtime switch ([#9486](https://github.com/trycua/cua/issues/9486)) ([f7d4f93](https://github.com/trycua/cua/commit/f7d4f93fd538332cfe9e1f3e362adcf0ab4f0dd5))

## [0.41.72](https://github.com/trycua/cua/compare/cua-spaces-v0.41.71...cua-spaces-v0.41.72) (2026-12-12)


### Bug Fixes

* **cua-cli:** load the relay session for embedded doctor --machine ([#9458](https://github.com/trycua/cua/issues/9458)) ([b7a62f6](https://github.com/trycua/cua/commit/b7a62f6fd4576244b469f26962a12593ca3356b7))

## [0.41.71](https://github.com/trycua/cua/compare/cua-spaces-v0.41.70...cua-spaces-v0.41.71) (2026-12-10)


### Bug Fixes

* **cua-daemon:** wait for the Space's relay row to come online in relay_spaces test ([#9406](https://github.com/trycua/cua/issues/9406)) ([2cbfd89](https://github.com/trycua/cua/commit/2cbfd8935b1456d7d76f20d5edbb77c97e39ee66)), closes [#8039](https://github.com/trycua/cua/issues/8039)

## [0.41.70](https://github.com/trycua/cua/compare/cua-spaces-v0.41.69...cua-spaces-v0.41.70) (2026-12-10)


### Bug Fixes

* **cua:** install the daemon's SIGTERM handler before it publishes daemon.json ([#9396](https://github.com/trycua/cua/issues/9396)) ([1f2d89e](https://github.com/trycua/cua/commit/1f2d89e7774a7bbeec393753203529ecaf4bcfc4))

## [0.41.69](https://github.com/trycua/cua/compare/cua-spaces-v0.41.68...cua-spaces-v0.41.69) (2026-12-10)


### Bug Fixes

* **cua-daemon:** find a runtime provider installed in the same clock tick as the last scan ([#9395](https://github.com/trycua/cua/issues/9395)) ([acd3a21](https://github.com/trycua/cua/commit/acd3a21c5f9fbae8faa8d363f0f90dc5ebe07ad7)), closes [#8025](https://github.com/trycua/cua/issues/8025)

## [0.41.68](https://github.com/trycua/cua/compare/cua-spaces-v0.41.67...cua-spaces-v0.41.68) (2026-12-09)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.19 in Cua Spaces ([#9322](https://github.com/trycua/cua/issues/9322)) ([1a8d147](https://github.com/trycua/cua/commit/1a8d14778732d6a5e7ea8a831a4197ad510a9a5a))

## [0.41.67](https://github.com/trycua/cua/compare/cua-spaces-v0.41.66...cua-spaces-v0.41.67) (2026-12-09)


### Bug Fixes

* **cua-auth:** fall back to Windows DPAPI when Credential Manager refuses writes ([#9312](https://github.com/trycua/cua/issues/9312)) ([651eb0a](https://github.com/trycua/cua/commit/651eb0adfe3591d39092d8d32ace8aac2dfe90a3))

## [0.41.66](https://github.com/trycua/cua/compare/cua-spaces-v0.41.65...cua-spaces-v0.41.66) (2026-12-08)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.73.7 in Cua Spaces ([#9297](https://github.com/trycua/cua/issues/9297)) ([acc0cac](https://github.com/trycua/cua/commit/acc0cac46038a144423292da1791fccf1c9cc0e3))

## [0.41.65](https://github.com/trycua/cua/compare/cua-spaces-v0.41.64...cua-spaces-v0.41.65) (2026-12-08)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.73.6 in Cua Spaces ([#9287](https://github.com/trycua/cua/issues/9287)) ([265e3d7](https://github.com/trycua/cua/commit/265e3d771508e225b652578ca6365d107ef452f6))

## [0.41.64](https://github.com/trycua/cua/compare/cua-spaces-v0.41.63...cua-spaces-v0.41.64) (2026-12-08)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.73.4 in Cua Spaces ([#9282](https://github.com/trycua/cua/issues/9282)) ([20e2b43](https://github.com/trycua/cua/commit/20e2b4352b313998c3f1bb12bc299f01f65192cf))

## [0.41.63](https://github.com/trycua/cua/compare/cua-spaces-v0.41.62...cua-spaces-v0.41.63) (2026-12-08)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.18 in Cua Spaces ([#9274](https://github.com/trycua/cua/issues/9274)) ([c26ce6c](https://github.com/trycua/cua/commit/c26ce6ca7676daae7c8ddaf924894362de347d5c))

## [0.41.62](https://github.com/trycua/cua/compare/cua-spaces-v0.41.61...cua-spaces-v0.41.62) (2026-12-08)


### Bug Fixes

* **cua:** start Windows status helpers without a console window ([#9258](https://github.com/trycua/cua/issues/9258)) ([cb9173e](https://github.com/trycua/cua/commit/cb9173efb4c2bf6e8131df46e69e27be967384fd))

## [0.41.61](https://github.com/trycua/cua/compare/cua-spaces-v0.41.60...cua-spaces-v0.41.61) (2026-12-08)


### Bug Fixes

* **cua-mesh:** a dropped mesh forward's port is closed before forget returns ([#9257](https://github.com/trycua/cua/issues/9257)) ([65e6ee7](https://github.com/trycua/cua/commit/65e6ee76cc9fc1609113b09987468b1c119c2ed9))

## [0.41.60](https://github.com/trycua/cua/compare/cua-spaces-v0.41.59...cua-spaces-v0.41.60) (2026-12-07)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.73.3 in Cua Spaces ([#9243](https://github.com/trycua/cua/issues/9243)) ([f3631ee](https://github.com/trycua/cua/commit/f3631eeb041abf6f48445ad2489cbb36bf78b8b0))

## [0.41.59](https://github.com/trycua/cua/compare/cua-spaces-v0.41.58...cua-spaces-v0.41.59) (2026-12-05)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.16 in Cua Spaces ([#9220](https://github.com/trycua/cua/issues/9220)) ([87591f2](https://github.com/trycua/cua/commit/87591f22d0ca7b1aaa12e388effc103d9bb589ce))

## [0.41.58](https://github.com/trycua/cua/compare/cua-spaces-v0.41.57...cua-spaces-v0.41.58) (2026-12-05)


### Performance Improvements

* **cua-vmm:** ask the engine host what nftables supports once, not on every create ([#9216](https://github.com/trycua/cua/issues/9216)) ([3f3a48a](https://github.com/trycua/cua/commit/3f3a48aa6c7252713f456f7c69c16786ed3bf434))

## [0.41.57](https://github.com/trycua/cua/compare/cua-spaces-v0.41.56...cua-spaces-v0.41.57) (2026-12-05)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.73.1 in Cua Spaces ([#9207](https://github.com/trycua/cua/issues/9207)) ([425ad52](https://github.com/trycua/cua/commit/425ad526dd812ea49e3447dcb2b2136f379aa4d5))

## [0.41.56](https://github.com/trycua/cua/compare/cua-spaces-v0.41.55...cua-spaces-v0.41.56) (2026-12-05)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.15 in Cua Spaces ([#9212](https://github.com/trycua/cua/issues/9212)) ([8137e8d](https://github.com/trycua/cua/commit/8137e8d358ce883ea53c9faf15d8617be4def874))

## [0.41.55](https://github.com/trycua/cua/compare/cua-spaces-v0.41.54...cua-spaces-v0.41.55) (2026-12-05)


### Bug Fixes

* **cua-vmm:** a fork of a memory checkpoint keeps the source's mounts ([#9202](https://github.com/trycua/cua/issues/9202)) ([faddc0f](https://github.com/trycua/cua/commit/faddc0f018c69153da0f01eb3f339f2d3f70fd0d))

## [0.41.54](https://github.com/trycua/cua/compare/cua-spaces-v0.41.53...cua-spaces-v0.41.54) (2026-12-04)


### Bug Fixes

* **spaces:** keep a container Space's files across stop and start, with files: keep | discard ([#9195](https://github.com/trycua/cua/issues/9195)) ([8d05201](https://github.com/trycua/cua/commit/8d052010372eedbc860172c87f88fbd0e81ed13e))

## [0.41.53](https://github.com/trycua/cua/compare/cua-spaces-v0.41.52...cua-spaces-v0.41.53) (2026-12-03)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.73.0 in Cua Spaces ([#9165](https://github.com/trycua/cua/issues/9165)) ([7ed142d](https://github.com/trycua/cua/commit/7ed142dc984db26fe6a0f6ffcb12c678e015c29d))

## [0.41.52](https://github.com/trycua/cua/compare/cua-spaces-v0.41.51...cua-spaces-v0.41.52) (2026-12-03)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.13 in Cua Spaces ([#9166](https://github.com/trycua/cua/issues/9166)) ([9a49284](https://github.com/trycua/cua/commit/9a492848867b4a25f468176e2e231e7485d3bed6))

## [0.41.51](https://github.com/trycua/cua/compare/cua-spaces-v0.41.50...cua-spaces-v0.41.51) (2026-12-03)


### Bug Fixes

* **cua-cli:** read a Space's console log from the engine it runs on ([#9160](https://github.com/trycua/cua/issues/9160)) ([cf2a865](https://github.com/trycua/cua/commit/cf2a865102f89b26aef0674fea1065edbf4b8a91)), closes [#8554](https://github.com/trycua/cua/issues/8554)
* **cua-daemon:** keep a stored Space's sharing and durable name in ListSpaces and GetSpace ([#9156](https://github.com/trycua/cua/issues/9156)) ([a90b656](https://github.com/trycua/cua/commit/a90b65685d5fa200336cc1334374ebe1060f718d)), closes [#8689](https://github.com/trycua/cua/issues/8689)
* **cua-spaces-cluster:** do not dial idle draining direct hosts before the first discovery ([#9158](https://github.com/trycua/cua/issues/9158)) ([ef1df82](https://github.com/trycua/cua/commit/ef1df827417965e6b19930898eb71ba7730f9afa)), closes [#8811](https://github.com/trycua/cua/issues/8811)
* **cua-spaces:** register a relay /m/&lt;id&gt; URL as its own Space ([#9157](https://github.com/trycua/cua/issues/9157)) ([cf2eaa9](https://github.com/trycua/cua/commit/cf2eaa92d6820a087efed0135af007a92ddb791b)), closes [#8688](https://github.com/trycua/cua/issues/8688)
* **cua-vmm:** let the localhost preset reach a host alias inside another tree's subnet ([#9159](https://github.com/trycua/cua/issues/9159)) ([1bef6dc](https://github.com/trycua/cua/commit/1bef6dc9548e9320a938b2a7ca9d4d221b87ede3)), closes [#8551](https://github.com/trycua/cua/issues/8551)

## [0.41.50](https://github.com/trycua/cua/compare/cua-spaces-v0.41.49...cua-spaces-v0.41.50) (2026-12-02)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.12 in Cua Spaces ([#9133](https://github.com/trycua/cua/issues/9133)) ([b8d8a99](https://github.com/trycua/cua/commit/b8d8a9943fdd0449d60e207e1d3487970d083da9))

## [0.41.49](https://github.com/trycua/cua/compare/cua-spaces-v0.41.48...cua-spaces-v0.41.49) (2026-12-02)


### Bug Fixes

* **deps:** patch node-tar and ws CVEs ([#9094](https://github.com/trycua/cua/issues/9094)) ([6dbad6a](https://github.com/trycua/cua/commit/6dbad6affa498d9408eceb1a33bb56f99742a7b2))

## [0.41.48](https://github.com/trycua/cua/compare/cua-spaces-v0.41.47...cua-spaces-v0.41.48) (2026-12-02)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.71.1 in Cua Spaces ([#9067](https://github.com/trycua/cua/issues/9067)) ([52b3e07](https://github.com/trycua/cua/commit/52b3e07842df5c92ccdd48adee21cde167c368b7))

## [0.41.47](https://github.com/trycua/cua/compare/cua-spaces-v0.41.46...cua-spaces-v0.41.47) (2026-12-02)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.71.0 in Cua Spaces ([#9061](https://github.com/trycua/cua/issues/9061)) ([c489d70](https://github.com/trycua/cua/commit/c489d700cbf39d6ebfbaa90707978832df35e716))

## [0.41.46](https://github.com/trycua/cua/compare/cua-spaces-v0.41.45...cua-spaces-v0.41.46) (2026-12-01)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.70.7 in Cua Spaces ([#9040](https://github.com/trycua/cua/issues/9040)) ([ed12f42](https://github.com/trycua/cua/commit/ed12f429d5e2e615bcdf6fe0b5a6079d986bc31a))

## [0.41.45](https://github.com/trycua/cua/compare/cua-spaces-v0.41.44...cua-spaces-v0.41.45) (2026-12-01)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.70.6 in Cua Spaces ([#9024](https://github.com/trycua/cua/issues/9024)) ([3843d43](https://github.com/trycua/cua/commit/3843d43ffb5d5509278fd2df1753215b1950d480))

## [0.41.44](https://github.com/trycua/cua/compare/cua-spaces-v0.41.43...cua-spaces-v0.41.44) (2026-12-01)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.11 in Cua Spaces ([#9014](https://github.com/trycua/cua/issues/9014)) ([870692d](https://github.com/trycua/cua/commit/870692d7bd4f3ac3199d7982aa2dac12b3e04b3d))

## [0.41.43](https://github.com/trycua/cua/compare/cua-spaces-v0.41.42...cua-spaces-v0.41.43) (2026-12-01)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.70.5 in Cua Spaces ([#8953](https://github.com/trycua/cua/issues/8953)) ([ae48261](https://github.com/trycua/cua/commit/ae482616f98007fe9d895b9bdd8a47e580bce7a2))

## [0.41.42](https://github.com/trycua/cua/compare/cua-spaces-v0.41.41...cua-spaces-v0.41.42) (2026-12-01)


### Bug Fixes

* **deps:** bump cross-spawn to 7.1.2 (CVE-2026-137199) ([#8997](https://github.com/trycua/cua/issues/8997)) ([f3d8a3f](https://github.com/trycua/cua/commit/f3d8a3fbb89d0475ae24bdfa70ce6a9bb70155bb))

## [0.41.41](https://github.com/trycua/cua/compare/cua-spaces-v0.41.40...cua-spaces-v0.41.41) (2026-12-01)


### Bug Fixes

* **cua-sdk:** route Spaces media WebSockets through the HTTP proxy ([#8981](https://github.com/trycua/cua/issues/8981)) ([7585f27](https://github.com/trycua/cua/commit/7585f27c84447d683fd3c491693f85fcee185820))

## [0.41.40](https://github.com/trycua/cua/compare/cua-spaces-v0.41.39...cua-spaces-v0.41.40) (2026-12-01)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.9 in Cua Spaces ([#8979](https://github.com/trycua/cua/issues/8979)) ([dc281f1](https://github.com/trycua/cua/commit/dc281f1a3590f0b61f7623bb940826f0f97633c6))

## [0.41.39](https://github.com/trycua/cua/compare/cua-spaces-v0.41.38...cua-spaces-v0.41.39) (2026-12-01)


### Bug Fixes

* **spaces:** release keys the viewer holds on a Space when it loses focus ([#8954](https://github.com/trycua/cua/issues/8954)) ([5fe8e7e](https://github.com/trycua/cua/commit/5fe8e7e631021a3c17dbe225c0ee0ce028256173))

## [0.41.38](https://github.com/trycua/cua/compare/cua-spaces-v0.41.37...cua-spaces-v0.41.38) (2026-12-01)


### Bug Fixes

* **cua-driver:** keep window ids above 2^53 exact over MCP ([#8942](https://github.com/trycua/cua/issues/8942)) ([5b66639](https://github.com/trycua/cua/commit/5b66639230c5d7680707ec24b8515ed272aeb12d))

## [0.41.37](https://github.com/trycua/cua/compare/cua-spaces-v0.41.36...cua-spaces-v0.41.37) (2026-11-30)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.69.2 in Cua Spaces ([#8926](https://github.com/trycua/cua/issues/8926)) ([4931e1c](https://github.com/trycua/cua/commit/4931e1c468831c0bac75d95bfd69d6d09a27c86d))

## [0.41.36](https://github.com/trycua/cua/compare/cua-spaces-v0.41.35...cua-spaces-v0.41.36) (2026-11-30)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.69.0 in Cua Spaces ([#8889](https://github.com/trycua/cua/issues/8889)) ([48cfabf](https://github.com/trycua/cua/commit/48cfabf79af2622fb662f3b4ede189fc0627fd0f))

## [0.41.35](https://github.com/trycua/cua/compare/cua-spaces-v0.41.34...cua-spaces-v0.41.35) (2026-11-29)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.7 in Cua Spaces ([#8886](https://github.com/trycua/cua/issues/8886)) ([56134ff](https://github.com/trycua/cua/commit/56134ff4c9d6719bda46d91ad001e87a8dd828cb))

## [0.41.34](https://github.com/trycua/cua/compare/cua-spaces-v0.41.33...cua-spaces-v0.41.34) (2026-11-29)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.6 in Cua Spaces ([#8881](https://github.com/trycua/cua/issues/8881)) ([d80ab40](https://github.com/trycua/cua/commit/d80ab40a78b3e418760426a74557520316a73e1c))

## [0.41.33](https://github.com/trycua/cua/compare/cua-spaces-v0.41.32...cua-spaces-v0.41.33) (2026-11-29)


### Bug Fixes

* **host:** roll back a first host setup that fails after registering ([#8879](https://github.com/trycua/cua/issues/8879)) ([e6c9f3c](https://github.com/trycua/cua/commit/e6c9f3cee5ae8eaff74909def7b0bad8c1cdc46d))

## [0.41.32](https://github.com/trycua/cua/compare/cua-spaces-v0.41.31...cua-spaces-v0.41.32) (2026-11-29)


### Bug Fixes

* **cli:** warn when the default cua do target is an offline computer ([#8875](https://github.com/trycua/cua/issues/8875)) ([e47323d](https://github.com/trycua/cua/commit/e47323d19076ecb9120900d848860bdf1b7ed8eb))

## [0.41.31](https://github.com/trycua/cua/compare/cua-spaces-v0.41.30...cua-spaces-v0.41.31) (2026-11-29)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.68.1 in Cua Spaces ([#8871](https://github.com/trycua/cua/issues/8871)) ([c4cd5ce](https://github.com/trycua/cua/commit/c4cd5cef8819642f209a1f0073591eea5348d732))

## [0.41.30](https://github.com/trycua/cua/compare/cua-spaces-v0.41.29...cua-spaces-v0.41.30) (2026-11-28)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.68.0 in Cua Spaces ([#8855](https://github.com/trycua/cua/issues/8855)) ([33fe5ee](https://github.com/trycua/cua/commit/33fe5ee108dc209a347303750479d31b048df90a))

## [0.41.29](https://github.com/trycua/cua/compare/cua-spaces-v0.41.28...cua-spaces-v0.41.29) (2026-11-28)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.67.0 in Cua Spaces ([#8852](https://github.com/trycua/cua/issues/8852)) ([bffe5f7](https://github.com/trycua/cua/commit/bffe5f79bec54442d1ecf42168e6d0c914515e88))

## [0.41.28](https://github.com/trycua/cua/compare/cua-spaces-v0.41.27...cua-spaces-v0.41.28) (2026-11-28)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.66.0 in Cua Spaces ([#8843](https://github.com/trycua/cua/issues/8843)) ([ff2cdb5](https://github.com/trycua/cua/commit/ff2cdb555dd551d03a0d72b372d381cf9cc54869))

## [0.41.27](https://github.com/trycua/cua/compare/cua-spaces-v0.41.26...cua-spaces-v0.41.27) (2026-11-28)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.65.0 in Cua Spaces ([#8834](https://github.com/trycua/cua/issues/8834)) ([0463ccd](https://github.com/trycua/cua/commit/0463ccd515be5f99375ef0daca78500238b1ccc2))

## [0.41.26](https://github.com/trycua/cua/compare/cua-spaces-v0.41.25...cua-spaces-v0.41.26) (2026-11-28)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.64.4 in Cua Spaces ([#8829](https://github.com/trycua/cua/issues/8829)) ([3af6fad](https://github.com/trycua/cua/commit/3af6fadb6f3221d739cd66f65801d21143444151))

## [0.41.25](https://github.com/trycua/cua/compare/cua-spaces-v0.41.24...cua-spaces-v0.41.25) (2026-11-28)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.64.3 in Cua Spaces ([#8794](https://github.com/trycua/cua/issues/8794)) ([6d41cd5](https://github.com/trycua/cua/commit/6d41cd58c44de575a79ee2356fd092c76f680e63))

## [0.41.24](https://github.com/trycua/cua/compare/cua-spaces-v0.41.23...cua-spaces-v0.41.24) (2026-11-27)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.5 in Cua Spaces ([#8796](https://github.com/trycua/cua/issues/8796)) ([08dbc32](https://github.com/trycua/cua/commit/08dbc32e911b3258d4992c68167740f0d5ddd6ae))

## [0.41.23](https://github.com/trycua/cua/compare/cua-spaces-v0.41.22...cua-spaces-v0.41.23) (2026-11-27)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.4 in Cua Spaces ([#8790](https://github.com/trycua/cua/issues/8790)) ([ad3a1b5](https://github.com/trycua/cua/commit/ad3a1b574896a15f85303da98b4db9f2f099b767))

## [0.41.22](https://github.com/trycua/cua/compare/cua-spaces-v0.41.21...cua-spaces-v0.41.22) (2026-11-27)


### Bug Fixes

* **cua-agent-setup,cua-volume:** finish the Windows CI lane (CUA-4556) ([#8789](https://github.com/trycua/cua/issues/8789)) ([259a950](https://github.com/trycua/cua/commit/259a950c267f67f37022539d8c2283def0bd307d))

## [0.41.21](https://github.com/trycua/cua/compare/cua-spaces-v0.41.20...cua-spaces-v0.41.21) (2026-11-27)


### Bug Fixes

* **ci:** clear the Windows test failures and show every failure in one run ([#8780](https://github.com/trycua/cua/issues/8780)) ([9aaed68](https://github.com/trycua/cua/commit/9aaed68f618d01ed7ab0080362adeef34e15cea5))

## [0.41.20](https://github.com/trycua/cua/compare/cua-spaces-v0.41.19...cua-spaces-v0.41.20) (2026-11-27)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.64.1 in Cua Spaces ([#8772](https://github.com/trycua/cua/issues/8772)) ([1b3fd2c](https://github.com/trycua/cua/commit/1b3fd2c7746d63a9dfb8f731cabfd5ccfc7c2259))

## [0.41.19](https://github.com/trycua/cua/compare/cua-spaces-v0.41.18...cua-spaces-v0.41.19) (2026-11-27)


### Bug Fixes

* **cua-volume:** a write waits for a holder whose link is briefly down ([#8777](https://github.com/trycua/cua/issues/8777)) ([ebc4848](https://github.com/trycua/cua/commit/ebc48482f12e27a395dcc87491ef39df60cb69c8))

## [0.41.18](https://github.com/trycua/cua/compare/cua-spaces-v0.41.17...cua-spaces-v0.41.18) (2026-11-27)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.2 in Cua Spaces ([#8771](https://github.com/trycua/cua/issues/8771)) ([4d6e614](https://github.com/trycua/cua/commit/4d6e614ea15f42c7c5f2ac6405d05c79ce2a1e30))

## [0.41.17](https://github.com/trycua/cua/compare/cua-spaces-v0.41.16...cua-spaces-v0.41.17) (2026-11-27)


### Bug Fixes

* **ci:** make the cua SDK workflow finish and pass on main ([#8765](https://github.com/trycua/cua/issues/8765)) ([16dc4e3](https://github.com/trycua/cua/commit/16dc4e377940baf38ce6ee5606478103eba8c5fd))
* **spaces-macos:** bundle Cua Driver 0.63.3 in Cua Spaces ([#8766](https://github.com/trycua/cua/issues/8766)) ([837f6a0](https://github.com/trycua/cua/commit/837f6a0383ad898c4ec1a8e36eab1005076b7cc9))

## [0.41.16](https://github.com/trycua/cua/compare/cua-spaces-v0.41.15...cua-spaces-v0.41.16) (2026-11-26)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.63.2 in Cua Spaces ([#8754](https://github.com/trycua/cua/issues/8754)) ([d7d802c](https://github.com/trycua/cua/commit/d7d802c0add409b92900a8c579392ba39a45b96f))

## [0.41.15](https://github.com/trycua/cua/compare/cua-spaces-v0.41.14...cua-spaces-v0.41.15) (2026-11-26)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.63.1 in Cua Spaces ([#8747](https://github.com/trycua/cua/issues/8747)) ([4778285](https://github.com/trycua/cua/commit/477828576ccc401b0000e76a9ffa600a5936f4ec))

## [0.41.14](https://github.com/trycua/cua/compare/cua-spaces-v0.41.13...cua-spaces-v0.41.14) (2026-11-26)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.1 in Cua Spaces ([#8720](https://github.com/trycua/cua/issues/8720)) ([f7bd585](https://github.com/trycua/cua/commit/f7bd58569341fea3d9465d067c4be484fecf0445))

## [0.41.13](https://github.com/trycua/cua/compare/cua-spaces-v0.41.12...cua-spaces-v0.41.13) (2026-11-25)


### Performance Improvements

* **cua-sdk:** link the cua SDK release binaries with fat LTO to slow PyPI project growth ([#8715](https://github.com/trycua/cua/issues/8715)) ([53a43ed](https://github.com/trycua/cua/commit/53a43edb4e3b0b194d1f139e7ef942009eea935b))

## [0.41.12](https://github.com/trycua/cua/compare/cua-spaces-v0.41.11...cua-spaces-v0.41.12) (2026-11-25)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.62.1 in Cua Spaces ([#8702](https://github.com/trycua/cua/issues/8702)) ([0275586](https://github.com/trycua/cua/commit/027558667e819bcfe68ba475ac01d6b101ef3f3e))

## [0.41.11](https://github.com/trycua/cua/compare/cua-spaces-v0.41.10...cua-spaces-v0.41.11) (2026-11-24)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.62.0 in Cua Spaces ([#8695](https://github.com/trycua/cua/issues/8695)) ([f8dee46](https://github.com/trycua/cua/commit/f8dee467fcc1d257467b880b0fc1586ba4a637a6))

## [0.41.10](https://github.com/trycua/cua/compare/cua-spaces-v0.41.9...cua-spaces-v0.41.10) (2026-11-24)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.61.3 in Cua Spaces ([#8670](https://github.com/trycua/cua/issues/8670)) ([d534dfe](https://github.com/trycua/cua/commit/d534dfea8d6946cd9f82caf73a8c33a6e7713a06))

## [0.41.9](https://github.com/trycua/cua/compare/cua-spaces-v0.41.8...cua-spaces-v0.41.9) (2026-11-24)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.61.2 in Cua Spaces ([#8629](https://github.com/trycua/cua/issues/8629)) ([caf56ab](https://github.com/trycua/cua/commit/caf56ab239721d104a2973bd6f023a5b98f9a71a))

## [0.41.8](https://github.com/trycua/cua/compare/cua-spaces-v0.41.7...cua-spaces-v0.41.8) (2026-11-23)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.59.5 in Cua Spaces ([#8597](https://github.com/trycua/cua/issues/8597)) ([feec864](https://github.com/trycua/cua/commit/feec8645d22acef0ec430a2349c71a81ab54cd41))

## [0.41.7](https://github.com/trycua/cua/compare/cua-spaces-v0.41.6...cua-spaces-v0.41.7) (2026-11-23)


### Bug Fixes

* **cua-driver,spaces-macos:** give the + route in the macOS permission guides ([#8572](https://github.com/trycua/cua/issues/8572)) ([c7ed4ad](https://github.com/trycua/cua/commit/c7ed4ad7e3ae949123090c71869c097ba1daf6e3))
* **spaces-macos:** bundle Cua Driver 0.59.4 in Cua Spaces ([#8580](https://github.com/trycua/cua/issues/8580)) ([33f12a5](https://github.com/trycua/cua/commit/33f12a596fb4c9234dbf1ddd8484b6e874e1af61))

## [0.41.6](https://github.com/trycua/cua/compare/cua-spaces-v0.41.5...cua-spaces-v0.41.6) (2026-11-23)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.59.3 in Cua Spaces ([#8559](https://github.com/trycua/cua/issues/8559)) ([877e183](https://github.com/trycua/cua/commit/877e183635331340dfd654753e32fffa557ae678))

## [0.41.5](https://github.com/trycua/cua/compare/cua-spaces-v0.41.4...cua-spaces-v0.41.5) (2026-11-22)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.59.1 in Cua Spaces ([#8541](https://github.com/trycua/cua/issues/8541)) ([05229a4](https://github.com/trycua/cua/commit/05229a4171a61091d7f2a7dbf24d98fa49b7b318))

## [0.41.4](https://github.com/trycua/cua/compare/cua-spaces-v0.41.3...cua-spaces-v0.41.4) (2026-11-22)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.58.1 in Cua Spaces ([#8528](https://github.com/trycua/cua/issues/8528)) ([9d699c7](https://github.com/trycua/cua/commit/9d699c7b99b096505f240d84764b1cb985ed4287))

## [0.41.3](https://github.com/trycua/cua/compare/cua-spaces-v0.41.2...cua-spaces-v0.41.3) (2026-11-22)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.57.0 in Cua Spaces ([#8486](https://github.com/trycua/cua/issues/8486)) ([0e505e0](https://github.com/trycua/cua/commit/0e505e0064fe24e339fab071b30ea3f0841b5af6))

## [0.41.2](https://github.com/trycua/cua/compare/cua-spaces-v0.41.1...cua-spaces-v0.41.2) (2026-11-21)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.56.4 in Cua Spaces ([#8452](https://github.com/trycua/cua/issues/8452)) ([b648172](https://github.com/trycua/cua/commit/b648172831009e86f23953ff74ed228eeb91f1de))

## [0.41.1](https://github.com/trycua/cua/compare/cua-spaces-v0.41.0...cua-spaces-v0.41.1) (2026-11-21)


### Bug Fixes

* **spaces-macos:** bundle cua 0.31.0 in Cua Spaces ([#8429](https://github.com/trycua/cua/issues/8429)) ([2d13206](https://github.com/trycua/cua/commit/2d13206b04fad486cc9a4ebf8ae576da0abc67ef))

## [0.41.0](https://github.com/trycua/cua/compare/cua-spaces-v0.40.2...cua-spaces-v0.41.0) (2026-11-21)


### Features

* **cua-vmm:** Linux runtime in a Hyper-V VM on Windows without WSL 2 ([#8417](https://github.com/trycua/cua/issues/8417)) ([e1209b5](https://github.com/trycua/cua/commit/e1209b5ac48ac6ed9890871965b49150544e9b88))

## [0.40.2](https://github.com/trycua/cua/compare/cua-spaces-v0.40.1...cua-spaces-v0.40.2) (2026-11-21)


### Bug Fixes

* **cua-vmm:** pin runtime-gvisor 0.1.0-rc2 (the amd64 disk boots on Hyper-V) ([#8414](https://github.com/trycua/cua/issues/8414)) ([37123d2](https://github.com/trycua/cua/commit/37123d250f351fb03ea03c6adfb53ec7492f0237))

## [0.40.1](https://github.com/trycua/cua/compare/cua-spaces-v0.40.0...cua-spaces-v0.40.1) (2026-11-21)


### Bug Fixes

* **spaces-macos:** bundle cua 0.30.0 in Cua Spaces ([#8406](https://github.com/trycua/cua/issues/8406)) ([a23ea76](https://github.com/trycua/cua/commit/a23ea760c327712f91f05ad7bfb67d8357d2b5cd))

## [0.40.0](https://github.com/trycua/cua/compare/cua-spaces-v0.39.11...cua-spaces-v0.40.0) (2026-11-20)


### Features

* **spaces:** send Super from the right ⌘ to Linux and Windows Spaces ([#8236](https://github.com/trycua/cua/issues/8236)) ([711bb76](https://github.com/trycua/cua/commit/711bb769f2a6162e723257b878d76a218877ebd2))

## [0.39.11](https://github.com/trycua/cua/compare/cua-spaces-v0.39.10...cua-spaces-v0.39.11) (2026-11-20)


### Bug Fixes

* **spaces-macos:** bundle cua 0.29.4 in Cua Spaces ([#8390](https://github.com/trycua/cua/issues/8390)) ([bc01f8b](https://github.com/trycua/cua/commit/bc01f8b2110d82e3e778fc085137b3cd14d2a61f))

## [0.39.10](https://github.com/trycua/cua/compare/cua-spaces-v0.39.9...cua-spaces-v0.39.10) (2026-11-20)


### Bug Fixes

* **spaces:** Windows sets up WSL 2 in one step; Docker Desktop is never offered ([#8246](https://github.com/trycua/cua/issues/8246)) ([d9b030a](https://github.com/trycua/cua/commit/d9b030a10d4b2e95e627bde6c2066af4383f9afb))

## [0.39.9](https://github.com/trycua/cua/compare/cua-spaces-v0.39.8...cua-spaces-v0.39.9) (2026-11-20)


### Bug Fixes

* **cua-host:** set the Windows host up over SSH, and say when nothing will start it after a restart ([#8274](https://github.com/trycua/cua/issues/8274)) ([3770bdb](https://github.com/trycua/cua/commit/3770bdb67a2638b3b6f0b64c112e7f51ccb77312))

## [0.39.8](https://github.com/trycua/cua/compare/cua-spaces-v0.39.7...cua-spaces-v0.39.8) (2026-11-20)


### Bug Fixes

* **spaces-macos:** bundle cua 0.29.3 in Cua Spaces ([#8341](https://github.com/trycua/cua/issues/8341)) ([a77c6b4](https://github.com/trycua/cua/commit/a77c6b454605548ac10b365f87ada1b9fbb998e8))

## [0.39.7](https://github.com/trycua/cua/compare/cua-spaces-v0.39.6...cua-spaces-v0.39.7) (2026-11-20)


### Bug Fixes

* **deps:** python security bumps (Twisted, pypdf, filelock, virtualenv, litellm, transformers, pyasn1, GitPython, fsspec, joserfc, black, langgraph-sdk) ([#8312](https://github.com/trycua/cua/issues/8312)) ([ee59258](https://github.com/trycua/cua/commit/ee592588b4a6ff6fc8ea929a4354dcb62c64076f))

## [0.39.6](https://github.com/trycua/cua/compare/cua-spaces-v0.39.5...cua-spaces-v0.39.6) (2026-11-20)


### Bug Fixes

* **deps:** js security bumps (52 Dependabot alerts) ([#8313](https://github.com/trycua/cua/issues/8313)) ([38d718e](https://github.com/trycua/cua/commit/38d718e66565ec7a4490ff9dd63caee39ff157a2))

## [0.39.5](https://github.com/trycua/cua/compare/cua-spaces-v0.39.4...cua-spaces-v0.39.5) (2026-11-20)


### Bug Fixes

* **deps:** bump Playwright to 1.65.1 (Chromium 159, CVE-2026-130959) ([#8321](https://github.com/trycua/cua/issues/8321)) ([7dcd4a9](https://github.com/trycua/cua/commit/7dcd4a9e86e04f3d15308762ee0e2f7f52ac632d))

## [0.39.4](https://github.com/trycua/cua/compare/cua-spaces-v0.39.3...cua-spaces-v0.39.4) (2026-11-20)


### Bug Fixes

* **deps:** bump undici to patched versions (39 Dependabot alerts) ([#8311](https://github.com/trycua/cua/issues/8311)) ([3b44583](https://github.com/trycua/cua/commit/3b445836f13f768ba629441db4fdb5c6536578c4))

## [0.39.3](https://github.com/trycua/cua/compare/cua-spaces-v0.39.2...cua-spaces-v0.39.3) (2026-11-20)


### Bug Fixes

* **deps:** bump aiohttp to 3.14.5 (44 Dependabot alerts) ([#8309](https://github.com/trycua/cua/issues/8309)) ([006c897](https://github.com/trycua/cua/commit/006c897412aef0820e43a67beab8fe262a4a9886))

## [0.39.2](https://github.com/trycua/cua/compare/cua-spaces-v0.39.1...cua-spaces-v0.39.2) (2026-11-20)


### Bug Fixes

* **spaces-macos:** bundle cua 0.29.0 in Cua Spaces ([#8267](https://github.com/trycua/cua/issues/8267)) ([8ab798a](https://github.com/trycua/cua/commit/8ab798aad99ddda207a01070192143260be6126f))

## [0.39.1](https://github.com/trycua/cua/compare/cua-spaces-v0.39.0...cua-spaces-v0.39.1) (2026-11-20)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.55.0 in Cua Spaces ([#8272](https://github.com/trycua/cua/issues/8272)) ([f376e91](https://github.com/trycua/cua/commit/f376e91748ee9898e765e2debb09440681e5b2fa))

## [0.39.0](https://github.com/trycua/cua/compare/cua-spaces-v0.38.19...cua-spaces-v0.39.0) (2026-11-20)


### Features

* **spaces:** stream direct Spaces over the advertised QUIC media endpoint ([#8083](https://github.com/trycua/cua/issues/8083)) ([ecde561](https://github.com/trycua/cua/commit/ecde5618f7d20cff7fb66a6c2ce0dba16a473c55))

## [0.38.19](https://github.com/trycua/cua/compare/cua-spaces-v0.38.18...cua-spaces-v0.38.19) (2026-11-19)


### Bug Fixes

* **spaces-macos:** bundle cua 0.28.6 in Cua Spaces ([#8256](https://github.com/trycua/cua/issues/8256)) ([894a6d7](https://github.com/trycua/cua/commit/894a6d70dc975e0dea4af2924f68ee2da70f2c86))

## [0.38.18](https://github.com/trycua/cua/compare/cua-spaces-v0.38.17...cua-spaces-v0.38.18) (2026-11-19)


### Bug Fixes

* **spaces:** serve the loopback control server on Windows and Linux so open_space_viewer works ([#8255](https://github.com/trycua/cua/issues/8255)) ([7b7fb01](https://github.com/trycua/cua/commit/7b7fb01f05ce470847980f08570df84286f9c8ef)), closes [#8254](https://github.com/trycua/cua/issues/8254)

## [0.38.17](https://github.com/trycua/cua/compare/cua-spaces-v0.38.16...cua-spaces-v0.38.17) (2026-11-19)


### Bug Fixes

* **cua-vmm:** wait for a starting container engine, name and retry its failed pings ([#8241](https://github.com/trycua/cua/issues/8241)) ([fd4e019](https://github.com/trycua/cua/commit/fd4e01991b42350dc8cf0e807c9f211ada44e0bd))
* **spaces-macos:** bundle cua 0.28.5 in Cua Spaces ([#8232](https://github.com/trycua/cua/issues/8232)) ([1cc9693](https://github.com/trycua/cua/commit/1cc96937190e2a8f490c0b53b47c279120ff13dd))

## [0.38.16](https://github.com/trycua/cua/compare/cua-spaces-v0.38.15...cua-spaces-v0.38.16) (2026-11-19)


### Bug Fixes

* **spaces:** deliver agent messages once ([#8218](https://github.com/trycua/cua/issues/8218)) ([a88ded9](https://github.com/trycua/cua/commit/a88ded951c5e66285bc788b75fddc1c1cdff5eb0))

## [0.38.15](https://github.com/trycua/cua/compare/cua-spaces-v0.38.14...cua-spaces-v0.38.15) (2026-11-19)


### Bug Fixes

* **spaces-macos:** bundle cua 0.28.4 in Cua Spaces ([#8217](https://github.com/trycua/cua/issues/8217)) ([261871e](https://github.com/trycua/cua/commit/261871e28526da412b9d6ef3a6dfab8da51cbb0b))

## [0.38.14](https://github.com/trycua/cua/compare/cua-spaces-v0.38.13...cua-spaces-v0.38.14) (2026-11-19)


### Bug Fixes

* **spaces:** send the Mac clipboard on paste in the native viewer ([#8145](https://github.com/trycua/cua/issues/8145)) ([54312cf](https://github.com/trycua/cua/commit/54312cfce862d13a57f0c28851bd399e261c8e70))

## [0.38.13](https://github.com/trycua/cua/compare/cua-spaces-v0.38.12...cua-spaces-v0.38.13) (2026-11-18)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.54.0 in Cua Spaces ([#8183](https://github.com/trycua/cua/issues/8183)) ([cbb9b73](https://github.com/trycua/cua/commit/cbb9b73d691fc32149b0ba0eb0d3208a6266fdd1))

## [0.38.12](https://github.com/trycua/cua/compare/cua-spaces-v0.38.11...cua-spaces-v0.38.12) (2026-11-18)


### Bug Fixes

* **spaces-macos:** bundle cua 0.28.3 in Cua Spaces ([#8186](https://github.com/trycua/cua/issues/8186)) ([27893d9](https://github.com/trycua/cua/commit/27893d90134bb1609593c07edd7caace056b5a9c))

## [0.38.11](https://github.com/trycua/cua/compare/cua-spaces-v0.38.10...cua-spaces-v0.38.11) (2026-11-18)


### Bug Fixes

* **cua-spacesd:** probe hardware encoders off the GetCapabilities path ([#8161](https://github.com/trycua/cua/issues/8161)) ([9346cab](https://github.com/trycua/cua/commit/9346cabc2e0614a2ec9d9b629ab0db39b44db4bb))

## [0.38.10](https://github.com/trycua/cua/compare/cua-spaces-v0.38.9...cua-spaces-v0.38.10) (2026-11-18)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.53.2 in Cua Spaces ([#8140](https://github.com/trycua/cua/issues/8140)) ([e61a014](https://github.com/trycua/cua/commit/e61a014040bfdad19dff7e438409835b26dc9e81))

## [0.38.9](https://github.com/trycua/cua/compare/cua-spaces-v0.38.8...cua-spaces-v0.38.9) (2026-11-17)


### Bug Fixes

* **spaces-macos:** bundle cua 0.28.2 in Cua Spaces ([#8061](https://github.com/trycua/cua/issues/8061)) ([4bd7c86](https://github.com/trycua/cua/commit/4bd7c8616698f83fe4618307cb1a5ee65a6da6b3))

## [0.38.8](https://github.com/trycua/cua/compare/cua-spaces-v0.38.7...cua-spaces-v0.38.8) (2026-11-17)


### Bug Fixes

* **packaging:** ship LICENSE files in Python distributions ([#8056](https://github.com/trycua/cua/issues/8056)) ([be4ba4b](https://github.com/trycua/cua/commit/be4ba4ba8250e127aebc053b6450eb57710f40d5))

## [0.38.7](https://github.com/trycua/cua/compare/cua-spaces-v0.38.6...cua-spaces-v0.38.7) (2026-11-17)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.53.0 in Cua Spaces ([#8049](https://github.com/trycua/cua/issues/8049)) ([01e8aa8](https://github.com/trycua/cua/commit/01e8aa87b3cd070f000714a3e2481b93d2bf1302))

## [0.38.6](https://github.com/trycua/cua/compare/cua-spaces-v0.38.5...cua-spaces-v0.38.6) (2026-11-17)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.52.13 in Cua Spaces ([#8032](https://github.com/trycua/cua/issues/8032)) ([e5965ea](https://github.com/trycua/cua/commit/e5965ea2a053678def40ca2808f0bd59ff9a0a1e))

## [0.38.5](https://github.com/trycua/cua/compare/cua-spaces-v0.38.4...cua-spaces-v0.38.5) (2026-11-17)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.52.11 in Cua Spaces ([#7976](https://github.com/trycua/cua/issues/7976)) ([949e46c](https://github.com/trycua/cua/commit/949e46cafe07fada77954c8e2d6fbbece1708e8d))

## [0.38.4](https://github.com/trycua/cua/compare/cua-spaces-v0.38.3...cua-spaces-v0.38.4) (2026-11-17)


### Bug Fixes

* **spaces-macos:** bundle cua 0.28.1 in Cua Spaces ([#8017](https://github.com/trycua/cua/issues/8017)) ([a1c495f](https://github.com/trycua/cua/commit/a1c495f2572e7d1d55d7493428dd80a059b75e84))

## [0.38.3](https://github.com/trycua/cua/compare/cua-spaces-v0.38.2...cua-spaces-v0.38.3) (2026-11-17)


### Bug Fixes

* **spaces:** keep a deleted prepared agent home removed ([#7979](https://github.com/trycua/cua/issues/7979)) ([59debb5](https://github.com/trycua/cua/commit/59debb541b94da819fb94869a3cabdec2f7f08b7))

## [0.38.2](https://github.com/trycua/cua/compare/cua-spaces-v0.38.1...cua-spaces-v0.38.2) (2026-11-17)


### Bug Fixes

* **spaces:** a create's Making line names its step before its bytes ([#6975](https://github.com/trycua/cua/issues/6975)) ([bff492d](https://github.com/trycua/cua/commit/bff492d0b8508462477229ec5ee29336382ea064))

## [0.38.1](https://github.com/trycua/cua/compare/cua-spaces-v0.38.0...cua-spaces-v0.38.1) (2026-11-17)


### Bug Fixes

* **spaces-macos:** bundle cua 0.28.0 in Cua Spaces ([#7994](https://github.com/trycua/cua/issues/7994)) ([e33d480](https://github.com/trycua/cua/commit/e33d480699974f6dc029b00077165f324c237bfe))
* **spaces-macos:** the app comes to the front when the browser confirms the sign-in ([#6974](https://github.com/trycua/cua/issues/6974)) ([d67ddfd](https://github.com/trycua/cua/commit/d67ddfd6ffea9bb62155bff689460940186d97b3))
* **spaces-macos:** the Local Network step waits on macOS's prompt when it is already open ([#6972](https://github.com/trycua/cua/issues/6972)) ([d2ceafb](https://github.com/trycua/cua/commit/d2ceafb1caa2e0cc2f2c6dc940c5612e7e6d5037))

## [0.38.0](https://github.com/trycua/cua/compare/cua-spaces-v0.37.2...cua-spaces-v0.38.0) (2026-11-16)


### Features

* **cua-spaces:** eject the installer disk image after a drag install ([#4567](https://github.com/trycua/cua/issues/4567)) ([baf720c](https://github.com/trycua/cua/commit/baf720c2bf06da59bc938a4c331c00d496d7db93))


### Bug Fixes

* **spaces:** the Space's viewer waits for its first picture only while the window can be seen ([#6973](https://github.com/trycua/cua/issues/6973)) ([05fece5](https://github.com/trycua/cua/commit/05fece5da50377802b840621e1b782cbf433b22e))

## [0.37.2](https://github.com/trycua/cua/compare/cua-spaces-v0.37.1...cua-spaces-v0.37.2) (2026-11-16)


### Bug Fixes

* **cua-cli:** say containers accept --network none under the Secure default ([#7990](https://github.com/trycua/cua/issues/7990)) ([3a0b44f](https://github.com/trycua/cua/commit/3a0b44fc40504ed146ff98dc06ced0d767d936b0))
* **cua-sdk:** check image-pull free space on the engine's data root ([#7989](https://github.com/trycua/cua/issues/7989)) ([0efaeeb](https://github.com/trycua/cua/commit/0efaeeb15e4e0324c417c45ed9a31f0d9b802414))

## [0.37.1](https://github.com/trycua/cua/compare/cua-spaces-v0.37.0...cua-spaces-v0.37.1) (2026-11-16)


### Bug Fixes

* **cua-sdk:** keep HTTP MCP reply waits cancellable ([#7980](https://github.com/trycua/cua/issues/7980)) ([d735f38](https://github.com/trycua/cua/commit/d735f383d43a2abecc100c08be23c4540f4cba95))

## [0.37.0](https://github.com/trycua/cua/compare/cua-spaces-v0.36.27...cua-spaces-v0.37.0) (2026-11-16)


### Features

* **spaces:** delete one or all notifications, and prune old read ones ([#7396](https://github.com/trycua/cua/issues/7396)) ([5fe2ca9](https://github.com/trycua/cua/commit/5fe2ca9a4715469a467c65e04ce7ca0a7b44a64d))


### Bug Fixes

* **agents:** install Hermes dependencies in macOS spaces ([#7978](https://github.com/trycua/cua/issues/7978)) ([a090ad5](https://github.com/trycua/cua/commit/a090ad5f5e7f3333b0c5649ff96ea1e34c607ac5))
* **cua-spaces:** compile with reduced feature sets ([#4846](https://github.com/trycua/cua/issues/4846)) ([c871171](https://github.com/trycua/cua/commit/c8711718ebc2f4aad364caf3daed74631deab5fa))

## [0.36.27](https://github.com/trycua/cua/compare/cua-spaces-v0.36.26...cua-spaces-v0.36.27) (2026-11-16)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.52.7 in Cua Spaces ([#7960](https://github.com/trycua/cua/issues/7960)) ([c3a48c0](https://github.com/trycua/cua/commit/c3a48c0e77486092c69e6672aaa816b0924fec5c))

## [0.36.26](https://github.com/trycua/cua/compare/cua-spaces-v0.36.25...cua-spaces-v0.36.26) (2026-11-16)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.52.6 in Cua Spaces ([#7935](https://github.com/trycua/cua/issues/7935)) ([f286d94](https://github.com/trycua/cua/commit/f286d941554013976febc1db671028eede8c1f6a))

## [0.36.25](https://github.com/trycua/cua/compare/cua-spaces-v0.36.24...cua-spaces-v0.36.25) (2026-11-16)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.52.4 in Cua Spaces ([#7898](https://github.com/trycua/cua/issues/7898)) ([133259a](https://github.com/trycua/cua/commit/133259a34f926d3e294e0399e9901b69f240a830))

## [0.36.24](https://github.com/trycua/cua/compare/cua-spaces-v0.36.23...cua-spaces-v0.36.24) (2026-11-16)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.52.1 in Cua Spaces ([#7846](https://github.com/trycua/cua/issues/7846)) ([2e00a14](https://github.com/trycua/cua/commit/2e00a1463f8c70b021fe3cac381ca7ed42105cae))

## [0.36.23](https://github.com/trycua/cua/compare/cua-spaces-v0.36.22...cua-spaces-v0.36.23) (2026-11-15)


### Bug Fixes

* **spaces-macos:** bundle cua 0.27.7 in Cua Spaces ([#7878](https://github.com/trycua/cua/issues/7878)) ([a0d7c5a](https://github.com/trycua/cua/commit/a0d7c5ad8d8ef612c17d97ae3e67a0a3c107d09f))

## [0.36.22](https://github.com/trycua/cua/compare/cua-spaces-v0.36.21...cua-spaces-v0.36.22) (2026-11-15)


### Bug Fixes

* **cua-daemon:** name a digest-pinned Lume image's digest once and check what Lume pulled ([#7868](https://github.com/trycua/cua/issues/7868)) ([b729604](https://github.com/trycua/cua/commit/b729604b0fab2a926ea47603784e78938e8c7702))

## [0.36.21](https://github.com/trycua/cua/compare/cua-spaces-v0.36.20...cua-spaces-v0.36.21) (2026-11-15)


### Bug Fixes

* **cua-cli:** two fixes re-landed from [#6199](https://github.com/trycua/cua/issues/6199) and [#6230](https://github.com/trycua/cua/issues/6230) ([#7864](https://github.com/trycua/cua/issues/7864)) ([a49f60a](https://github.com/trycua/cua/commit/a49f60ae8a106735e2568f9f54594e830c2af816))
* **spaces:** pass saved custom endpoints to persistent agents ([#7417](https://github.com/trycua/cua/issues/7417)) ([7b3a88d](https://github.com/trycua/cua/commit/7b3a88d6752a039cd077510ce02cd98591c8e23b))

## [0.36.20](https://github.com/trycua/cua/compare/cua-spaces-v0.36.19...cua-spaces-v0.36.20) (2026-11-15)


### Bug Fixes

* **teleport:** copy browser databases data-only (macOS 27 EPERM) ([#4844](https://github.com/trycua/cua/issues/4844)) ([b1632d3](https://github.com/trycua/cua/commit/b1632d30af832a7572288007bca63a34842f4da7))

## [0.36.19](https://github.com/trycua/cua/compare/cua-spaces-v0.36.18...cua-spaces-v0.36.19) (2026-11-15)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.51.5 in Cua Spaces ([#7807](https://github.com/trycua/cua/issues/7807)) ([a72f9bb](https://github.com/trycua/cua/commit/a72f9bb99535f80c93a4fb6afa1981765505ac29))

## [0.36.18](https://github.com/trycua/cua/compare/cua-spaces-v0.36.17...cua-spaces-v0.36.18) (2026-11-15)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.51.0 in Cua Spaces ([#7794](https://github.com/trycua/cua/issues/7794)) ([3af1df3](https://github.com/trycua/cua/commit/3af1df338fda5f52f16834817380a85db9ac9fb5))

## [0.36.17](https://github.com/trycua/cua/compare/cua-spaces-v0.36.16...cua-spaces-v0.36.17) (2026-11-15)


### Bug Fixes

* **spaces-macos:** bundle cua 0.27.5 in Cua Spaces ([#7779](https://github.com/trycua/cua/issues/7779)) ([5a50806](https://github.com/trycua/cua/commit/5a5080666b7149105ac4232f9b103208f5f61132))

## [0.36.16](https://github.com/trycua/cua/compare/cua-spaces-v0.36.15...cua-spaces-v0.36.16) (2026-11-14)


### Bug Fixes

* **cua-agent-setup:** bundle the cua-driver skill from its release source ([#7774](https://github.com/trycua/cua/issues/7774)) ([6fc85a5](https://github.com/trycua/cua/commit/6fc85a57b4052f22261a5d62e494fef14798e60d))

## [0.36.15](https://github.com/trycua/cua/compare/cua-spaces-v0.36.14...cua-spaces-v0.36.15) (2026-11-14)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.49.11 in Cua Spaces ([#7729](https://github.com/trycua/cua/issues/7729)) ([ad25016](https://github.com/trycua/cua/commit/ad25016e49faa3f4bb7da45cd6906b6b030851ab))

## [0.36.14](https://github.com/trycua/cua/compare/cua-spaces-v0.36.13...cua-spaces-v0.36.14) (2026-11-14)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.49.10 in Cua Spaces ([#7720](https://github.com/trycua/cua/issues/7720)) ([91c6a18](https://github.com/trycua/cua/commit/91c6a18a97c45b27a179ddbbff964f3a9c276a62))

## [0.36.13](https://github.com/trycua/cua/compare/cua-spaces-v0.36.12...cua-spaces-v0.36.13) (2026-11-14)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.49.9 in Cua Spaces ([#7658](https://github.com/trycua/cua/issues/7658)) ([a3c567c](https://github.com/trycua/cua/commit/a3c567c59c0202e6d8df08beefb6381aaec7dfa7))

## [0.36.12](https://github.com/trycua/cua/compare/cua-spaces-v0.36.11...cua-spaces-v0.36.12) (2026-11-13)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.49.4 in Cua Spaces ([#7652](https://github.com/trycua/cua/issues/7652)) ([2323b99](https://github.com/trycua/cua/commit/2323b99db38819e45e07be489b27beffd36702a0))

## [0.36.11](https://github.com/trycua/cua/compare/cua-spaces-v0.36.10...cua-spaces-v0.36.11) (2026-11-13)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.49.3 in Cua Spaces ([#7629](https://github.com/trycua/cua/issues/7629)) ([4a4827d](https://github.com/trycua/cua/commit/4a4827d2436b4079b2334240afbe023c795e93f7))

## [0.36.10](https://github.com/trycua/cua/compare/cua-spaces-v0.36.9...cua-spaces-v0.36.10) (2026-11-13)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.49.2 in Cua Spaces ([#7622](https://github.com/trycua/cua/issues/7622)) ([a67fe18](https://github.com/trycua/cua/commit/a67fe1806b819a3121727aa3e6ede959ae21968d))

## [0.36.9](https://github.com/trycua/cua/compare/cua-spaces-v0.36.8...cua-spaces-v0.36.9) (2026-11-13)


### Bug Fixes

* **spaces-macos:** bundle cua 0.27.4 in Cua Spaces ([#7610](https://github.com/trycua/cua/issues/7610)) ([f4c7219](https://github.com/trycua/cua/commit/f4c72198c0e2f642b52c9cb0253c8da9d188116c))

## [0.36.8](https://github.com/trycua/cua/compare/cua-spaces-v0.36.7...cua-spaces-v0.36.8) (2026-11-13)


### Bug Fixes

* **spaces-macos:** bundle cua 0.27.3 in Cua Spaces ([#7599](https://github.com/trycua/cua/issues/7599)) ([e857dc7](https://github.com/trycua/cua/commit/e857dc71e00cdd81b3b0f66bb8ee6dd4b2da6a59))
* **spaces-macos:** bundle Cua Driver 0.49.1 in Cua Spaces ([#7576](https://github.com/trycua/cua/issues/7576)) ([0b88e39](https://github.com/trycua/cua/commit/0b88e39d1de5feea59a515344143b0e1ecbd903c))

## [0.36.7](https://github.com/trycua/cua/compare/cua-spaces-v0.36.6...cua-spaces-v0.36.7) (2026-11-13)


### Bug Fixes

* **deps:** upgrade pillow to 13.0.0 and soupsieve to 4.1 (CVE-2026-128066, CVE-2026-128067, CVE-2026-126190) ([#7598](https://github.com/trycua/cua/issues/7598)) ([4d14f88](https://github.com/trycua/cua/commit/4d14f88d9482528ea0e9bdf2c7020d002bcd488d))

## [0.36.6](https://github.com/trycua/cua/compare/cua-spaces-v0.36.5...cua-spaces-v0.36.6) (2026-11-13)


### Bug Fixes

* **host:** name and, where possible, fix what a headless Linux computer needs for Spaces ([#7310](https://github.com/trycua/cua/issues/7310)) ([#7399](https://github.com/trycua/cua/issues/7399)) ([9653f85](https://github.com/trycua/cua/commit/9653f85f38b76f7293c833673775d5c8b00b033d))
* **spaces-macos:** bundle cua 0.27.2 in Cua Spaces ([#7563](https://github.com/trycua/cua/issues/7563)) ([3268440](https://github.com/trycua/cua/commit/3268440d3dc9a7b906ef80fd59c2ab0774908657))

## [0.36.5](https://github.com/trycua/cua/compare/cua-spaces-v0.36.4...cua-spaces-v0.36.5) (2026-11-13)


### Bug Fixes

* **cua-driver:** do not strip proc-macro dylibs in release builds ([#7540](https://github.com/trycua/cua/issues/7540)) ([8837363](https://github.com/trycua/cua/commit/8837363d65a36292c7692b5c9c37e77d44e9326d))

## [0.36.4](https://github.com/trycua/cua/compare/cua-spaces-v0.36.3...cua-spaces-v0.36.4) (2026-11-13)


### Bug Fixes

* **spaces:** one Add a computer on the Computers tab ([#7538](https://github.com/trycua/cua/issues/7538)) ([34461d7](https://github.com/trycua/cua/commit/34461d7ac31ac70f53e5a9b0a99828fe7276cd6e))

## [0.36.3](https://github.com/trycua/cua/compare/cua-spaces-v0.36.2...cua-spaces-v0.36.3) (2026-11-12)


### Bug Fixes

* **spaces-macos:** bundle cua 0.27.1 in Cua Spaces ([#7532](https://github.com/trycua/cua/issues/7532)) ([775fa27](https://github.com/trycua/cua/commit/775fa27508ff307ed44fc3b4c7bff835dbba0e7e))

## [0.36.2](https://github.com/trycua/cua/compare/cua-spaces-v0.36.1...cua-spaces-v0.36.2) (2026-11-12)


### Bug Fixes

* **cua-spaces:** build the github_auth tests on Windows ([#7515](https://github.com/trycua/cua/issues/7515)) ([2319d45](https://github.com/trycua/cua/commit/2319d4561feb3086a8dc66edeb9cbd5eb509c5a5))
* **spaces-macos:** bundle cua 0.27.0 in Cua Spaces ([#7500](https://github.com/trycua/cua/issues/7500)) ([0266f05](https://github.com/trycua/cua/commit/0266f05d4a325263aa59e6d2fb7c73e66d7e695a))
* **spaces-macos:** bundle Cua Driver 0.47.22 in Cua Spaces ([#7518](https://github.com/trycua/cua/issues/7518)) ([2aab2f6](https://github.com/trycua/cua/commit/2aab2f60f62fb7350404a4296244633ce9bfc473))

## [0.36.1](https://github.com/trycua/cua/compare/cua-spaces-v0.36.0...cua-spaces-v0.36.1) (2026-11-12)


### Bug Fixes

* **spaces-macos:** bundle cua 0.26.0 in Cua Spaces ([#7489](https://github.com/trycua/cua/issues/7489)) ([7a7dba0](https://github.com/trycua/cua/commit/7a7dba0971db6361dd23760c74beacd2060261b6))

## [0.36.0](https://github.com/trycua/cua/compare/cua-spaces-v0.35.0...cua-spaces-v0.36.0) (2026-11-12)


### ⚠ BREAKING CHANGES

* **cua-driver:** the `page` tool no longer accepts `execute_javascript`, `click_element`, `insert_text`, `type_keystrokes` or `enable_javascript_apple_events`; use the typed `browser_*` tools.

### Features

* **cua-driver:** deprecate replay_trajectory, install_ffmpeg, get_accessibility_tree ([#7483](https://github.com/trycua/cua/issues/7483)) ([b13430e](https://github.com/trycua/cua/commit/b13430e04a8a71cf933266a047c9e88e9573d3b9))

## [0.35.0](https://github.com/trycua/cua/compare/cua-spaces-v0.34.6...cua-spaces-v0.35.0) (2026-11-12)


### Features

* **cua-sdk:** ship cua-cli on PyPI as a thin wheel that fetches the signed CLI ([#7474](https://github.com/trycua/cua/issues/7474)) ([b890fca](https://github.com/trycua/cua/commit/b890fcada5e762fa5bd2820548ae1fffa63f452c))


### Bug Fixes

* **cua-driver:** deprecate Computer History, removal after 26 Nov 2026 ([#7478](https://github.com/trycua/cua/issues/7478)) ([0b6922b](https://github.com/trycua/cua/commit/0b6922bad2363be5215c9e527307c2ff6657b3be))
* **cua-driver:** render macOS cursors on every display and remove all action marks ([#7458](https://github.com/trycua/cua/issues/7458)) ([8fb8d67](https://github.com/trycua/cua/commit/8fb8d67e3bdecd3b030298c945929efe4f02cb77))

## [0.34.6](https://github.com/trycua/cua/compare/cua-spaces-v0.34.5...cua-spaces-v0.34.6) (2026-11-12)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.47.19 in Cua Spaces ([#7465](https://github.com/trycua/cua/issues/7465)) ([d5e8f2c](https://github.com/trycua/cua/commit/d5e8f2cbf828fae530cb03bfa29cc451d5b24c41))

## [0.34.5](https://github.com/trycua/cua/compare/cua-spaces-v0.34.4...cua-spaces-v0.34.5) (2026-11-12)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.47.18 in Cua Spaces ([#7445](https://github.com/trycua/cua/issues/7445)) ([18dfe55](https://github.com/trycua/cua/commit/18dfe55689b966ac2fcbc2e12e3c90c3a5b69847))

## [0.34.4](https://github.com/trycua/cua/compare/cua-spaces-v0.34.3...cua-spaces-v0.34.4) (2026-11-12)


### Bug Fixes

* **spaces-macos:** bundle cua 0.25.2 in Cua Spaces ([#7441](https://github.com/trycua/cua/issues/7441)) ([268ac5e](https://github.com/trycua/cua/commit/268ac5e747eaf8d34606f3df9b521c98d357bc92))

## [0.34.3](https://github.com/trycua/cua/compare/cua-spaces-v0.34.2...cua-spaces-v0.34.3) (2026-11-12)


### Bug Fixes

* **vmm:** gate container-only code so cua-vmm builds with any backend feature set ([#7433](https://github.com/trycua/cua/issues/7433)) ([6637de4](https://github.com/trycua/cua/commit/6637de44fb669fea965ee0197ced5ac6a95cf11e))

## [0.34.2](https://github.com/trycua/cua/compare/cua-spaces-v0.34.1...cua-spaces-v0.34.2) (2026-11-12)


### Bug Fixes

* **spaces-macos:** bundle cua 0.25.0 in Cua Spaces ([#7426](https://github.com/trycua/cua/issues/7426)) ([0c1891b](https://github.com/trycua/cua/commit/0c1891bffabaae8a47aa058d8687d034e8037647))
* **vmm:** skip resolv.conf removal for containers without one ([#7429](https://github.com/trycua/cua/issues/7429)) ([4a5f90b](https://github.com/trycua/cua/commit/4a5f90baf4478943f08c8b38724c7ee8b06d7667))

## [0.34.1](https://github.com/trycua/cua/compare/cua-spaces-v0.34.0...cua-spaces-v0.34.1) (2026-11-12)


### Bug Fixes

* **spaces:** forward create_space CPU and memory limits ([#7428](https://github.com/trycua/cua/issues/7428)) ([f2201ac](https://github.com/trycua/cua/commit/f2201ac55ce19fb513c4b53569d04d2016bce4b8))

## [0.34.0](https://github.com/trycua/cua/compare/cua-spaces-v0.33.7...cua-spaces-v0.34.0) (2026-11-12)


### Features

* **spaces:** setup shows each agent connection step live, connects Cua Driver and sets up This Mac (CUA-4067) ([#7389](https://github.com/trycua/cua/issues/7389)) ([d2c5abb](https://github.com/trycua/cua/commit/d2c5abbb3b4b4cbece4079ad59da74e99dc7b473))


### Bug Fixes

* **cua-vmm:** run the engine helper's chroot from PATH and build sandbox overlays on 24.04 ([#7409](https://github.com/trycua/cua/issues/7409)) ([10cd739](https://github.com/trycua/cua/commit/10cd739d46db34a0373245531c8219babf606c1f))
* **spaces-macos:** bundle Cua Driver 0.47.13 in Cua Spaces ([#7395](https://github.com/trycua/cua/issues/7395)) ([3f3ccd4](https://github.com/trycua/cua/commit/3f3ccd48bd7db73d41132d7f45a92a96eca05100))
* **spaces:** the Codex sign-in row says what to do (CUA-4089) ([#7406](https://github.com/trycua/cua/issues/7406)) ([5aba792](https://github.com/trycua/cua/commit/5aba792b2962a5fd547720c59c68220268fc48d5))

## [0.33.7](https://github.com/trycua/cua/compare/cua-spaces-v0.33.6...cua-spaces-v0.33.7) (2026-11-11)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.47.10 in Cua Spaces ([#7375](https://github.com/trycua/cua/issues/7375)) ([4544ad5](https://github.com/trycua/cua/commit/4544ad5070419a6577cc14eaf50c0b3a7856bd09))

## [0.33.6](https://github.com/trycua/cua/compare/cua-spaces-v0.33.5...cua-spaces-v0.33.6) (2026-11-11)


### Bug Fixes

* **spaces-macos:** bundle cua 0.24.2 in Cua Spaces ([#7361](https://github.com/trycua/cua/issues/7361)) ([7b3ed7d](https://github.com/trycua/cua/commit/7b3ed7d013572046ae3bbf0464bccf8c2528ca5c))

## [0.33.5](https://github.com/trycua/cua/compare/cua-spaces-v0.33.4...cua-spaces-v0.33.5) (2026-11-11)


### Bug Fixes

* **cua-vmm:** boot cold when a guest cannot take a restored identity; one readiness budget per start ([#7354](https://github.com/trycua/cua/issues/7354)) ([82412af](https://github.com/trycua/cua/commit/82412afdca85c7fca0ca3c63d1be3f080fb0e9c2))

## [0.33.4](https://github.com/trycua/cua/compare/cua-spaces-v0.33.3...cua-spaces-v0.33.4) (2026-11-11)


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.47.8 in Cua Spaces ([#7323](https://github.com/trycua/cua/issues/7323)) ([76e8c49](https://github.com/trycua/cua/commit/76e8c4971d72d9d8a1dcca95d3dab60738d54d02))

## [0.33.3](https://github.com/trycua/cua/compare/cua-spaces-v0.33.2...cua-spaces-v0.33.3) (2026-11-11)


### Bug Fixes

* **spaces-macos:** bundle cua 0.24.0 in Cua Spaces ([#7329](https://github.com/trycua/cua/issues/7329)) ([ced3db7](https://github.com/trycua/cua/commit/ced3db710caeeba1ae46853436521ddf7bd62a5e))

## [0.33.2](https://github.com/trycua/cua/compare/cua-spaces-v0.33.1...cua-spaces-v0.33.2) (2026-11-11)


### Bug Fixes

* **runtime:** setup runsc no longer says already available on a runc-only Docker ([#7314](https://github.com/trycua/cua/issues/7314)) ([bc640ca](https://github.com/trycua/cua/commit/bc640ca8186aed9999f98596decf4b5a9cd9a607))

## [0.33.1](https://github.com/trycua/cua/compare/cua-spaces-v0.33.0...cua-spaces-v0.33.1) (2026-11-11)


### Bug Fixes

* **spaces:** fork a checkpoint as the kind its engine makes on a direct host ([#7318](https://github.com/trycua/cua/issues/7318)) ([972ad01](https://github.com/trycua/cua/commit/972ad01b8e0a31ad81758aef367f40b55ea4e800))

## [0.33.0](https://github.com/trycua/cua/compare/cua-spaces-v0.32.0...cua-spaces-v0.33.0) (2026-11-11)


### Features

* **spaces:** closing the window keeps Cua Spaces running, Quit stops the background service ([#7136](https://github.com/trycua/cua/issues/7136)) ([4af5875](https://github.com/trycua/cua/commit/4af587598509724ca1c716cbda5092d13794b8ea))
* **spaces:** Home shows your computers as one supercomputer (CUA-3976) ([#7166](https://github.com/trycua/cua/issues/7166)) ([49f716e](https://github.com/trycua/cua/commit/49f716e9c7e224db0f1bafbb2957be385f308e01))


### Bug Fixes

* **spaces-macos:** bundle cua 0.22.0 in Cua Spaces ([#7293](https://github.com/trycua/cua/issues/7293)) ([2808b64](https://github.com/trycua/cua/commit/2808b642accf99c0a27b9667dc62f28a978c6837))
* **spaces-macos:** bundle cua 0.23.0 in Cua Spaces ([#7302](https://github.com/trycua/cua/issues/7302)) ([61cbd6a](https://github.com/trycua/cua/commit/61cbd6a3cdf6d5a793f5b92c0de1e97d65d5755c))


### Performance Improvements

* **cua-sdk:** build libcua_sdk in its own crate so cua-sdk is rlib-only (CUA-3971) ([#7250](https://github.com/trycua/cua/issues/7250)) ([73b54ae](https://github.com/trycua/cua/commit/73b54aeb62c5c5a253be761d30f4026dea2f1fd5))

## [0.32.0](https://github.com/trycua/cua/compare/cua-spaces-v0.31.4...cua-spaces-v0.32.0) (2026-11-10)


### Features

* **spaces:** Agents tab starts agents from the Home box, one entry per Space, easy to clear ([#7275](https://github.com/trycua/cua/issues/7275)) ([5a0b65f](https://github.com/trycua/cua/commit/5a0b65f7d6af5a1c09e7f3aced03d809cbd4d521))

## [0.31.4](https://github.com/trycua/cua/compare/cua-spaces-v0.31.3...cua-spaces-v0.31.4) (2026-11-10)


### Performance Improvements

* **cua-ci:** build cua-ci beside cua-sdk, not after it (CUA-3971) ([#7240](https://github.com/trycua/cua/issues/7240)) ([1d23545](https://github.com/trycua/cua/commit/1d23545a03689800046f5fd7ecf78c3d128dec61))

## [0.31.3](https://github.com/trycua/cua/compare/cua-spaces-v0.31.2...cua-spaces-v0.31.3) (2026-11-10)


### Bug Fixes

* **spaces-macos:** bundle cua 0.21.0 in Cua Spaces ([#7241](https://github.com/trycua/cua/issues/7241)) ([9ffb9f3](https://github.com/trycua/cua/commit/9ffb9f3234af232e0cfb38ad8650f9013bc232f3))
* **spaces:** a computer's row opens its shared desktop's Space page ([#7263](https://github.com/trycua/cua/issues/7263)) ([7b8d889](https://github.com/trycua/cua/commit/7b8d889130252a72972319d4f6791b59aeb442cb))
* **spaces:** first agent on This Mac after Set up no longer fails to reach it ([#7161](https://github.com/trycua/cua/issues/7161)) ([4611678](https://github.com/trycua/cua/commit/46116784b637483e750f624ef0ef6fb74c745bde))
* **spaces:** job Spaces show as one labeled row, not as raw runs ([#7006](https://github.com/trycua/cua/issues/7006)) ([8fe112f](https://github.com/trycua/cua/commit/8fe112f91046deb571c02bd0985d9fbbcf80e4b1))
* **spaces:** the first-run test finds the permissions button by its mark, not its old label ([#7251](https://github.com/trycua/cua/issues/7251)) ([8c9e15d](https://github.com/trycua/cua/commit/8c9e15d0f3f199f856f998e83cdc23659c2bdebf))
* **volume:** a stalled sync never hangs an agent start or the mount (CUA-4002) ([#7237](https://github.com/trycua/cua/issues/7237)) ([7f4a358](https://github.com/trycua/cua/commit/7f4a35873a00a101563394f54f8497d1288a3c8b))


### Performance Improvements

* **cua-cli:** build cua-compat beside cua-cli, not before it (CUA-3971) ([#7222](https://github.com/trycua/cua/issues/7222)) ([5bf6559](https://github.com/trycua/cua/commit/5bf6559ab9942885cb5972928dd764bca5b6f7e2))
* **cua:** split cua-daemon into cua-daemon-core and the server (CUA-3971) ([#7214](https://github.com/trycua/cua/issues/7214)) ([9058fbe](https://github.com/trycua/cua/commit/9058fbe9f873c5ccc038a8350472045869275895))

## [0.31.2](https://github.com/trycua/cua/compare/cua-spaces-v0.31.1...cua-spaces-v0.31.2) (2026-11-10)


### Bug Fixes

* **cua-spaces:** read spaces.json once per connect ([#7235](https://github.com/trycua/cua/issues/7235)) ([1344c86](https://github.com/trycua/cua/commit/1344c86d1cf892002c454b5c73139b9bca62f47a))

## [0.31.1](https://github.com/trycua/cua/compare/cua-spaces-v0.31.0...cua-spaces-v0.31.1) (2026-11-10)


### Bug Fixes

* **spaces:** an offline computer reads offline within seconds, not minutes (CUA-3981) ([#7175](https://github.com/trycua/cua/issues/7175)) ([ac7d344](https://github.com/trycua/cua/commit/ac7d344d5d7e5fedb83cf8d61f50252f49f02c52))
* **spaces:** declutter the Computers page ([#7143](https://github.com/trycua/cua/issues/7143)) ([f0d57a5](https://github.com/trycua/cua/commit/f0d57a53ccc77ffc6a8d4d3b375649f7e83cbf24))
* **spaces:** new-user friction from the 10 Nov device test (CUA-3980) ([#7176](https://github.com/trycua/cua/issues/7176)) ([55730e3](https://github.com/trycua/cua/commit/55730e3f48d43038276e22c6a8cf1fbf1934d9a5))
* **spaces:** setup's step bars count the steps it really shows (CUA-3973) ([#7159](https://github.com/trycua/cua/issues/7159)) ([742d386](https://github.com/trycua/cua/commit/742d386788f43c76e7752d038dc12f9676b39717))

## [0.31.0](https://github.com/trycua/cua/compare/cua-spaces-v0.30.0...cua-spaces-v0.31.0) (2026-11-10)


### Features

* **spaces:** Child Spaces and Warm start are always on, their Labs switches are gone (CUA-3751) ([#6873](https://github.com/trycua/cua/issues/6873)) ([57942a0](https://github.com/trycua/cua/commit/57942a0e67625dffe0f79f9ea146395ff1cdac53))

## [0.30.0](https://github.com/trycua/cua/compare/cua-spaces-v0.29.0...cua-spaces-v0.30.0) (2026-11-10)


### Features

* **spaces:** agent chip shows model and reasoning level, with an inline Reasoning row ([#6861](https://github.com/trycua/cua/issues/6861)) ([bec0f80](https://github.com/trycua/cua/commit/bec0f80852f79ff8c4f6201436a10dcc29ad58d5))


### Bug Fixes

* **cua-daemon:** gate client-only code so the build without the client feature is warning-free ([#7209](https://github.com/trycua/cua/issues/7209)) ([ac6e7bf](https://github.com/trycua/cua/commit/ac6e7bff58ed7884ceb59bf6dedd74681e45e340))


### Performance Improvements

* **spaces:** install-local dev-fast by default, parallel cua-spacesd, --build-only (CUA-3971) ([#7184](https://github.com/trycua/cua/issues/7184)) ([ffb587a](https://github.com/trycua/cua/commit/ffb587a7933d535b8c2d7c11e6a6ee9e2f9fb123))

## [0.29.0](https://github.com/trycua/cua/compare/cua-spaces-v0.28.1...cua-spaces-v0.29.0) (2026-11-10)


### Features

* **cua:** show each Space's progress when spaces create makes several ([#7185](https://github.com/trycua/cua/issues/7185)) ([c4403a6](https://github.com/trycua/cua/commit/c4403a69674986ac086666b3108903cd60e1ab46))


### Bug Fixes

* **spaces-macos:** bundle cua 0.20.0 in Cua Spaces ([#7199](https://github.com/trycua/cua/issues/7199)) ([4b867b2](https://github.com/trycua/cua/commit/4b867b2dc7c03ee6db90a543a956b73d6fb35456))

## [0.28.1](https://github.com/trycua/cua/compare/cua-spaces-v0.28.0...cua-spaces-v0.28.1) (2026-11-10)


### Bug Fixes

* **spaces-desktop:** bundle the web app's packages by their exports so the Electron shell boots ([#7194](https://github.com/trycua/cua/issues/7194)) ([8ed14fe](https://github.com/trycua/cua/commit/8ed14fe24bd2d253ed4486e33e6bede9294a73bd))

## [0.28.0](https://github.com/trycua/cua/compare/cua-spaces-v0.27.3...cua-spaces-v0.28.0) (2026-11-10)


### Features

* **cua-driver:** connect --replace switches an agent from another Cua Driver ([#7190](https://github.com/trycua/cua/issues/7190)) ([e15e9dd](https://github.com/trycua/cua/commit/e15e9dd47cdc970e7cbed5fec87e377c28ddae0f))

## [0.27.3](https://github.com/trycua/cua/compare/cua-spaces-v0.27.2...cua-spaces-v0.27.3) (2026-11-10)


### Bug Fixes

* **spaces:** Restart to update quits the app when it does nothing so the update installs, and the release tests the upgrade ([#7133](https://github.com/trycua/cua/issues/7133)) ([ff264dc](https://github.com/trycua/cua/commit/ff264dc99316c41e7d1c1ad95b8f5b9578a380fd))

## [0.27.2](https://github.com/trycua/cua/compare/cua-spaces-v0.27.1...cua-spaces-v0.27.2) (2026-11-10)


### Bug Fixes

* **spaces-macos:** bundle cua 0.19.0 in Cua Spaces ([#7182](https://github.com/trycua/cua/issues/7182)) ([1cf7418](https://github.com/trycua/cua/commit/1cf7418970b7c167765262d5ac38ada91ecc514e))

## [0.27.1](https://github.com/trycua/cua/compare/cua-spaces-v0.27.0...cua-spaces-v0.27.1) (2026-11-10)


### Bug Fixes

* **cua-spaces:** hold Child Spaces on in the relay_publish opt-out test ([#7181](https://github.com/trycua/cua/issues/7181)) ([5b89d98](https://github.com/trycua/cua/commit/5b89d98fb55496c104ecac4221229bb2080ebdb9))

## [0.27.0](https://github.com/trycua/cua/compare/cua-spaces-v0.26.2...cua-spaces-v0.27.0) (2026-11-10)


### Features

* **cua:** report agent run and Space create status to the terminal (OSC 7501) ([#5155](https://github.com/trycua/cua/issues/5155)) ([f54ca3d](https://github.com/trycua/cua/commit/f54ca3de1cd7468a5ec2e74be571a80d9b2b532b))

## [0.26.2](https://github.com/trycua/cua/compare/cua-spaces-v0.26.1...cua-spaces-v0.26.2) (2026-11-10)


### Bug Fixes

* **spaces-macos:** bundle cua 0.18.1 in Cua Spaces ([#7167](https://github.com/trycua/cua/issues/7167)) ([752a41b](https://github.com/trycua/cua/commit/752a41b0df800250863eca3cd949738926236ba5))
* **spaces-macos:** bundle Cua Driver 0.46.1 in Cua Spaces ([#7162](https://github.com/trycua/cua/issues/7162)) ([1a6184f](https://github.com/trycua/cua/commit/1a6184fc45c758f434fecf0109cd8071617b5f50))

## [0.26.1](https://github.com/trycua/cua/compare/cua-spaces-v0.26.0...cua-spaces-v0.26.1) (2026-11-09)


### Bug Fixes

* **cua-vmm:** one constant for the oldest Lume cua runs on ([#6946](https://github.com/trycua/cua/issues/6946)) ([311d525](https://github.com/trycua/cua/commit/311d525ab705dcebdc82dceefa175c32d2da1e18))

## [0.26.0](https://github.com/trycua/cua/compare/cua-spaces-v0.25.2...cua-spaces-v0.26.0) (2026-11-09)


### Features

* **agents:** official sign-in on each computer, stop copying sign-ins by default (CUA-3907) ([#7045](https://github.com/trycua/cua/issues/7045)) ([5a14a01](https://github.com/trycua/cua/commit/5a14a01e43fc350dead0f5098d08958b68cff3ce))
* **spaces-macos:** install-local.sh --development for fast dev-loop builds ([#7019](https://github.com/trycua/cua/issues/7019)) ([7f9f5c2](https://github.com/trycua/cua/commit/7f9f5c20440510a999851010c00034d2afd433d1))


### Bug Fixes

* **auth:** redact tokens in Debug output ([#7071](https://github.com/trycua/cua/issues/7071)) ([#7097](https://github.com/trycua/cua/issues/7097)) ([646d5eb](https://github.com/trycua/cua/commit/646d5eb76db3ffaef409aef77986ac7d368be1a6))
* **crash:** scrub tokens before sending to Sentry ([#7098](https://github.com/trycua/cua/issues/7098)) ([0d1eb93](https://github.com/trycua/cua/commit/0d1eb93c301e6ab1a9b1492ddb1db93f11f5fe7d))
* **spaces-macos:** bundle cua 0.16.0 in Cua Spaces ([#7014](https://github.com/trycua/cua/issues/7014)) ([4e18418](https://github.com/trycua/cua/commit/4e18418b82fd70c34587406026086798be1a203f))
* **spaces-macos:** bundle Cua Driver 0.45.4 in Cua Spaces ([#7100](https://github.com/trycua/cua/issues/7100)) ([a81c82c](https://github.com/trycua/cua/commit/a81c82c1d8cd8d28bf81df3de4fa9da1322b2ba0))
* **spaces:** dogfood fixes from 8 Nov (setup, sign-in, Cua Driver, Local Network, Home) ([#7046](https://github.com/trycua/cua/issues/7046)) ([14f9e88](https://github.com/trycua/cua/commit/14f9e8845134af1c13a71e2f57e5b18565df0320))
* **spaces:** install-local reads the pinned wasm-bindgen version without the trailing semicolon ([#7123](https://github.com/trycua/cua/issues/7123)) ([1a34d4e](https://github.com/trycua/cua/commit/1a34d4ecf173a8753d0d3d439fe770d3b189b59e))

## [0.25.2](https://github.com/trycua/cua/compare/cua-spaces-v0.25.1...cua-spaces-v0.25.2) (2026-11-09)


### Bug Fixes

* **spaces-desktop:** resolve the web app's i18n dependencies in the Electron build ([#7117](https://github.com/trycua/cua/issues/7117)) ([258724d](https://github.com/trycua/cua/commit/258724de5296e70d0a4de6e403439c63bd8f9892))

## [0.25.1](https://github.com/trycua/cua/compare/cua-spaces-v0.25.0...cua-spaces-v0.25.1) (2026-11-09)


### Bug Fixes

* **cua-volume:** a saved presence heartbeat replaces the last one, and a saved change whose bytes are gone is forgotten (fixes [#6859](https://github.com/trycua/cua/issues/6859)) ([#6864](https://github.com/trycua/cua/issues/6864)) ([2349735](https://github.com/trycua/cua/commit/2349735830d4f6e8391c97557d578374e79a4ee2))

## [0.25.0](https://github.com/trycua/cua/compare/cua-spaces-v0.24.0...cua-spaces-v0.25.0) (2026-11-09)


### Features

* **spaces:** a Space uses the pool, its runs are its children and are cleaned up with it ([#6945](https://github.com/trycua/cua/issues/6945)) ([a35099d](https://github.com/trycua/cua/commit/a35099d7bcc5548d9d1b86b901d20e025a0594b9))


### Bug Fixes

* **cluster:** GPU jobs are admitted by free video memory and run on Windows hosts ([#6943](https://github.com/trycua/cua/issues/6943)) ([c62abf3](https://github.com/trycua/cua/commit/c62abf39ba407f385701b0a82a5a4d8b8eacc426))
* **cua-agents:** an agent's log event bigger than the read window no longer stalls the reader, and the journal keeps lines small ([#7004](https://github.com/trycua/cua/issues/7004)) ([8b339c5](https://github.com/trycua/cua/commit/8b339c56feb1b03252d3e72ff7a6e3d961af856f))
* **spaces:** do not Authenticode-sign the Linux microVM init in the Windows build ([#7038](https://github.com/trycua/cua/issues/7038)) ([9ec4ba3](https://github.com/trycua/cua/commit/9ec4ba39013339524bfb54d2c0aeca8bd0035559))
* **spaces:** hold back an agent's narration of its own process in the thread ([#7027](https://github.com/trycua/cua/issues/7027)) ([fa605be](https://github.com/trycua/cua/commit/fa605be7c8dc15c7042205ae98d5a85699c36a47))
* **spaces:** New agent starts in your running Space, not a machine's desktop or an offline one ([#6976](https://github.com/trycua/cua/issues/6976)) ([f2068eb](https://github.com/trycua/cua/commit/f2068eb68198973a7463041ae32cb747dacd7aa0))
* **spaces:** run Prettier on the Cua Spaces apps again ([#7073](https://github.com/trycua/cua/issues/7073)) ([6285c48](https://github.com/trycua/cua/commit/6285c481d2d867eb954a6e6c5531ba8a88182832))
* **spaces:** runs from a Space are confined children and a Space cannot start its own daemon ([#7055](https://github.com/trycua/cua/issues/7055)) ([8275285](https://github.com/trycua/cua/commit/82752858f6256eaf4e8eccf9033cf27ad3163cea))
* **spaces:** Start an agent says before Start when the agent has no provider to use ([#6977](https://github.com/trycua/cua/issues/6977)) ([e16eeb3](https://github.com/trycua/cua/commit/e16eeb3e71a5604c339c41d7770ece6da6ab69ce))

## [0.24.0](https://github.com/trycua/cua/compare/cua-spaces-v0.23.1...cua-spaces-v0.24.0) (2026-11-08)


### Features

* **spaces:** Ask first and Secure Spaces are always on, their Labs switches are gone (CUA-3551) ([#6775](https://github.com/trycua/cua/issues/6775)) ([cc67e71](https://github.com/trycua/cua/commit/cc67e715d11b7450a82663bf7e308e6680422beb))


### Bug Fixes

* **spaces-macos:** bundle Cua Driver 0.44.0 and keep it current ([#7013](https://github.com/trycua/cua/issues/7013)) ([7e8a5b1](https://github.com/trycua/cua/commit/7e8a5b16cbf6cb3599bb975f3c6d2cb05fa17989))

## [0.23.1](https://github.com/trycua/cua/compare/cua-spaces-v0.23.0...cua-spaces-v0.23.1) (2026-11-08)


### Bug Fixes

* **spaces-macos:** ask for Local Network when this Mac starts accepting Spaces from your other computers ([#7005](https://github.com/trycua/cua/issues/7005)) ([69b459b](https://github.com/trycua/cua/commit/69b459b33ca001a5e7026dee4f57da1ec02ee53f))

## [0.23.0](https://github.com/trycua/cua/compare/cua-spaces-v0.22.5...cua-spaces-v0.23.0) (2026-11-08)


### Features

* **spaces:** show "Local · Staging" or "Local · Prod" in the title bar (CUA-3814) ([#6962](https://github.com/trycua/cua/issues/6962)) ([17b37ef](https://github.com/trycua/cua/commit/17b37ef5775b4b06f0d1483bf0a9db6074a8d2ff))


### Bug Fixes

* **spaces-macos:** ask for Local Network access before a macOS Space, not when this Mac starts providing Spaces ([#6970](https://github.com/trycua/cua/issues/6970)) ([d71463d](https://github.com/trycua/cua/commit/d71463dda18b8ffc6c655b6319785c1a33425d39))
* **spaces-macos:** bundle cua 0.15.1 in Cua Spaces ([#6979](https://github.com/trycua/cua/issues/6979)) ([c34374a](https://github.com/trycua/cua/commit/c34374a9302c59d424841fbdf1c858f9c4aef7dc))
* **spaces-macos:** uninstall-local.sh also removes the Local Cua Driver login item ([#6978](https://github.com/trycua/cua/issues/6978)) ([54813bf](https://github.com/trycua/cua/commit/54813bf1f85ac76636a94b813631efa4f8988454))
* **spaces:** Ready lists only the picked agent's chats, and shows at once (CUA-3774) ([#6916](https://github.com/trycua/cua/issues/6916)) ([4392fe0](https://github.com/trycua/cua/commit/4392fe0502790f4fdd1d9b9e5bc42c1418281146))

## [0.22.5](https://github.com/trycua/cua/compare/cua-spaces-v0.22.4...cua-spaces-v0.22.5) (2026-11-08)


### Bug Fixes

* **cua-vmm:** forward the agent port of a macOS Space behind the secure gateway ([#6793](https://github.com/trycua/cua/issues/6793)) ([55eaa9b](https://github.com/trycua/cua/commit/55eaa9b6c618bbe2f723ec392436ceb9e2b4e541))
* **spaces:** start Claude agents on Sonnet 5.5 and list the Claude 5 family ([#6810](https://github.com/trycua/cua/issues/6810)) ([1511490](https://github.com/trycua/cua/commit/15114908cae2b3d70a85356651142faa1414ebf8))


### Performance Improvements

* **spaces:** connect Space desktop streams in under a second ([#6818](https://github.com/trycua/cua/issues/6818)) ([1f060b6](https://github.com/trycua/cua/commit/1f060b62491bce2fb010b64a6569bb1974decdc0))

## [0.22.4](https://github.com/trycua/cua/compare/cua-spaces-v0.22.3...cua-spaces-v0.22.4) (2026-11-07)


### Bug Fixes

* **spaces-macos:** bundle cua 0.14.0 in Cua Spaces ([#6906](https://github.com/trycua/cua/issues/6906)) ([1ef20b2](https://github.com/trycua/cua/commit/1ef20b2f9c00a3f3db7cfb2d4d18130c860d0dd0))

## [0.22.3](https://github.com/trycua/cua/compare/cua-spaces-v0.22.2...cua-spaces-v0.22.3) (2026-11-07)


### Bug Fixes

* **spaces:** Home's apps row opens again after a relaunch and shows each switch live (CUA-3551) ([#6872](https://github.com/trycua/cua/issues/6872)) ([26858cd](https://github.com/trycua/cua/commit/26858cd5050728f64aaa1ef78a9bf3a248fdccc8))

## [0.22.2](https://github.com/trycua/cua/compare/cua-spaces-v0.22.1...cua-spaces-v0.22.2) (2026-11-07)


### Bug Fixes

* **spaces:** the permission guide always docks under System Settings and says what the pane needs; the rows show each switch live (CUA-3551) ([#6870](https://github.com/trycua/cua/issues/6870)) ([a947cac](https://github.com/trycua/cua/commit/a947cac8e345966db46a11e12f42593560e8e86d))

## [0.22.1](https://github.com/trycua/cua/compare/cua-spaces-v0.22.0...cua-spaces-v0.22.1) (2026-11-07)


### Bug Fixes

* **cua-spaces-macos:** make Restart to update install the downloaded update ([#6759](https://github.com/trycua/cua/issues/6759)) ([e1c7840](https://github.com/trycua/cua/commit/e1c784079a92c0cf9b9c32ebe80f27c41863e1c5))
* **spaces-macos:** bundle cua 0.12.0 in Cua Spaces ([#6781](https://github.com/trycua/cua/issues/6781)) ([2c4374a](https://github.com/trycua/cua/commit/2c4374a0af7d6e462acd1501ecc7c29777822a76))
* **spaces-macos:** bundle cua 0.12.1 in Cua Spaces ([#6801](https://github.com/trycua/cua/issues/6801)) ([d9665a6](https://github.com/trycua/cua/commit/d9665a631f8537b4dbb58230827512208bf7e58d))
* **spaces-macos:** bundle cua 0.13.0 in Cua Spaces ([#6856](https://github.com/trycua/cua/issues/6856)) ([0c778e2](https://github.com/trycua/cua/commit/0c778e2d6b790acbda635c1b43b338314a48ef26))
* **spaces-macos:** serve the loopback control server so open_space_viewer works ([#6342](https://github.com/trycua/cua/issues/6342)) ([fea2a64](https://github.com/trycua/cua/commit/fea2a64df02ad42cf1ed909d9cb4c4bd6d311f66))
* **spaces:** every agent message is appended to the thread, child Spaces work from inside a Space, and child agents show in the chat ([#6733](https://github.com/trycua/cua/issues/6733)) ([515371a](https://github.com/trycua/cua/commit/515371a48a616aea3bba5f0ea13e0863c8a26041))
* **spaces:** say computers in use at once for the plan limit (CUA-3690) ([#6790](https://github.com/trycua/cua/issues/6790)) ([891ccb7](https://github.com/trycua/cua/commit/891ccb7153dde86f6219da719c583d2de0b88b14))

## [0.22.0](https://github.com/trycua/cua/compare/cua-spaces-v0.21.1...cua-spaces-v0.22.0) (2026-11-07)


### Features

* **spaces:** Local dev builds keep agent keys in a private file without the Keychain; install-local.sh signs with its own Keychain ([#6587](https://github.com/trycua/cua/issues/6587)) ([ffa4c06](https://github.com/trycua/cua/commit/ffa4c068ac246b015c13b30982b1f57086443b5c))


### Bug Fixes

* **spaces-macos:** bundle cua 0.11.0 in Cua Spaces ([#6747](https://github.com/trycua/cua/issues/6747)) ([36be768](https://github.com/trycua/cua/commit/36be76831b8f373642c996898546478c5ea0215e))
* **spaces:** explain a refused new computer and offer a code from another computer ([#6710](https://github.com/trycua/cua/issues/6710)) ([327f41c](https://github.com/trycua/cua/commit/327f41c89be3e8209a4bfc3b5785cb423f97de9c))

## [0.21.1](https://github.com/trycua/cua/compare/cua-spaces-v0.21.0...cua-spaces-v0.21.1) (2026-11-06)


### Bug Fixes

* **spaces-macos:** Cua Driver runs on every Mac, not only one set up for sharing (CUA-3638) ([#6704](https://github.com/trycua/cua/issues/6704)) ([8b780ae](https://github.com/trycua/cua/commit/8b780ae694c1276933c4088bc366e810d418cac8))

## [0.21.0](https://github.com/trycua/cua/compare/cua-spaces-v0.20.0...cua-spaces-v0.21.0) (2026-11-06)


### Features

* **spaces-macos:** Cua Driver built into Cua Spaces (CUA-2771, CUA-2775) ([#6505](https://github.com/trycua/cua/issues/6505)) ([b5125d2](https://github.com/trycua/cua/commit/b5125d2eaf2463b7bbac219b19fd281420213e1a))
* **spaces:** ask first, CI runners, TCP shares, secure networks and the phone app, behind experiments ([#6355](https://github.com/trycua/cua/issues/6355)) ([8cfff8e](https://github.com/trycua/cua/commit/8cfff8ef0e4a904c1534eac44cea3d65e741e6fd))
* **spaces:** Network picker with an "Also allow" list (localhost and local network are siblings) ([#6610](https://github.com/trycua/cua/issues/6610)) ([dff4d01](https://github.com/trycua/cua/commit/dff4d01d8e4fce3fa65c1c20264ea8b06605a599))
* **spaces:** permissions step in the new first run, one permission flow with the Cua Driver page (CUA-3550) ([#6579](https://github.com/trycua/cua/issues/6579)) ([0f7a384](https://github.com/trycua/cua/commit/0f7a3846b190e31a71ce03a0d7274cfa5e67c8f8))
* **spaces:** pick up where you left off in the first run (CUA-3319) ([#6463](https://github.com/trycua/cua/issues/6463)) ([a79ecf8](https://github.com/trycua/cua/commit/a79ecf8dddf225d11367360cc2dfcf6a9c135340))
* **spaces:** Spaces as a tree and a default Space, behind Labs, with the SDK bindings and CLI (CUA-3413) ([#6508](https://github.com/trycua/cua/issues/6508)) ([b6090f6](https://github.com/trycua/cua/commit/b6090f6fb2f55ba8e75a458b7dbb4fc815ef161d))
* **spaces:** Stable / Nightly update channel; betas move to Nightly (CUA-3503) ([#6548](https://github.com/trycua/cua/issues/6548)) ([53dd9d8](https://github.com/trycua/cua/commit/53dd9d868fc1c6b513257ba84f00161ddf999cc1))
* **spaces:** the new prompt box with a model and an optional repo ([#6490](https://github.com/trycua/cua/issues/6490)) ([2ea6cf3](https://github.com/trycua/cua/commit/2ea6cf34dde37afd37913566ce47ea92413c1cb3))
* **spaces:** the warming home stays out of the top bar and off the phone until a person writes into it ([#6513](https://github.com/trycua/cua/issues/6513)) ([a7f27cc](https://github.com/trycua/cua/commit/a7f27ccecbf8c6fcb0fdb4093dcb45b3eb42940d))
* **spaces:** warm pools, a prepared Linux Space and agent harnesses ready in about one second (behind the warm-pools experiment) ([#6472](https://github.com/trycua/cua/issues/6472)) ([d592250](https://github.com/trycua/cua/commit/d592250ea79f607f948b13de8fa557f8299d673b))


### Bug Fixes

* **ci:** the macOS release build installs Go for the network gateway ([#6422](https://github.com/trycua/cua/issues/6422)) ([96dd383](https://github.com/trycua/cua/commit/96dd3838ecd3084a7c7274cf83309188d4e4c94d))
* **spaces:** Cua Driver runs after the new first run, whatever the Mac shares (CUA-3485) ([#6534](https://github.com/trycua/cua/issues/6534)) ([97eabde](https://github.com/trycua/cua/commit/97eabde88dd1fdf4548dbe2d12af8396211ff4ff))

## [0.20.0](https://github.com/trycua/cua/compare/cua-spaces-v0.19.4...cua-spaces-v0.20.0) (2026-11-03)


### Features

* **spaces:** Secure Spaces, child Spaces, conformance, space jobs and the macOS developer-tools image, behind experiments ([#6306](https://github.com/trycua/cua/issues/6306)) ([4715a72](https://github.com/trycua/cua/commit/4715a723a450610cdf77f688776c1fdd40660149))

## [0.19.4](https://github.com/trycua/cua/compare/cua-spaces-v0.19.3...cua-spaces-v0.19.4) (2026-11-03)


### Bug Fixes

* **spaces-macos:** bundle cua 0.10.1 in Cua Spaces ([#6336](https://github.com/trycua/cua/issues/6336)) ([546de7b](https://github.com/trycua/cua/commit/546de7b3701cbd4628e308c5f361e774518ae1c4))
* **spaces-macos:** install a downloaded update when the app quits (CUA-3065) ([#6281](https://github.com/trycua/cua/issues/6281)) ([964e3f6](https://github.com/trycua/cua/commit/964e3f62847be2fda9c31b098aef666106975d19))
* **spaces:** plain message when a Mac cannot run Spaces, and first-run fixes (CUA-3063) ([#6323](https://github.com/trycua/cua/issues/6323)) ([7f3b4dd](https://github.com/trycua/cua/commit/7f3b4dd742d128bbd867ca20974ef08b69ccbdd9))

## [0.19.3](https://github.com/trycua/cua/compare/cua-spaces-v0.19.2...cua-spaces-v0.19.3) (2026-11-02)


### Bug Fixes

* **spaces-macos:** bundle cua 0.10.0 in Cua Spaces ([#6298](https://github.com/trycua/cua/issues/6298)) ([20281e1](https://github.com/trycua/cua/commit/20281e1f0641abf08afc221e9deccae9b681b6fb))

## [0.19.2](https://github.com/trycua/cua/compare/cua-spaces-v0.19.1...cua-spaces-v0.19.2) (2026-10-30)


### Bug Fixes

* **spaces:** show running Spaces first in the notch, never cut them for stopped ones ([#6215](https://github.com/trycua/cua/issues/6215)) ([a68e2c9](https://github.com/trycua/cua/commit/a68e2c986eb29cf70c38dcde1f9fa961af3144e6))

## [0.19.1](https://github.com/trycua/cua/compare/cua-spaces-v0.19.0...cua-spaces-v0.19.1) (2026-10-30)


### Bug Fixes

* **spaces:** one teleport setup sheet and a profile picker (CUA-2855, CUA-2853) ([#6194](https://github.com/trycua/cua/issues/6194)) ([2d974f1](https://github.com/trycua/cua/commit/2d974f1843c7343a70affba9d21e7362979edec3))

## [0.19.0](https://github.com/trycua/cua/compare/cua-spaces-v0.18.0...cua-spaces-v0.19.0) (2026-10-30)


### Features

* **connections:** per-provider model lists and a connectors.models op ([#6173](https://github.com/trycua/cua/issues/6173)) ([1976208](https://github.com/trycua/cua/commit/19762088609eeac34becee1848459ed3da75019a))
* **settings:** Providers section as compact rows, per-app Uses switcher, bundled provider marks ([#6170](https://github.com/trycua/cua/issues/6170)) ([34f12df](https://github.com/trycua/cua/commit/34f12df58fc0d9f58c0a4134f0dfaf3424ceb3fc))


### Performance Improvements

* **spaces:** fill in the Agents page as Spaces answer, bound slow machines ([#6177](https://github.com/trycua/cua/issues/6177)) ([886179f](https://github.com/trycua/cua/commit/886179f87f2610d143de9e0a24012dbb80704126))
* **spaces:** reconnect to a Space's desktop in under a second (CUA-2850) ([#6176](https://github.com/trycua/cua/issues/6176)) ([8aa59c7](https://github.com/trycua/cua/commit/8aa59c7eb48b67c0cd8e363cbdef6a9219db9b4b))

## [0.18.0](https://github.com/trycua/cua/compare/cua-spaces-v0.17.0...cua-spaces-v0.18.0) (2026-10-30)


### Features

* **spaces:** pin Spaces and shared machine desktops to the notch ([#6163](https://github.com/trycua/cua/issues/6163)) ([b269d38](https://github.com/trycua/cua/commit/b269d38db580afbd7b9f3b1d8409d0df540e1b21))


### Bug Fixes

* **cua-spaces:** say "machine" in the macOS app's last device and computer messages ([#6162](https://github.com/trycua/cua/issues/6162)) ([204acb4](https://github.com/trycua/cua/commit/204acb4e5e81fa52affad28f4e9b0b8756f7842a))

## [0.17.0](https://github.com/trycua/cua/compare/cua-spaces-v0.16.0...cua-spaces-v0.17.0) (2026-10-29)


### Features

* **connections:** one Connections list driven by a provider registry ([#6134](https://github.com/trycua/cua/issues/6134)) ([74ff486](https://github.com/trycua/cua/commit/74ff486506e5e203b3a6fd371931ed717a405dba))
* **spaces-macos:** bundle the pinned Cua Driver in Contents/Helpers (CUA-2770) ([#6144](https://github.com/trycua/cua/issues/6144)) ([a6a2713](https://github.com/trycua/cua/commit/a6a2713a25b25cca62b18b18ee3c26e48a4284b1))
* **spaces-macos:** pass creatingElsewhere through the WKWebView host (CUA-2349) ([#6012](https://github.com/trycua/cua/issues/6012)) ([4b84caa](https://github.com/trycua/cua/commit/4b84caa4053bd86be7746c5527cee3d1626612ed))
* **spaces:** drop the line under Kind; MicroVM status in Settings, Advanced (CUA-2446) ([#6048](https://github.com/trycua/cua/issues/6048)) ([a87d74c](https://github.com/trycua/cua/commit/a87d74c401778bff4a5371cbab0c751cbe8a14dc))
* **spaces:** list signed-in devices under "Your devices" on the Machines page ([#6085](https://github.com/trycua/cua/issues/6085)) ([9758f85](https://github.com/trycua/cua/commit/9758f8518b6e6b37a7bfb5d23c97378319046c0f))
* **spaces:** Sentry crash reporting for the desktop app + crash gate in auto rollout (CUA-2343) ([#6011](https://github.com/trycua/cua/issues/6011)) ([d991e3b](https://github.com/trycua/cua/commit/d991e3b4cc229881a6b5a3018956668a14b61e5b))
* **spaces:** start a run and reply to it from the app (agents.start, agents.message) (CUA-2347) ([#6005](https://github.com/trycua/cua/issues/6005)) ([06afb7c](https://github.com/trycua/cua/commit/06afb7cda6cbc80e3aadbb7122a9d06338fc4f8f))
* **spaces:** thread view with a floating mini-player on the Space page (CUA-2480) ([#6059](https://github.com/trycua/cua/issues/6059)) ([6cd675e](https://github.com/trycua/cua/commit/6cd675e8ce2c949d155a562a328070a77a7174a4))


### Bug Fixes

* **agents:** import the Claude Code sign-in instead of running claude setup-token ([#6136](https://github.com/trycua/cua/issues/6136)) ([08a2f0d](https://github.com/trycua/cua/commit/08a2f0df1cf2ac61014b8c49c700fc5c7a277cb9))
* **spaces-macos:** install-local.sh says a locked Keychain is locked, not new (CUA-2213) ([#5883](https://github.com/trycua/cua/issues/5883)) ([fd93182](https://github.com/trycua/cua/commit/fd93182fcfee4f178e881cefb8e8cb9202f83150))
* **spaces-macos:** the host service never checks in as the app (Cua Spaces could not be reopened) ([#6057](https://github.com/trycua/cua/issues/6057)) ([e337937](https://github.com/trycua/cua/commit/e3379370551ac1db9ea0345d97344424bee4b2f2))
* **spaces-macos:** the host service restarts onto an updated app (CUA-2457) ([#6054](https://github.com/trycua/cua/issues/6054)) ([dacf7e7](https://github.com/trycua/cua/commit/dacf7e70d29126074aa561cf2603b23ff9831a15))
* **spaces:** app icon keycap 20% larger inside the squircle (CUA-2369) ([#6017](https://github.com/trycua/cua/issues/6017)) ([97e96b0](https://github.com/trycua/cua/commit/97e96b00ab4f1ce78d58bf58b27ed99fddf722d0))
* **spaces:** honest numbers in a Space's resources dialog ([#6058](https://github.com/trycua/cua/issues/6058)) ([9c7d8b5](https://github.com/trycua/cua/commit/9c7d8b5c4a4e945f0c2c740166a02787b13ba03f))
* **spaces:** picture in picture hands the live desktop back; the ⋯ menu no longer blacks it out (CUA-2473) ([#6055](https://github.com/trycua/cua/issues/6055)) ([3d6be51](https://github.com/trycua/cua/commit/3d6be5173e4feb3e0b2f5c303e3196216d33d216))
* **spaces:** retry 'too many requests' and say so in plain words (CUA-2275) ([#5929](https://github.com/trycua/cua/issues/5929)) ([c421b1c](https://github.com/trycua/cua/commit/c421b1caa948c3f54f72425d70c0891ac08074d0))
* **spaces:** show a machine's shared desktop in its Machines row instead of "No Spaces" ([#6084](https://github.com/trycua/cua/issues/6084)) ([d537387](https://github.com/trycua/cua/commit/d5373879e9e0baf5a63999ac4d26902340c0ce20))


### Performance Improvements

* **spaces:** a Space starting or stopping on another computer shows within a second, pushed by the daemon ([#5915](https://github.com/trycua/cua/issues/5915)) ([74a6057](https://github.com/trycua/cua/commit/74a6057dba1bbb04ff624ef92685366307f79e2d))

## [0.16.0](https://github.com/trycua/cua/compare/cua-spaces-v0.15.0...cua-spaces-v0.16.0) (2026-10-25)


### Features

* **spaces:** link System Status from Help, Settings About and the troubleshoot guide (CUA-2228) ([#5902](https://github.com/trycua/cua/issues/5902)) ([aab2775](https://github.com/trycua/cua/commit/aab27757205bf1dba41e9ea4d91df61a22b92764))
* **spaces:** new app icon, the terracotta koala keycap ([#5914](https://github.com/trycua/cua/issues/5914)) ([ef78ec8](https://github.com/trycua/cua/commit/ef78ec83775111c9f9ed12dc97cb265d05919e4c))
* **spaces:** onboarding v2 PostHog funnel events (CUA-2292) ([#5951](https://github.com/trycua/cua/issues/5951)) ([feafec6](https://github.com/trycua/cua/commit/feafec648a406d0cffba14c0b4d84aaa29662f86))


### Bug Fixes

* **cua-cli:** Cua Spaces Local's hints and errors name cua-local, not cua ([#5892](https://github.com/trycua/cua/issues/5892)) ([5309f1e](https://github.com/trycua/cua/commit/5309f1edd49be0edd06a6f0a91c5a171f3f29be2))
* **spaces-macos:** uninstall-local.sh also removes the Local preferences, caches and web view data (CUA-2207) ([#5880](https://github.com/trycua/cua/issues/5880)) ([929be2a](https://github.com/trycua/cua/commit/929be2a6766229fceb54686f039b90ac09d275a6))
* **spaces-macos:** uninstall-local.sh takes this Mac off the relay and Local's entries out of your coding agents (CUA-2212, CUA-2222) ([#5882](https://github.com/trycua/cua/issues/5882)) ([b43f30b](https://github.com/trycua/cua/commit/b43f30bd667ebba0c188f6cce541124c3fd5703d))
* **spaces:** "Skip for now" sticks across launches, and Local's agent setup names are guarded (CUA-2221) ([#5889](https://github.com/trycua/cua/issues/5889)) ([59cf287](https://github.com/trycua/cua/commit/59cf2877722c49671ebf7b697cec706fa71ef00f))
* **spaces:** app icon gets its own charcoal background, so macOS 26 stops adding a grey plate (CUA-2244) ([#5924](https://github.com/trycua/cua/issues/5924)) ([c9a8ead](https://github.com/trycua/cua/commit/c9a8eadb93fb8215522c4716cbcfc9a014615f6a))
* **spaces:** Cua Spaces Local uses the bundle id com.trycua.spaces.macos.local ([#5884](https://github.com/trycua/cua/issues/5884)) ([152a565](https://github.com/trycua/cua/commit/152a5653b482cbfbd01520343d0f6243f1fca467))
* **spaces:** dogfooding polish (welcome copy first) ([#5893](https://github.com/trycua/cua/issues/5893)) ([928fe85](https://github.com/trycua/cua/commit/928fe850d48b3a9d591ba7b18e93fd4f8db239a1))
* **spaces:** never show an empty Spaces page while computers are still answering ([#5905](https://github.com/trycua/cua/issues/5905)) ([a0f98b1](https://github.com/trycua/cua/commit/a0f98b1a35dcce9aac11653efab82a9972484aad))
* **spaces:** sign-in that never comes back offers a code (CUA-2291) ([#5950](https://github.com/trycua/cua/issues/5950)) ([3cc240d](https://github.com/trycua/cua/commit/3cc240d9f2f2c3aefc670fc20ee915f5ec96372b))
* **spaces:** signing in as another account recovers the daemon session, host registration and mesh key (CUA-2295) ([#5961](https://github.com/trycua/cua/issues/5961)) ([3c0c264](https://github.com/trycua/cua/commit/3c0c26456d176672b5ce6880e0f80eac3b51c00e))
* **spaces:** submit again when notarytool crashes before it returns a submission id ([#5874](https://github.com/trycua/cua/issues/5874)) ([411c273](https://github.com/trycua/cua/commit/411c273b16c38652a5ec16ec98a5c110fe70711b))
* **spaces:** the notch counts only running or starting Spaces and collapses at zero ([#5872](https://github.com/trycua/cua/issues/5872)) ([3a31781](https://github.com/trycua/cua/commit/3a317816793479208da4c7b138680f9a438de6d6))
* **spaces:** the permissions guide closes itself once access is granted (CUA-2274) ([#5927](https://github.com/trycua/cua/issues/5927)) ([80146f5](https://github.com/trycua/cua/commit/80146f54f52bc7864b657a81a817a6eaeefde64c))
* **spaces:** the web page's usage signals reach the SwiftUI app before Settings is opened (CUA-2291) ([#5953](https://github.com/trycua/cua/issues/5953)) ([c3addc0](https://github.com/trycua/cua/commit/c3addc03209690fdc77911dcc46738e9070c72a8))

## [0.15.0](https://github.com/trycua/cua/compare/cua-spaces-v0.14.0...cua-spaces-v0.15.0) (2026-10-24)


### Features

* **cua-home:** CuaChannel, the names that keep Cua Spaces Local apart from stable (CUA-1776) ([#5800](https://github.com/trycua/cua/issues/5800)) ([e896967](https://github.com/trycua/cua/commit/e896967501382d6dc26ef6d96282c0f8af882648))
* **spaces:** agent-first onboarding and a quieter Home ([#5869](https://github.com/trycua/cua/issues/5869)) ([be2dad3](https://github.com/trycua/cua/commit/be2dad3345b53b6195192505a63db0538fcc035d))


### Bug Fixes

* **spaces-macos:** bundle cua 0.9.0 in Cua Spaces ([#5873](https://github.com/trycua/cua/issues/5873)) ([c74795a](https://github.com/trycua/cua/commit/c74795a3d558a67a350d0b08ce3ed5966d09eb66))
* **spaces-macos:** run cua-spacesd from Contents/Helpers so opening the app shows a window ([#5871](https://github.com/trycua/cua/issues/5871)) ([92c4cbe](https://github.com/trycua/cua/commit/92c4cbe2241190b5f5a1488ba2a94859e7e51829))

## [0.14.0](https://github.com/trycua/cua/compare/cua-spaces-v0.13.1...cua-spaces-v0.14.0) (2026-10-24)


### Features

* compat gateways for E2B and Daytona, Hetzner as your own cloud, the elastic pool, cua share and the public relay ([#5778](https://github.com/trycua/cua/issues/5778)) ([d4f3f80](https://github.com/trycua/cua/commit/d4f3f8063d7b30a3b3bda2b4c05c565a9dfcb460))
* **spaces:** onboarding agents step: pick any agents or none, per computer, with Codex's ChatGPT sign-in (CUA-1995) ([#5707](https://github.com/trycua/cua/issues/5707)) ([4a44f4d](https://github.com/trycua/cua/commit/4a44f4d39677c2d906d588b5b205a85aa8353354))


### Bug Fixes

* **cua:** stabilize the known flaky release-gate tests ([#5538](https://github.com/trycua/cua/issues/5538)) ([c3b557e](https://github.com/trycua/cua/commit/c3b557e1dced1238bf5b479af876aad9ea409498))
* **spaces-macos:** bundle cua 0.8.0 in Cua Spaces ([#5811](https://github.com/trycua/cua/issues/5811)) ([c9321b9](https://github.com/trycua/cua/commit/c9321b92679305f103f5ffb336e953d788b1af80))
* **spaces-macos:** restart a daemon that dies before it is watched; stable create-watchdog tests ([#5825](https://github.com/trycua/cua/issues/5825)) ([f06f203](https://github.com/trycua/cua/commit/f06f203291c6c5a12e7c9134ec6b1b918acaf5d1))

## [0.13.1](https://github.com/trycua/cua/compare/cua-spaces-v0.13.0...cua-spaces-v0.13.1) (2026-10-22)


### Bug Fixes

* **spaces-macos:** newer-Cua note with a real action, shared desktop listed first, bundle new cua in Cua Spaces (CUA-1989) ([#5702](https://github.com/trycua/cua/issues/5702)) ([b131466](https://github.com/trycua/cua/commit/b131466103eccede0c65213a59ef2d082813fb9e))
* **spaces:** show every sign-in state, with a reason and Try again ([#5708](https://github.com/trycua/cua/issues/5708)) ([c2a21e7](https://github.com/trycua/cua/commit/c2a21e764e2cc8b3a0a187aa9ca7d688265fe389))

## [0.13.0](https://github.com/trycua/cua/compare/cua-spaces-v0.12.1...cua-spaces-v0.13.0) (2026-10-22)


### Features

* **spaces-macos:** run the host service as the Cua Spaces app itself, one name in System Settings (CUA-1885) ([#5494](https://github.com/trycua/cua/issues/5494)) ([cd134c2](https://github.com/trycua/cua/commit/cd134c2431ee9c88118080b5a40a0b120eaaecd1))

## [0.12.1](https://github.com/trycua/cua/compare/cua-spaces-v0.12.0...cua-spaces-v0.12.1) (2026-10-20)


### Bug Fixes

* **spaces-macos:** document the failed-payment notice and plain plan errors ([#5632](https://github.com/trycua/cua/issues/5632)) ([fe6498d](https://github.com/trycua/cua/commit/fe6498dbfa0869a1a64f45376c0bb411fa12f34c))

## [0.12.0](https://github.com/trycua/cua/compare/cua-spaces-v0.11.0...cua-spaces-v0.12.0) (2026-10-20)


### Features

* **spaces:** core returns message codes for teleport opt-ins (CUA-1928) ([#5599](https://github.com/trycua/cua/issues/5599)) ([12720d6](https://github.com/trycua/cua/commit/12720d6ab44e99550728d3b54500004b85183046))
* **spaces:** core returns message codes for the sidebar (CUA-1928) ([#5608](https://github.com/trycua/cua/issues/5608)) ([4cddeec](https://github.com/trycua/cua/commit/4cddeec8308871eedb0f26e57f76f3fff065505c))
* **spaces:** each computer's issues on the Machines page from its own health checks, cua doctor --machine (CUA-1820) ([#5379](https://github.com/trycua/cua/issues/5379)) ([904436a](https://github.com/trycua/cua/commit/904436adc45435959566f911290d9e56dd79c516))

## [0.11.0](https://github.com/trycua/cua/compare/cua-spaces-v0.10.0...cua-spaces-v0.11.0) (2026-10-20)


### Features

* **spaces:** "remote hours" everywhere users see it; self-hosting under Settings → Advanced ([#5461](https://github.com/trycua/cua/issues/5461)) ([b9f1874](https://github.com/trycua/cua/commit/b9f1874ba871a13b9e8efc772cb39472a9b0dd58))
* **spaces:** one first run everywhere: connect your agent, then This Mac is your first Space (0.10.0) ([#5462](https://github.com/trycua/cua/issues/5462)) ([c4b4b09](https://github.com/trycua/cua/commit/c4b4b0922f7f0c4d87982a972eea0a0c073e5883))
* **spaces:** processor, memory and disk on Home, a Space's page and the menu bar (CUA-1880) ([#5458](https://github.com/trycua/cua/issues/5458)) ([4690709](https://github.com/trycua/cua/commit/46907096b3511b13db00150f197647800871a72d))
* **spaces:** resources view, daemon resource sampler, relay summaries, CLI columns and SDK resources API (CUA-1880) ([#5469](https://github.com/trycua/cua/issues/5469)) ([5380f80](https://github.com/trycua/cua/commit/5380f800502440243ec6db76e99f731b0e853b29))
* **spaces:** second-agent and risky-action prompts for This Mac ([#5459](https://github.com/trycua/cua/issues/5459)) ([41648bc](https://github.com/trycua/cua/commit/41648bc84e65d21223db86e01075740e74480f06))
* **telemetry:** link signed-in usage data to an opaque account id, off until the policy is published (CUA-1881) ([#5472](https://github.com/trycua/cua/issues/5472)) ([911fc16](https://github.com/trycua/cua/commit/911fc16042b2f7327947f47dd935095e174e6b1c))


### Bug Fixes

* **sdk:** delete the Fleet SDK, pools and claims from the Rust SDK, cua-sandbox, Cua Bench and the apps (CUA-1836) ([#5488](https://github.com/trycua/cua/issues/5488)) ([348c47c](https://github.com/trycua/cua/commit/348c47cc30b1d222844480838ccc4acf53f7a511))
* **spaces:** honest Done screen that sees the CLI and sign-in you already have (CUA-1862) ([#5447](https://github.com/trycua/cua/issues/5447)) ([bea1cfd](https://github.com/trycua/cua/commit/bea1cfd3f55b36af6f1d3d290e67d316dfecf5ff))
* **spaces:** Linux Share in remote desktops asks for the password, says what to do when it cannot, and cua_share says why it failed (CUA-1725, CUA-1855) ([#5273](https://github.com/trycua/cua/issues/5273)) ([522e032](https://github.com/trycua/cua/commit/522e032fb3ac340aca1f0e1301413d7f08839e31))
* **spaces:** say computer instead of machine (CUA-1863) ([#5508](https://github.com/trycua/cua/issues/5508)) ([5cbe31c](https://github.com/trycua/cua/commit/5cbe31c7109fa70eb596b6bde3b5964449e8676e))

## [0.10.0](https://github.com/trycua/cua/compare/cua-spaces-v0.9.2...cua-spaces-v0.10.0) (2026-10-19)


### Features

* **spaces:** join with a code and a cua://add deep link (CUA-1772) ([#5316](https://github.com/trycua/cua/issues/5316)) ([c195318](https://github.com/trycua/cua/commit/c195318010ab05638076ad22d8bd53d0e2dd7ac1))
* **spaces:** T3-style in-app updates on macOS, Windows and Linux (CUA-1780) ([#5326](https://github.com/trycua/cua/issues/5326)) ([a6de100](https://github.com/trycua/cua/commit/a6de100971b217395cad6445f5ec547cdef5c3e8))


### Bug Fixes

* **cua-agent-setup:** set up Claude Code on Windows from the app (CUA-1703) ([#5261](https://github.com/trycua/cua/issues/5261)) ([d6cb68a](https://github.com/trycua/cua/commit/d6cb68a27d2226ca5e412e04aded97fbc5f31812))
* **cua-auth:** never wait on a macOS keychain prompt without a terminal ([#5427](https://github.com/trycua/cua/issues/5427)) ([04f75fa](https://github.com/trycua/cua/commit/04f75fa0d34c842e6e204ff69670ae49a397640e))
* **cua-cli:** open the sign-in URL on Windows without cmd.exe (CUA-1701) ([#5260](https://github.com/trycua/cua/issues/5260)) ([d6cb68a](https://github.com/trycua/cua/commit/d6cb68a27d2226ca5e412e04aded97fbc5f31812))
* **cua-driver, spacesd:** say why a Windows desktop can't be captured when locked or RDP is disconnected (CUA-1727) ([#5266](https://github.com/trycua/cua/issues/5266)) ([d6cb68a](https://github.com/trycua/cua/commit/d6cb68a27d2226ca5e412e04aded97fbc5f31812))
* **cua-host:** Windows unattended access without admin rights (CUA-1702) ([#5262](https://github.com/trycua/cua/issues/5262)) ([d6cb68a](https://github.com/trycua/cua/commit/d6cb68a27d2226ca5e412e04aded97fbc5f31812))
* **cua-spaces:** install or start Docker Desktop from New Space on Windows (CUA-1723) ([#5265](https://github.com/trycua/cua/issues/5265)) ([d6cb68a](https://github.com/trycua/cua/commit/d6cb68a27d2226ca5e412e04aded97fbc5f31812))
* **cua-spaces:** keep a create on another machine alive while it downloads (CUA-1760) ([#5295](https://github.com/trycua/cua/issues/5295)) ([d6cb68a](https://github.com/trycua/cua/commit/d6cb68a27d2226ca5e412e04aded97fbc5f31812))
* **cua-spaces:** onboarding This machine Continue button, launch at login default, static prompts ([#5317](https://github.com/trycua/cua/issues/5317)) ([861c4b0](https://github.com/trycua/cua/commit/861c4b0f9e74fc51935333692374b8bb4d8618da))
* **cua-spaces:** sign-in completes after a retried browser sign-in (CUA-1728) ([#5268](https://github.com/trycua/cua/issues/5268)) ([d6cb68a](https://github.com/trycua/cua/commit/d6cb68a27d2226ca5e412e04aded97fbc5f31812))
* **install.ps1:** put cua on PATH and install the app by default on Windows (CUA-1704) ([#5263](https://github.com/trycua/cua/issues/5263)) ([d6cb68a](https://github.com/trycua/cua/commit/d6cb68a27d2226ca5e412e04aded97fbc5f31812))
* **spaces-desktop:** send first-run, sign-in and Space events on Windows and Linux (CUA-1739) ([#5277](https://github.com/trycua/cua/issues/5277)) ([d6cb68a](https://github.com/trycua/cua/commit/d6cb68a27d2226ca5e412e04aded97fbc5f31812))
* **spaces-desktop:** uninstall stops and removes the Windows host service (CUA-1740) ([#5276](https://github.com/trycua/cua/issues/5276)) ([d6cb68a](https://github.com/trycua/cua/commit/d6cb68a27d2226ca5e412e04aded97fbc5f31812))
* **spaces:** prefill the computer name and explain host setup in plain words (CUA-1862) ([#5440](https://github.com/trycua/cua/issues/5440)) ([9215d41](https://github.com/trycua/cua/commit/9215d41ae20f92e80fdd867f5ca07ca2d36e6137))
* **spaces:** rc.2 smoke fixes: Continue on This machine, example prompts, update defaults, plain errors (CUA-1816) ([#5367](https://github.com/trycua/cua/issues/5367)) ([9fd19f3](https://github.com/trycua/cua/commit/9fd19f31db4d05196e7ea2775063bb2b1322b607))
* **spaces:** refuse a Windows VM create without QEMU before the 6 GB pull (CUA-1761) ([#5294](https://github.com/trycua/cua/issues/5294)) ([d6cb68a](https://github.com/trycua/cua/commit/d6cb68a27d2226ca5e412e04aded97fbc5f31812))
* **spaces:** say why a Space stopped on its own (out of memory) (CUA-1759) ([#5303](https://github.com/trycua/cua/issues/5303)) ([9737d6f](https://github.com/trycua/cua/commit/9737d6f22bad592038335fd156d1e02766fe768b))
* stop Cua Cloud (on="cloud") with a clear "Cua Cloud has ended" error (CUA-1854) ([#5415](https://github.com/trycua/cua/issues/5415)) ([5d78ec8](https://github.com/trycua/cua/commit/5d78ec8b7705d942a3d260b276bcce76614a634c))

## [0.9.2](https://github.com/trycua/cua/compare/cua-spaces-v0.9.1...cua-spaces-v0.9.2) (2026-10-15)


### Bug Fixes

* **spaces:** one-time migration turns Space sharing on for 0.9.0 settings (CUA-1668) ([#5225](https://github.com/trycua/cua/issues/5225)) ([749636a](https://github.com/trycua/cua/commit/749636a5df27e773aaeee03baf083e9761a7f99d))

## [0.9.1](https://github.com/trycua/cua/compare/cua-spaces-v0.9.0...cua-spaces-v0.9.1) (2026-10-15)


### Bug Fixes

* **cua-spaces:** show a create's real stages and download progress, also on another machine ([#5198](https://github.com/trycua/cua/issues/5198)) ([13facff](https://github.com/trycua/cua/commit/13facfffdd95927ebac4218f10b8275d69f40759))
* **cua-spaces:** typed resource values, the generated Space name, and picking saved passwords ([#5205](https://github.com/trycua/cua/issues/5205)) ([a14eadd](https://github.com/trycua/cua/commit/a14eadd3b8a563dc4b73d58ff07cd4a2df1a9dc1))
* **spaces:** follow window drags when the notch setting turns on live (CUA-1618) ([#5189](https://github.com/trycua/cua/issues/5189)) ([29598e2](https://github.com/trycua/cua/commit/29598e25ba607bfb65e80c4acd49b8c4696edd69))
* **spaces:** list only Spaces in the notch, never the machines that provide them ([#5190](https://github.com/trycua/cua/issues/5190)) ([1ed129f](https://github.com/trycua/cua/commit/1ed129f64eceaa97cb9f0a082d91512f58f523a7))
* **spaces:** one machine state in both UIs, from the core (CUA-1617) ([#5188](https://github.com/trycua/cua/issues/5188)) ([f820274](https://github.com/trycua/cua/commit/f8202745a66a844bbafc4811878f3a43da0c36fb))
* **spaces:** open a notification to read it in full (CUA-1636) ([#5196](https://github.com/trycua/cua/issues/5196)) ([4582261](https://github.com/trycua/cua/commit/45822615665bb09585b7d0aa1faaaca99f65ca11))
* **spaces:** Teleport's review says what happens for "Just the app" (CUA-1616) ([#5187](https://github.com/trycua/cua/issues/5187)) ([a8d9f38](https://github.com/trycua/cua/commit/a8d9f38ff49f5f0ed8c5fd9681945f3aa97491ae))
* **spaces:** turn Space sharing on by default ([#5218](https://github.com/trycua/cua/issues/5218)) ([8049050](https://github.com/trycua/cua/commit/8049050559f77647f08c78fc276a70f19a660a7f))
* **spaces:** Upgrade falls back to the account app's billing page (CUA-1515) ([#5128](https://github.com/trycua/cua/issues/5128)) ([4b37441](https://github.com/trycua/cua/commit/4b37441420ca4c5fe09ac4fee575e9db221b410b))

## [0.9.0](https://github.com/trycua/cua/compare/cua-spaces-v0.8.0...cua-spaces-v0.9.0) (2026-10-14)


### Features

* **spaces:** drag a window onto a Space tile in the New UI to teleport it (CUA-1511) ([#5099](https://github.com/trycua/cua/issues/5099)) ([f157d9c](https://github.com/trycua/cua/commit/f157d9c2a91657ba5afd9ba07b34501629951bbe))
* **spaces:** New UI on by default for Beta (0.8.1), saved only as an explicit choice (CUA-1514) ([#5108](https://github.com/trycua/cua/issues/5108)) ([3eb7c09](https://github.com/trycua/cua/commit/3eb7c09ce3cd343cf4e1d5b2dba7ce49c6e47989))
* **spaces:** real Teams screen, api.cua.ai and app.cua.ai (0.8.1) ([#5113](https://github.com/trycua/cua/issues/5113)) ([8c02482](https://github.com/trycua/cua/commit/8c02482e3d10e67f1b7a084aa83ecb5b4eae03c4))


### Bug Fixes

* **spaces:** drop the last run.cua.ai billing link from the Swift fixture ([8c02482](https://github.com/trycua/cua/commit/8c02482e3d10e67f1b7a084aa83ecb5b4eae03c4))
* **spaces:** same checklist count and every machine in every UI ([#5106](https://github.com/trycua/cua/issues/5106)) ([ff6079b](https://github.com/trycua/cua/commit/ff6079bef5b6089a5ef649c9447e441c72c9519b))
* **spaces:** Teams clients use Keycloak orgs via the Spaces API ([#5157](https://github.com/trycua/cua/issues/5157)) ([49a89ff](https://github.com/trycua/cua/commit/49a89ff38a06e5b17413d52d2cf6534a13cdba7f))
* **spaces:** the apps stop calling the retired run.cua.ai (CUA-1515) ([#5098](https://github.com/trycua/cua/issues/5098)) ([499130b](https://github.com/trycua/cua/commit/499130b2cb1394e973eafd286b4377beec847ab5))

## [0.8.0](https://github.com/trycua/cua/compare/cua-spaces-v0.7.2...cua-spaces-v0.8.0) (2026-10-13)


### Features

* **cua:** CUA_ENV=staging targets the Cua staging deployment (CUA-1395) ([#5013](https://github.com/trycua/cua/issues/5013)) ([72f329d](https://github.com/trycua/cua/commit/72f329d85246c42458b900d6b21b8cd34b830d05))
* **spaces-macos:** Machines page, Get started checklist, ⌘K palette, ⌘1-4 (CUA-1412) ([#5035](https://github.com/trycua/cua/issues/5035)) ([5b4a16a](https://github.com/trycua/cua/commit/5b4a16a522c71a3d154cea251b87225750a17fdc))
* **spaces-macos:** open the New UI from the notch and menu bar (CUA-1407) ([#5031](https://github.com/trycua/cua/issues/5031)) ([e088b19](https://github.com/trycua/cua/commit/e088b19c3c68b1a863a4af190f1d7ba20d6791b1))
* **spaces-macos:** passphrase setup and unlock in the New UI (CUA-1411) ([#5032](https://github.com/trycua/cua/issues/5032)) ([f982ea0](https://github.com/trycua/cua/commit/f982ea064bb1f6e29f6f2004e5021407f7006320))
* **spaces-macos:** run conversation timeline in the SwiftUI app (CUA-1413) ([#5028](https://github.com/trycua/cua/issues/5028)) ([75a81cf](https://github.com/trycua/cua/commit/75a81cf81629408f428139374b161d4c078eb708))
* **spaces-web:** persistent agent Memory, Routines and Access in the React UI (CUA-1408) ([#5033](https://github.com/trycua/cua/issues/5033)) ([541abc5](https://github.com/trycua/cua/commit/541abc55c64bdce0832e43d1002d6571407c098f))
* **spaces:** add a machine by link or QR code in the app (CUA-1358) ([#5006](https://github.com/trycua/cua/issues/5006)) ([a10b913](https://github.com/trycua/cua/commit/a10b91323d7082a2bb28fce3eb77c68dbcf9d45a))
* **spaces:** empty home with one-click Linux and macOS create ([#4870](https://github.com/trycua/cua/issues/4870)) ([2e4736b](https://github.com/trycua/cua/commit/2e4736b3ebff61ef99e8c0c74270b5cd75894643))
* **spaces:** new shared UI — React web UI in the Mac app and an Electron app (preview) ([#4893](https://github.com/trycua/cua/issues/4893)) ([7cc4bd0](https://github.com/trycua/cua/commit/7cc4bd0bfc3ce1a3246ae47fe02948dc9f64f010))
* **spaces:** presence cursors over the React video and window-drag teleport in Electron (CUA-1414) ([#5030](https://github.com/trycua/cua/issues/5030)) ([a77bd52](https://github.com/trycua/cua/commit/a77bd52c0e6132da280f8db61e2f4afa24105648))
* **spaces:** register the ⌘⇧Space global shortcut on macOS (CUA-1415) ([#5026](https://github.com/trycua/cua/issues/5026)) ([41047e2](https://github.com/trycua/cua/commit/41047e23d469b4e9b7dfd32331210692746cd8d7))
* **spaces:** relay usage row and allowance notice on the Mac app (CUA-1410) ([#5034](https://github.com/trycua/cua/issues/5034)) ([a329fcf](https://github.com/trycua/cua/commit/a329fcf435191655a8dc8271c0df9ea824c2b564))


### Bug Fixes

* **cua-spaces-macos:** ask before installing cua and adding it to PATH ([#5039](https://github.com/trycua/cua/issues/5039)) ([80ae9a4](https://github.com/trycua/cua/commit/80ae9a47ad9998a819bd5636b84e7eccb4a15841))
* **macos:** offer retry when stream provider creation fails ([#4807](https://github.com/trycua/cua/issues/4807)) ([8154096](https://github.com/trycua/cua/commit/81540962dbfbb0f9566cef8607288f3afdf65dd2))
* **macos:** refresh open detail after device approval ([#4794](https://github.com/trycua/cua/issues/4794)) ([59e372e](https://github.com/trycua/cua/commit/59e372ec6b29f05b3ae107e7c405fbf8f1fb81d1))
* **spaces-macos:** hit-test the notch tab as drawn, not at its widest ([#4611](https://github.com/trycua/cua/issues/4611)) ([a0394a6](https://github.com/trycua/cua/commit/a0394a648bc88af50c26d2a4c9e270186096e82a)), closes [#4610](https://github.com/trycua/cua/issues/4610)
* **spaces-macos:** keep the notch panel's search inside the glass panel ([#4847](https://github.com/trycua/cua/issues/4847)) ([384f0b3](https://github.com/trycua/cua/commit/384f0b3b28097a4aee90fb848f5348061e345fde)), closes [#4644](https://github.com/trycua/cua/issues/4644)
* **spaces-macos:** New UI (preview) replaces the main window instead of adding one ([#5054](https://github.com/trycua/cua/issues/5054)) ([d35d1cc](https://github.com/trycua/cua/commit/d35d1ccd08b266af28149f1afd200eeffbf2bf76))
* **spaces-macos:** open the viewer when ready, let the Space toolbar overflow, and unclip onboarding ([#5016](https://github.com/trycua/cua/issues/5016)) ([0f92100](https://github.com/trycua/cua/commit/0f921000ba7721ffc7be8b563dbb96ef8b3d543c))
* **spaces-macos:** send Command chords to the Space while the viewer has the keyboard ([#4848](https://github.com/trycua/cua/issues/4848)) ([f2b32eb](https://github.com/trycua/cua/commit/f2b32eb2d854cea6d0aa450e44fbac9983b063f6)), closes [#4609](https://github.com/trycua/cua/issues/4609)
* **spaces-macos:** stack empty-home tiles when the detail pane is narrow ([#4912](https://github.com/trycua/cua/issues/4912)) ([5274342](https://github.com/trycua/cua/commit/5274342fbf66ca2998325be5e900299406ca8650))
* **spaces:** leave the machines that provide Spaces out of the menu bar count ([#5050](https://github.com/trycua/cua/issues/5050)) ([97b2394](https://github.com/trycua/cua/commit/97b2394fc1173588e04af6901385a167d7f89029))
* **spaces:** preserve live OS metadata and show unknown honestly ([#4671](https://github.com/trycua/cua/issues/4671)) ([f25fe36](https://github.com/trycua/cua/commit/f25fe3691e651cc8ac6adf92931940ed25d9a6bb))
* **spaces:** report directory refresh failures ([#4716](https://github.com/trycua/cua/issues/4716)) ([1f96a4b](https://github.com/trycua/cua/commit/1f96a4bf0e3f02dcf79ab83d78a4fc9c017d24ff))
* **spaces:** show the runtime-inclusive Linux disk footprint ([#5038](https://github.com/trycua/cua/issues/5038)) ([a3f9a25](https://github.com/trycua/cua/commit/a3f9a2595f5358b78d3ba03a7657ac127ef43f2e))

## [0.7.2](https://github.com/trycua/cua/compare/cua-spaces-v0.7.1...cua-spaces-v0.7.2) (2026-10-05)


### Bug Fixes

* **spaces-macos:** ship the bundled cua SDK's sign-in refresh fixes ([#4645](https://github.com/trycua/cua/issues/4645)) ([b930198](https://github.com/trycua/cua/commit/b930198a23381f2f25205a61c64ece045aed7b44))

## [0.7.1](https://github.com/trycua/cua/compare/cua-spaces-v0.7.0...cua-spaces-v0.7.1) (2026-10-05)


### Bug Fixes

* **spaces-macos:** list relay machines after an update that misses the daemon handoff ([#4625](https://github.com/trycua/cua/issues/4625)) ([b05ce71](https://github.com/trycua/cua/commit/b05ce7166fb953fe69b157e66ae27e6d637d2e03))

## [0.7.0](https://github.com/trycua/cua/compare/cua-spaces-v0.6.1...cua-spaces-v0.7.0) (2026-10-03)


### Features

* **cua-spaces:** drag-the-key DMG installer and keycap app icon ([#4558](https://github.com/trycua/cua/issues/4558)) ([66ab76b](https://github.com/trycua/cua/commit/66ab76b656a8017715c487708184050b71d4618f))


### Bug Fixes

* **spaces-macos:** ask to relaunch when the app was replaced under it, instead of a failing update ([#4569](https://github.com/trycua/cua/issues/4569)) ([5d1b240](https://github.com/trycua/cua/commit/5d1b240f7172e0b570fd1466072e0bd876e3a5b7))
* **spaces-macos:** drop the New Space button beside a machine's not-sharing note ([#4565](https://github.com/trycua/cua/issues/4565)) ([2400bbe](https://github.com/trycua/cua/commit/2400bbefdb9adb5b5eee0aca2e978a0708567d41))
* **spaces-macos:** pause relay sharing while signed out; allow both settings off ([#4570](https://github.com/trycua/cua/issues/4570)) ([9206f15](https://github.com/trycua/cua/commit/9206f15d4b7c6887271e0219609b1a78bc48b04d))

## [0.6.1](https://github.com/trycua/cua/compare/cua-spaces-v0.6.0...cua-spaces-v0.6.1) (2026-10-03)


### Bug Fixes

* **spaces:** classify host access by route; collapse and page the This machine log ([#4540](https://github.com/trycua/cua/issues/4540)) ([ab8239a](https://github.com/trycua/cua/commit/ab8239a076c5681f8e8a51902d2ed2b38b531433))

## [0.6.0](https://github.com/trycua/cua/compare/cua-spaces-v0.5.0...cua-spaces-v0.6.0) (2026-10-03)


### Features

* **spaces-macos:** list your machines before this Mac is enrolled, and explain machines that keep their desktop private ([#4511](https://github.com/trycua/cua/issues/4511)) ([379085c](https://github.com/trycua/cua/commit/379085c5e267451db8d52989f47bd9fb85ab38ef))


### Bug Fixes

* **spaces-macos:** make a spare Mac a Spaces host you can use from another Mac ([#4512](https://github.com/trycua/cua/issues/4512)) ([410578a](https://github.com/trycua/cua/commit/410578a4a18e91fbee5d0a169342e3fb669a5bb9))

## [0.5.0](https://github.com/trycua/cua/compare/cua-spaces-v0.4.0...cua-spaces-v0.5.0) (2026-10-03)


### Features

* **spaces-macos:** a built-in gVisor Linux runtime, so Linux Spaces need no Docker on a Mac ([#4493](https://github.com/trycua/cua/issues/4493)) ([7d4fbac](https://github.com/trycua/cua/commit/7d4fbac7f7eaa2d2d9807bd1c320635f21aee2d7))


### Bug Fixes

* **telemetry:** record signed_in for every sign-in, not only the first run ([#4492](https://github.com/trycua/cua/issues/4492)) ([41c34cb](https://github.com/trycua/cua/commit/41c34cb0d704d816e612dd3f9d0c816cdfacf178))

## [0.4.0](https://github.com/trycua/cua/compare/cua-spaces-v0.3.1...cua-spaces-v0.4.0) (2026-10-03)


### Features

* **spaces-macos:** host setup that just works, your other Mac in Run on, and a built-in Lume ([#4489](https://github.com/trycua/cua/issues/4489)) ([5748bc5](https://github.com/trycua/cua/commit/5748bc5637b0fb4745f0f2160794b0b24f9c5caa))


### Bug Fixes

* **spaces-macos:** sign in inline and retry transient failures in host setup ([#4490](https://github.com/trycua/cua/issues/4490)) ([a129ab6](https://github.com/trycua/cua/commit/a129ab6a5a2e10e50271e27a157fd3afcdd424a4))

## [0.3.1](https://github.com/trycua/cua/compare/cua-spaces-v0.3.0...cua-spaces-v0.3.1) (2026-10-02)


### Bug Fixes

* never ship a CLI that pins an unpublished cua-spacesd ([#4473](https://github.com/trycua/cua/issues/4473)) ([da46c4b](https://github.com/trycua/cua/commit/da46c4bc85bc43f9641d3ce4b6f319e6d7b6c1a9))
* **spaces-macos:** stop the app's memory from growing without bound ([#4478](https://github.com/trycua/cua/issues/4478)) ([9313551](https://github.com/trycua/cua/commit/9313551ef3460ba9dbc035ce6528174138ab5000))

## [0.3.0](https://github.com/trycua/cua/compare/cua-spaces-v0.2.0...cua-spaces-v0.3.0) (2026-10-02)


### Features

* **keyvault:** per-app secret items with unattended locks, search and per-domain review ([#4444](https://github.com/trycua/cua/issues/4444)) ([7f1a03f](https://github.com/trycua/cua/commit/7f1a03fbc3f231b9cbd0ad99863c41bcf3c12bd0))
* **spaces:** Space thumbnails in the daemon and SDK; blurred connecting preview and an auto-connect setting ([#4442](https://github.com/trycua/cua/issues/4442)) ([7b98efd](https://github.com/trycua/cua/commit/7b98efd35b50e1ffaa796385c1d35534f8cb5bb2))


### Bug Fixes

* post-launch CI follow-ups ([#4405](https://github.com/trycua/cua/issues/4405)) ([352507b](https://github.com/trycua/cua/commit/352507b6c03162ab286b21d5ed509125cc3daece))
* **spaces-macos:** notch tiles show the OS logo and where the Space runs ([#4432](https://github.com/trycua/cua/issues/4432)) ([ec8fe1a](https://github.com/trycua/cua/commit/ec8fe1a324168a47c7916124cb663760cdf922c9))

## [0.2.0](https://github.com/trycua/cua/compare/cua-spaces-v0.1.0...cua-spaces-v0.2.0) (2026-10-02)


### Features

* merge updated sdk from cua-staging ([#4397](https://github.com/trycua/cua/issues/4397)) ([9166817](https://github.com/trycua/cua/commit/9166817485ae53f3966935c13878a8196d79a399))


### Bug Fixes

* **release:** drive Cua Spaces releases from the macOS app ([#4440](https://github.com/trycua/cua/issues/4440)) ([a605a29](https://github.com/trycua/cua/commit/a605a29f888b526b1adbddd8ec385059dec672e6))
* **spaces-macos:** access indicators, teleport progress steps, layout nits ([#4424](https://github.com/trycua/cua/issues/4424)) ([ed0a57d](https://github.com/trycua/cua/commit/ed0a57d50e02e68b9563597896ce6600205aafb0))
* **teleport:** save to Keyvault stores the teleported session ([#4422](https://github.com/trycua/cua/issues/4422)) ([3c5e5c1](https://github.com/trycua/cua/commit/3c5e5c1e677c5dbf06018d6a6e0395adc40043fe))

## [0.1.0](https://github.com/trycua/cua/compare/cua-spaces-v0.1.0...cua-spaces-v0.1.0) (2026-10-01)


### Features

* merge updated sdk from cua-staging ([#4397](https://github.com/trycua/cua/issues/4397)) ([9166817](https://github.com/trycua/cua/commit/9166817485ae53f3966935c13878a8196d79a399))

## Changelog

Release notes for the Cua Spaces desktop app (`cua-spaces-v*`: the macOS
installers and the Sparkle update feed, built by
`.github/workflows/cd-cua-spaces.yml`). Release Please drives the `cua-spaces`
component from this macOS app (`apps/cua-spaces-macos`) and owns the version
in `VERSION` and `Support/Info.plist`; the Tauri app in `apps/cua-spaces`
(`package.json`, `src-tauri/tauri.conf.json`, `src-tauri/Cargo.toml` and
`src-tauri/Cargo.lock`) shares the version but does not trigger releases.
