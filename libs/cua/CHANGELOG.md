# Changelog

## [0.37.0](https://github.com/trycua/cua/compare/cua-sdk-v0.36.39...cua-sdk-v0.37.0) (2027-01-02)


### Features

* **cua-relay:** cap all relayed traffic per month ([#11989](https://github.com/trycua/cua/issues/11989)) ([24fe780](https://github.com/trycua/cua/commit/24fe7809bad7f7a7e1d4556218803d79977852c2))
* **cua-sdk:** download a byte range of a guest file ([#11986](https://github.com/trycua/cua/issues/11986)) ([b67177a](https://github.com/trycua/cua/commit/b67177ac5fab1aaf79f0919c40e2d5f4dafb4911))


### Bug Fixes

* **cua-sdk:** report agent links without their Markdown markers ([#11966](https://github.com/trycua/cua/issues/11966)) ([330b733](https://github.com/trycua/cua/commit/330b73328e7efa796cbc57f3e7a96fb65c966dde))

## [0.36.39](https://github.com/trycua/cua/compare/cua-sdk-v0.36.38...cua-sdk-v0.36.39) (2027-01-01)


### Bug Fixes

* **cua-compat:** keep standard JWT claims when extra claims collide ([#11949](https://github.com/trycua/cua/issues/11949)) ([23d1c11](https://github.com/trycua/cua/commit/23d1c11d1030dd06b994f31e5441fc808e682988))
* **cua-spaces:** refuse a bad send_file subdirectory before reading files ([#11950](https://github.com/trycua/cua/issues/11950)) ([6e652ac](https://github.com/trycua/cua/commit/6e652ac0cf2288a192b1980a1083b99d8e08d99d))

## [0.36.38](https://github.com/trycua/cua/compare/cua-sdk-v0.36.37...cua-sdk-v0.36.38) (2027-01-01)


### Bug Fixes

* **cua-compat:** match Basic auth scheme case-insensitively in E2B envd requests ([#11944](https://github.com/trycua/cua/issues/11944)) ([9622f81](https://github.com/trycua/cua/commit/9622f81560dc48de25fba30bce5ea843871a2ee9))
* **cua-compat:** resolve numeric USER uids from /etc/passwd before su ([#11939](https://github.com/trycua/cua/issues/11939)) ([e8237bc](https://github.com/trycua/cua/commit/e8237bcac2cfee1cb52ea117192e39a5ea7ac2d5))
* **cua-spacesd-client:** wait on the flood signal, not a racing send-counter stall ([#11933](https://github.com/trycua/cua/issues/11933)) ([bb1abd9](https://github.com/trycua/cua/commit/bb1abd9838b38337fdfbc00e3f94c4061e1a37fb))
* **cua-spaces:** keep rootfs symlinks on ADD and setuid bits on COPY --chown ([#11932](https://github.com/trycua/cua/issues/11932)) ([86b07f7](https://github.com/trycua/cua/commit/86b07f7348fb30929967716b114eda93719da6a1))

## [0.36.37](https://github.com/trycua/cua/compare/cua-sdk-v0.36.36...cua-sdk-v0.36.37) (2027-01-01)


### Bug Fixes

* **cua-spaces-ext:** start a new agent home from a phone without a deleted home's access ([#11913](https://github.com/trycua/cua/issues/11913)) ([b0b0da4](https://github.com/trycua/cua/commit/b0b0da408d3d148bab2067a867ee0c5cacad5b90))
* **cua:** hide the link of a Share when it is printed ([#11904](https://github.com/trycua/cua/issues/11904)) ([1148d39](https://github.com/trycua/cua/commit/1148d39037b2164585c5e801b002168899a8bd98))

## [0.36.36](https://github.com/trycua/cua/compare/cua-sdk-v0.36.35...cua-sdk-v0.36.36) (2027-01-01)


### Bug Fixes

* **cua-compat:** keep a stopped gateway from writing over the next one's state ([#11894](https://github.com/trycua/cua/issues/11894)) ([5cbca82](https://github.com/trycua/cua/commit/5cbca82ad721b820995599086e1a6300d4b34623))
* **cua-compat:** keep PATH and give WORKDIR its owner in Daytona builds ([#11899](https://github.com/trycua/cua/issues/11899)) ([7ac8eb2](https://github.com/trycua/cua/commit/7ac8eb213173ebc030730dd72b288a0822ac8780))

## [0.36.35](https://github.com/trycua/cua/compare/cua-sdk-v0.36.34...cua-sdk-v0.36.35) (2027-01-01)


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
* **cua-spaces:** give WORKDIR directories and unpacked ADD archives their owner ([#11887](https://github.com/trycua/cua/issues/11887)) ([7f88042](https://github.com/trycua/cua/commit/7f8804286e0e6694563c9ae89f5dd1efefe70d32))
* **cua-spaces:** keep the image's own directories as they are on COPY ([#11812](https://github.com/trycua/cua/issues/11812)) ([42829b1](https://github.com/trycua/cua/commit/42829b1efed4e655249cd35dd68b2d81fe6ca758))

## [0.36.34](https://github.com/trycua/cua/compare/cua-sdk-v0.36.33...cua-sdk-v0.36.34) (2027-01-01)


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
* **cua-spaces:** apply the first .dockerignore pattern after a byte order mark ([#11763](https://github.com/trycua/cua/issues/11763)) ([ec47342](https://github.com/trycua/cua/commit/ec4734262b427ed124a32f25b14b68f71963c993))
* **cua-spaces:** use the scheme's port for stream URLs without one ([#11749](https://github.com/trycua/cua/issues/11749)) ([e034d08](https://github.com/trycua/cua/commit/e034d08e5f1d9e90358692d3f1fce33d14d7297e))
* **cua-volume:** keep replication running on Windows right after a boot ([#11777](https://github.com/trycua/cua/issues/11777)) ([19acb04](https://github.com/trycua/cua/commit/19acb0411121acfcb4c61fcc4d881c205b0c49c0))

## [0.36.33](https://github.com/trycua/cua/compare/cua-sdk-v0.36.32...cua-sdk-v0.36.33) (2026-12-31)


### Bug Fixes

* **cua-agents:** do not skip event data when read_page is called with max=0 ([#11682](https://github.com/trycua/cua/issues/11682)) ([ece4dae](https://github.com/trycua/cua/commit/ece4dae222c69ba6ad6a2139a98b8ebbedf604b2))
* **cua-cli:** check ZIP format limits in ZipWriter before writing ([#11691](https://github.com/trycua/cua/issues/11691)) ([3c0ec8b](https://github.com/trycua/cua/commit/3c0ec8bc0219e6470bd6f3fe97b4dd9c4f8533f3))
* **cua-compat:** keep accents, CJK and emoji whole in Modal and E2B logs ([#11672](https://github.com/trycua/cua/issues/11672)) ([e160613](https://github.com/trycua/cua/commit/e16061327b0f23735608755f4f25d9e0f209893e))
* **cua-sdk:** add a group chat reply once when polls overlap ([#11665](https://github.com/trycua/cua/issues/11665)) ([c06f79b](https://github.com/trycua/cua/commit/c06f79b64e44023bacc29a8f1b030a4ceee8472c))
* **cua-spaces:** parse bare-number sleep durations as seconds ([#11686](https://github.com/trycua/cua/issues/11686)) ([5a0a7b3](https://github.com/trycua/cua/commit/5a0a7b30054ce01f9dd06a2b0322c5d113d81777))
* **cua-vmm:** keep multi-byte characters whole in container console logs ([#11679](https://github.com/trycua/cua/issues/11679)) ([880a53a](https://github.com/trycua/cua/commit/880a53afb9741b2f63acb4ed9f91efdf64e224d4))
* **cua:** bound the queues of viewer input, media control and replica links ([#11655](https://github.com/trycua/cua/issues/11655)) ([2f7ef8e](https://github.com/trycua/cua/commit/2f7ef8e493abb6dac966bde9787057f8db03cc6e))


### Performance Improvements

* **cua-sdk:** read scrolled agent transcripts 7 times faster or more ([#11642](https://github.com/trycua/cua/issues/11642)) ([aa9f123](https://github.com/trycua/cua/commit/aa9f123f93ce8827112421b7931d2203da48655f))
* **cua-spacesd,cua-compat:** find form upload boundaries 20 times faster ([#11624](https://github.com/trycua/cua/issues/11624)) ([ac45880](https://github.com/trycua/cua/commit/ac4588081a39e3f166f68bd22f3b6980181c40a7))
* **cua-spaces:** read new thread messages 9 to 20 times faster ([#11649](https://github.com/trycua/cua/issues/11649)) ([5a243cb](https://github.com/trycua/cua/commit/5a243cba2e969e4e1e90a00d375e6ed2666051c2))
* **cua-volume:** halve dirty-file lock contention on the mount's read path ([#11685](https://github.com/trycua/cua/issues/11685)) ([28bf833](https://github.com/trycua/cua/commit/28bf8330ba2fe61c356fad572c676ec6611bba5c))
* **cua-volume:** scan agent files for secrets 4 to 8 times faster ([#11631](https://github.com/trycua/cua/issues/11631)) ([c1a0421](https://github.com/trycua/cua/commit/c1a04218e9497113c6ef37f885ee7d964d806d75))
* **cua-volume:** scan agent files for secrets 4 to 8 times faster ([#11631](https://github.com/trycua/cua/issues/11631)) ([e3e7dfb](https://github.com/trycua/cua/commit/e3e7dfb6536085df237ab6044711e4a5f5defda4))

## [0.36.32](https://github.com/trycua/cua/compare/cua-sdk-v0.36.31...cua-sdk-v0.36.32) (2026-12-31)


### Bug Fixes

* **cua:** keep quotes and words with spaces in commands for Windows guests ([#11604](https://github.com/trycua/cua/issues/11604)) ([9d0cf69](https://github.com/trycua/cua/commit/9d0cf6987d98ddb5c54bfba37e906d2df6ecb5e9)), closes [#11557](https://github.com/trycua/cua/issues/11557) [#11560](https://github.com/trycua/cua/issues/11560)

## [0.36.31](https://github.com/trycua/cua/compare/cua-sdk-v0.36.30...cua-sdk-v0.36.31) (2026-12-31)


### Performance Improvements

* **cua:** convert video frames between BGRA and I420 by row ([#11586](https://github.com/trycua/cua/issues/11586)) ([23d3095](https://github.com/trycua/cua/commit/23d309531e5d9c25e812854497e5ce876f173fd2))

## [0.36.30](https://github.com/trycua/cua/compare/cua-sdk-v0.36.29...cua-sdk-v0.36.30) (2026-12-31)


### Performance Improvements

* **cua:** copy Python SDK payloads to Rust in bulk ([#11573](https://github.com/trycua/cua/issues/11573)) ([76a950f](https://github.com/trycua/cua/commit/76a950fc5e1e630af8f3624bd53353cd9b8cdef3))

## [0.36.29](https://github.com/trycua/cua/compare/cua-sdk-v0.36.28...cua-sdk-v0.36.29) (2026-12-30)


### Bug Fixes

* **cluster:** refuse jobs no host runs, and bound pool snapshots ([#11536](https://github.com/trycua/cua/issues/11536)) ([b0c7b53](https://github.com/trycua/cua/commit/b0c7b53e8bfaf08cf042149e01dd5a5292aae194))
* **compat,daemon:** bound what guests make the gateway hold, retry the last volume save, check a home's pinned runs ([#11531](https://github.com/trycua/cua/issues/11531)) ([295bb24](https://github.com/trycua/cua/commit/295bb24c1127b3c722b18c9349e510b84929ff72))
* **cua-agents:** keep waiting through a lost connection and skip an endless event line ([#11513](https://github.com/trycua/cua/issues/11513)) ([f44b801](https://github.com/trycua/cua/commit/f44b8018bf44b5181db05f505ed18b5b31ef5022))
* **cua-byoc:** keep sandboxes out of the share edge's open firewall and stop sweeping live edges ([#11512](https://github.com/trycua/cua/issues/11512)) ([b80605e](https://github.com/trycua/cua/commit/b80605e19146a9ef0540ef124e0354a138a4e7c2))
* **cua-disk:** keep build outputs that VMs are backed by ([#11518](https://github.com/trycua/cua/issues/11518)) ([6f967f3](https://github.com/trycua/cua/commit/6f967f3c305a58f23cd92d27ed85cbd8aaae07b1))
* **cua-home:** never take a busy server's socket for an abandoned one ([#11537](https://github.com/trycua/cua/issues/11537)) ([b8a6b56](https://github.com/trycua/cua/commit/b8a6b56864e100afa5e2b28cd2b231f0ab607d4c))
* **cua-host:** keep a stopped direct host stopped after a login or update ([#11542](https://github.com/trycua/cua/issues/11542)) ([9cde840](https://github.com/trycua/cua/commit/9cde840c579a489cfa9eb1702b6681d8518cff0c))
* **cua-icon-cache,cua-media-client:** keep names a Space chooses out of long-lived memory ([#11525](https://github.com/trycua/cua/issues/11525)) ([3edd3a6](https://github.com/trycua/cua/commit/3edd3a612ab62789ee517095c1439186a89649fd))
* **cua-sdk:** close data-loss, secret-leak and hang bugs in the TypeScript SDK ([#11544](https://github.com/trycua/cua/issues/11544)) ([5de17e3](https://github.com/trycua/cua/commit/5de17e30af5b58101fbd4965d3d4e96fb0e82850))
* **cua-spaces-ext:** keep the work of an agent run that died before its save ([#11526](https://github.com/trycua/cua/issues/11526)) ([6022def](https://github.com/trycua/cua/commit/6022defd516e709bc35903a6855d84aafaa1cf7a))
* **cua-spaces,cua-snapshot-sync:** bound what an editor's checkpoint copy can reach ([#11500](https://github.com/trycua/cua/issues/11500)) ([7d22f54](https://github.com/trycua/cua/commit/7d22f547dcb52c4f7714adc596711d61aa0d1a1e))
* **cua-spaces:** keep an existing Space when a create reuses its name, and fail unshare when shares can't be read ([#11533](https://github.com/trycua/cua/issues/11533)) ([0b57d15](https://github.com/trycua/cua/commit/0b57d150dfbdffdafe0d900352f411771264dfaf))
* **cua-vmm:** fail closed on guest secrets, keep VM state private, bound hostile images ([#11511](https://github.com/trycua/cua/issues/11511)) ([b9cd4f2](https://github.com/trycua/cua/commit/b9cd4f2cfb0c685539069b2240e7c31b5df3b48c))
* **cua-volume,cua-image:** bound the memory and disk that restores, large writes and Dockerfiles take ([#11540](https://github.com/trycua/cua/issues/11540)) ([d8bc388](https://github.com/trycua/cua/commit/d8bc388f360d5103ec91512aa6a0e0fc2ebf52b2))
* **cua-volume:** keep conflict copies of long names and answer large conditional writes ([#11502](https://github.com/trycua/cua/issues/11502)) ([1cdffa4](https://github.com/trycua/cua/commit/1cdffa4289dd435862fb2695bbe97c9370610810))
* **cua:** bound what remotes make snapshot copies, the repo cache and the viewer do ([#11519](https://github.com/trycua/cua/issues/11519)) ([b31ec5f](https://github.com/trycua/cua/commit/b31ec5f4ad2a80578c7ef162ee186f3213d1f4c4))
* **cua:** keep sandbox tokens, exec words and guest output within bounds ([#11524](https://github.com/trycua/cua/issues/11524)) ([e59ecd7](https://github.com/trycua/cua/commit/e59ecd793f102a7f6ef805eab6cb2340ef542f31))
* **deps:** bump ws to 8.23.4/7.5.16 and js-yaml to 4.3.3/3.15.3 ([#11549](https://github.com/trycua/cua/issues/11549)) ([6944d0c](https://github.com/trycua/cua/commit/6944d0c8e74cbc3445c8933048d57f01d69ff59b))
* **host,daemon:** keep account tokens to their own relay, fit any error in a status ([#11505](https://github.com/trycua/cua/issues/11505)) ([8236758](https://github.com/trycua/cua/commit/8236758d1fee8b751accc135b8bf1c5439fcdd23))
* **keyvault:** keep sign-in requests to signing in ([#11499](https://github.com/trycua/cua/issues/11499)) ([db7af78](https://github.com/trycua/cua/commit/db7af783da163aa91c4e06e209c63d80bbd3ec0a))
* **spacesd-html5:** stop endless conflict copies and bound browser audio ([#11506](https://github.com/trycua/cua/issues/11506)) ([dcb9319](https://github.com/trycua/cua/commit/dcb931950cd49719300d866f56757e08feff43f7))
* **teleport:** erase wiped localStorage from disk and keep private data home ([#11507](https://github.com/trycua/cua/issues/11507)) ([12a0d2e](https://github.com/trycua/cua/commit/12a0d2e6ec8b2e0c4eb4d722f35ec01aa2ed1251))

## [0.36.28](https://github.com/trycua/cua/compare/cua-sdk-v0.36.27...cua-sdk-v0.36.28) (2026-12-30)


### Bug Fixes

* **cua-auth:** keep deleted keys deleted, sessions alive on a 401 and local tokens local ([#11496](https://github.com/trycua/cua/issues/11496)) ([b7c44cd](https://github.com/trycua/cua/commit/b7c44cd4c5ca4c37797c811396bcff1de72e7d01))
* **cua-spaces:** leave no host Space running unrecorded or undeletable ([#11495](https://github.com/trycua/cua/issues/11495)) ([2df6911](https://github.com/trycua/cua/commit/2df69119daa65a460bb7811beadd6b355bfc8ccc))
* **spacesd-client:** bound gRPC-Web frames, keep TLS for any scheme spelling, hide secrets ([#11497](https://github.com/trycua/cua/issues/11497)) ([07e45da](https://github.com/trycua/cua/commit/07e45dac86c505b527e1f1be42723c3666a96f2e))

## [0.36.27](https://github.com/trycua/cua/compare/cua-sdk-v0.36.26...cua-sdk-v0.36.27) (2026-12-30)


### Bug Fixes

* **cua-spaces-app-core:** keep names and hosts out of reports and respect cancelled steps ([#11463](https://github.com/trycua/cua/issues/11463)) ([4269da8](https://github.com/trycua/cua/commit/4269da829f7f055f4ad1dc428ab6dee8232e4799))
* **cua-vmm:** keep a Space's network settings, pending forks and tree address ([#11461](https://github.com/trycua/cua/issues/11461)) ([dbb7ba2](https://github.com/trycua/cua/commit/dbb7ba28b065361fc632233f033b5603dd0210d9))

## [0.36.26](https://github.com/trycua/cua/compare/cua-sdk-v0.36.25...cua-sdk-v0.36.26) (2026-12-30)


### Bug Fixes

* **cua-byoc:** keep live hosts on a failed sweep read, serve the AWS share edge's real name ([#11458](https://github.com/trycua/cua/issues/11458)) ([65f0f11](https://github.com/trycua/cua/commit/65f0f115d3c17d72f5d07c9e95c1586d5438479f))
* **cua-host,cua-cli,cua-sdk:** keep relay tokens on their relay and settings from being lost ([#11442](https://github.com/trycua/cua/issues/11442)) ([d5efda7](https://github.com/trycua/cua/commit/d5efda7a2b561990c9fbc9d4325d6e0f89934708))
* **media:** keep audio in sync, slow keyframes and the last encoder ([#11456](https://github.com/trycua/cua/issues/11456)) ([9712216](https://github.com/trycua/cua/commit/9712216cfb86d3b8fbb788cf3b09b091eda2b516))
* **teleport:** ask before every credential export and send complete databases ([#11455](https://github.com/trycua/cua/issues/11455)) ([d7b3434](https://github.com/trycua/cua/commit/d7b3434713468806618c3951b4773a44bc38b7e3))

## [0.36.25](https://github.com/trycua/cua/compare/cua-sdk-v0.36.24...cua-sdk-v0.36.25) (2026-12-30)


### Bug Fixes

* **agents:** keep Codex config comments, refresh every skill copy, name finished tool calls ([#11436](https://github.com/trycua/cua/issues/11436)) ([7fb2097](https://github.com/trycua/cua/commit/7fb209746d6d612fcbcd1a0d0e391489ff68276e))
* **cua-repo-cache,cua-push,cua-logging,cua-icon-cache:** keep downloads, alerts and logs when processes overlap or state goes stale ([#11438](https://github.com/trycua/cua/issues/11438)) ([7dbeb66](https://github.com/trycua/cua/commit/7dbeb6676a321e5c6bb11dc94304d706dbc8f169))
* **cua:** recover mesh links and pool takeovers after restarts and repeated submits ([#11437](https://github.com/trycua/cua/issues/11437)) ([c8b7259](https://github.com/trycua/cua/commit/c8b72598cdc880a9cfb36c1b6a6d28bdfa817762))
* **spaces:** keep viewer input, presence and media streams working ([#11433](https://github.com/trycua/cua/issues/11433)) ([433d1a6](https://github.com/trycua/cua/commit/433d1a6b75afa2bd1e9744e673d55f12f5ef2060))

## [0.36.24](https://github.com/trycua/cua/compare/cua-sdk-v0.36.23...cua-sdk-v0.36.24) (2026-12-30)


### Bug Fixes

* **cua-auth,cua-keyvault:** end the whole session on sign-out and keep a cut audit log reported ([#11421](https://github.com/trycua/cua/issues/11421)) ([eaf07e9](https://github.com/trycua/cua/commit/eaf07e903d95f98e095f146641f185d91b7ce82e))
* **cua-sdk:** keep teleport consent, transcripts and previews with what they belong to ([#11405](https://github.com/trycua/cua/issues/11405)) ([a8e9029](https://github.com/trycua/cua/commit/a8e9029ffdf9214ce6210b82457f097ddc6164f0))
* **cua-snapshot-sync:** never ask a cloud metadata service for snapshot files ([#11413](https://github.com/trycua/cua/issues/11413)) ([bd0b64e](https://github.com/trycua/cua/commit/bd0b64ee9e34ccdf97f194d6c51a323d53655320))
* **cua-vmm,cua-byoc:** block every cloud's metadata endpoints from one list ([#11414](https://github.com/trycua/cua/issues/11414)) ([f3d32d8](https://github.com/trycua/cua/commit/f3d32d8f9114e356d5411b2e64bdcb3cad8774c3))
* **cua-volume:** keep names, order and access straight in mounts, sync and replicas ([#11424](https://github.com/trycua/cua/issues/11424)) ([e55257b](https://github.com/trycua/cua/commit/e55257b739e835126484c93089a58e3d7decfbeb))
* **cua:** keep media streams going through rate changes, losses and bad packets ([#11422](https://github.com/trycua/cua/issues/11422)) ([8465444](https://github.com/trycua/cua/commit/84654444deb2792c12fb804f4586c8edc305119b))
* **teleport:** only let a bundle write its own app's session files ([#11418](https://github.com/trycua/cua/issues/11418)) ([a91c8e4](https://github.com/trycua/cua/commit/a91c8e41929af303ab6006a82df51f70a5f3ea31))

## [0.36.23](https://github.com/trycua/cua/compare/cua-sdk-v0.36.22...cua-sdk-v0.36.23) (2026-12-30)


### Bug Fixes

* **cua-python:** stop `import cua` downloading the CLI, and close CLI and SDK error gaps ([#11403](https://github.com/trycua/cua/issues/11403)) ([6de6d18](https://github.com/trycua/cua/commit/6de6d186c57cb49d90ed5ab139db5259b2916c12))
* **netgw,vz,bench:** block more metadata endpoints, keep VM identities and make the bench tools safe to run ([#11408](https://github.com/trycua/cua/issues/11408)) ([9ac7ad9](https://github.com/trycua/cua/commit/9ac7ad9dcd2b87e3ed0351e77e55fbead967023e))

## [0.36.22](https://github.com/trycua/cua/compare/cua-sdk-v0.36.21...cua-sdk-v0.36.22) (2026-12-30)


### Bug Fixes

* **cua-auth,cua-keyvault:** keep good sessions and every saved value ([#11383](https://github.com/trycua/cua/issues/11383)) ([a16d0bb](https://github.com/trycua/cua/commit/a16d0bba6e6a6a3ed687b715db8a3b3e1234dd87))
* **cua-daemon,cua-volume:** keep warm Spaces, sandbox names and volume access apart ([#11386](https://github.com/trycua/cua/issues/11386)) ([2b18147](https://github.com/trycua/cua/commit/2b181474c5e4bc318468a4a0e1b100f77140ce07))
* **cua-mesh,cua-push,cua-ci,cua-chaos:** keep endpoints, phones, CI jobs and faults right when calls overlap or fail ([#11392](https://github.com/trycua/cua/issues/11392)) ([e8c33d3](https://github.com/trycua/cua/commit/e8c33d383e877967b7a9db76265a2431f70951b5))
* **cua-sdk,cua-cli:** hide secrets in printed TypeScript records and exit 128 + n on any signal ([#11372](https://github.com/trycua/cua/issues/11372)) ([deb32cc](https://github.com/trycua/cua/commit/deb32ccc2873188920f8606d644b8f5208b7c048))
* **cua-sdk:** keep agent results, placement and network settings right ([#11374](https://github.com/trycua/cua/issues/11374)) ([4fca68f](https://github.com/trycua/cua/commit/4fca68f9b3a6c8693a18619f7c2e0b5d9a4607ec))
* **cua:** carry exact Keychain secrets and complete browser copies in teleport, keep device names and git references ([#11377](https://github.com/trycua/cua/issues/11377)) ([361a6ac](https://github.com/trycua/cua/commit/361a6acc72c5b1a97a742caa751099dd92213edf))
* **cua:** keep stopped sandboxes, volume commits and sites apart ([#11391](https://github.com/trycua/cua/issues/11391)) ([03b632a](https://github.com/trycua/cua/commit/03b632a07dba1acac4c27b5eab370857be073945))
* **cua:** recover stream quality after a network change and keep web audio in step ([#11382](https://github.com/trycua/cua/issues/11382)) ([a0a3863](https://github.com/trycua/cua/commit/a0a3863eaa712766cdbd41986bb753bfd2dea110))
* **sdk:** close secret leaks and edge-case failures in the language bindings ([#11366](https://github.com/trycua/cua/issues/11366)) ([0105046](https://github.com/trycua/cua/commit/0105046b98155cc6595da50de29a3d3adddc9a91))
* **spaces:** bound batch, submit and tool-list requests, and stop hiding threads and Volume errors ([#11378](https://github.com/trycua/cua/issues/11378)) ([4d1b360](https://github.com/trycua/cua/commit/4d1b360de3b70dca0f005f0a88e12163df21195f))
* **spaces:** keep push tokens out of debug output and fix seven app bugs ([#11390](https://github.com/trycua/cua/issues/11390)) ([8f97ea8](https://github.com/trycua/cua/commit/8f97ea8f805a6fcc37e5e079da38c8df2982978b))
* **spaces:** stop trusting what a guest says, and never lose a failure ([#11369](https://github.com/trycua/cua/issues/11369)) ([422da54](https://github.com/trycua/cua/commit/422da5467d8f3035aa4b1138bfc7d924d1914c3f))

## [0.36.21](https://github.com/trycua/cua/compare/cua-sdk-v0.36.20...cua-sdk-v0.36.21) (2026-12-30)


### Bug Fixes

* **core-crates:** close opt-out, crash scrubbing, start-up and cache cleanup gaps ([#11359](https://github.com/trycua/cua/issues/11359)) ([6fa3ea0](https://github.com/trycua/cua/commit/6fa3ea0aff7ac02bb18a502c1372949a00689f94))
* **cua-byoc:** keep each region's shared cloud parts and never redirect sign-in tokens ([#11365](https://github.com/trycua/cua/issues/11365)) ([953627c](https://github.com/trycua/cua/commit/953627c4d52769e49346bf0f118f789f3aeab169))
* **cua-image,cua-vmm,cua-snapshot-sync:** unpack image layers whole and keep build env values out of logs ([#11362](https://github.com/trycua/cua/issues/11362)) ([bc9f140](https://github.com/trycua/cua/commit/bc9f14055594bd2ff34d1546b0cc2912de405c3c))
* **transcript:** make the Rust and Swift renderers follow the terminal and agree ([#11356](https://github.com/trycua/cua/issues/11356)) ([e94174e](https://github.com/trycua/cua/commit/e94174ef89e118bf0681e81c8e2cd23991c34863))

## [0.36.20](https://github.com/trycua/cua/compare/cua-sdk-v0.36.19...cua-sdk-v0.36.20) (2026-12-30)


### Bug Fixes

* **cua-viewer,cua-spacesd-html5:** keep long text, key releases and sound intact in the viewers ([#11352](https://github.com/trycua/cua/issues/11352)) ([6460e16](https://github.com/trycua/cua/commit/6460e164306ca424dce8e696641ebdec5d7ba82f))
* **cua:** keep deleted sign-ins out of Spaces and device sign-in alive ([#11349](https://github.com/trycua/cua/issues/11349)) ([843b5a8](https://github.com/trycua/cua/commit/843b5a846bb307d641104f9528b20893e89619a7))
* **volume, sandbox, cli:** keep secrets out of journals and job snapshots, uploads and machines intact ([#11345](https://github.com/trycua/cua/issues/11345)) ([2a22974](https://github.com/trycua/cua/commit/2a229740b53199e3d0fed5ec68204660557f4c37))

## [0.36.19](https://github.com/trycua/cua/compare/cua-sdk-v0.36.18...cua-sdk-v0.36.19) (2026-12-30)


### Bug Fixes

* **cua:** close gaps in the bindings, network gateway, vz helper and release scripts ([#11320](https://github.com/trycua/cua/issues/11320)) ([18bf67f](https://github.com/trycua/cua/commit/18bf67fc26bc7773b507ea2b5a7d16b87e8bd75b))
* **spaces-swift:** keep replaced tokens, run metadata and printed secrets safe in the Swift packages ([#11318](https://github.com/trycua/cua/issues/11318)) ([48eebb9](https://github.com/trycua/cua/commit/48eebb9771ce7eb0fd4888e5e61f0f99443ecb8e))

## [0.36.18](https://github.com/trycua/cua/compare/cua-sdk-v0.36.17...cua-sdk-v0.36.18) (2026-12-29)


### Bug Fixes

* **cua-ci, cua-spaces:** keep fork jobs under egress policy and clean up after failures ([#11296](https://github.com/trycua/cua/issues/11296)) ([13f6c81](https://github.com/trycua/cua/commit/13f6c81b486da9fde5a8df21cf055dd6aeb0ea50))
* **cua-sdk,cua-sandbox-core,cua-host:** redact secrets in Debug, close checkpoint races, and bound the permission check ([#11280](https://github.com/trycua/cua/issues/11280)) ([c4e2f99](https://github.com/trycua/cua/commit/c4e2f996d231abd911e2a92dcd5612eb11f34f47))
* **cua-sdk:** keep files and images in use through renames and cache cleanup ([#11289](https://github.com/trycua/cua/issues/11289)) ([76722a1](https://github.com/trycua/cua/commit/76722a111250cc8d6a34efa227a92fe1e47055b7))
* **cua-vmm,cua-contrib:** never delete a VM the macOS build did not make ([#11278](https://github.com/trycua/cua/issues/11278)) ([6d9e64d](https://github.com/trycua/cua/commit/6d9e64d2528c467117155e8594e6f55ff252be70))
* **cua:** close privacy, memory and file-safety gaps in six crates ([#11291](https://github.com/trycua/cua/issues/11291)) ([1fc145d](https://github.com/trycua/cua/commit/1fc145dc8ca01852d417750095f708755e5a3e28))
* **cua:** correct child budgets, share stops and session exports ([#11284](https://github.com/trycua/cua/issues/11284)) ([b12b5d6](https://github.com/trycua/cua/commit/b12b5d6d4c593f0c137fa2ea4c4194cb2b02dd54))
* **cua:** harden sign-in, Keyvault prompts, and share sockets ([#11285](https://github.com/trycua/cua/issues/11285)) ([83778b5](https://github.com/trycua/cua/commit/83778b5f74ee751d967bc23be49b241171593ba4))
* **cua:** keep cloud tokens, config secrets and agent words apart ([#11290](https://github.com/trycua/cua/issues/11290)) ([c282d55](https://github.com/trycua/cua/commit/c282d5506560e80039685a7e95b82de9fd7a83c8))
* **cua:** report cut tunnels as cut, keep tickets out of logs, finish long downloads ([#11288](https://github.com/trycua/cua/issues/11288)) ([65ae03e](https://github.com/trycua/cua/commit/65ae03e670cd5a4edb1a887497fc30181c2e136c))
* **spaces:** do not signal, delete, send or overwrite what is not ours ([#11293](https://github.com/trycua/cua/issues/11293)) ([8ed8397](https://github.com/trycua/cua/commit/8ed8397d2ed88df527b4e7b9bc034bd1841c6223))

## [0.36.17](https://github.com/trycua/cua/compare/cua-sdk-v0.36.16...cua-sdk-v0.36.17) (2026-12-29)


### Bug Fixes

* **cua-cli, cua-spaces-cli:** keep recordings private, terminals safe and reads bounded ([#11010](https://github.com/trycua/cua/issues/11010)) ([a69d405](https://github.com/trycua/cua/commit/a69d405e1f015a571f585594dd7abb0944c04f5a))

## [0.36.16](https://github.com/trycua/cua/compare/cua-sdk-v0.36.15...cua-sdk-v0.36.16) (2026-12-29)


### Bug Fixes

* **cua:** stop CLI and volume errors from reaching the wrong thing ([#11189](https://github.com/trycua/cua/issues/11189)) ([5c4f3ee](https://github.com/trycua/cua/commit/5c4f3ee5bbd8c63794f7349b1356bd894054a108))

## [0.36.15](https://github.com/trycua/cua/compare/cua-sdk-v0.36.14...cua-sdk-v0.36.15) (2026-12-29)


### Bug Fixes

* **cua:** keep the user's images in cleanup and replace damaged cached layers ([#11252](https://github.com/trycua/cua/issues/11252)) ([53691d1](https://github.com/trycua/cua/commit/53691d1f56114e22096be99682591dd854b20730))

## [0.36.14](https://github.com/trycua/cua/compare/cua-sdk-v0.36.13...cua-sdk-v0.36.14) (2026-12-29)


### Bug Fixes

* **cua-cli:** harden command handlers against leaks, stale gates and lost output ([#11071](https://github.com/trycua/cua/issues/11071)) ([563b1b5](https://github.com/trycua/cua/commit/563b1b527021ef55bbfcfa62cdcd17823e0803e1))
* **cua-cluster, cua-spaces-app-core:** keep job results, GPU requests, limits and approvals correct ([#11216](https://github.com/trycua/cua/issues/11216)) ([640057b](https://github.com/trycua/cua/commit/640057be6f44440a3e8027813a797f3acff74713))
* **cua-keyvault, cua-teleport, cua-daemon:** ask about what is really used, and say what is left running ([#11209](https://github.com/trycua/cua/issues/11209)) ([2b2ca0c](https://github.com/trycua/cua/commit/2b2ca0ce9b6e8b5f53c33e3590b214fce2770de8))
* **cua-viewer,cua-spacesd-html5:** keep stopped, oversized and cross-port transfers in bounds ([#11221](https://github.com/trycua/cua/issues/11221)) ([5d71d74](https://github.com/trycua/cua/commit/5d71d749bd63654596da0a913cc4debb1a9538a1))
* **cua:** bound image and snapshot downloads and keep disks in use ([#10999](https://github.com/trycua/cua/issues/10999)) ([ebb438b](https://github.com/trycua/cua/commit/ebb438bb9247be51cbe7ac6056b3874991fb5966))
* **cua:** keep compat gateway keys, files and volumes apart and media streams recoverable ([#11222](https://github.com/trycua/cua/issues/11222)) ([20a2089](https://github.com/trycua/cua/commit/20a208907f7554f67706fb5659863f7ac1c32016))
* **cua:** keep Keyvault history readable, shred leftovers and carry browser data exactly ([#11212](https://github.com/trycua/cua/issues/11212)) ([f5bca91](https://github.com/trycua/cua/commit/f5bca911f02a7846f2afe103dddb57ea948f5949))
* **cua:** keep Space limits, pools and cleanup correct when a read fails or state changes ([#11213](https://github.com/trycua/cua/issues/11213)) ([01c40fb](https://github.com/trycua/cua/commit/01c40fb47f550eae4bd6335e425cc7aa7ac52415))
* **cua:** report cut job results, keep unshares and damaged records safe ([#11232](https://github.com/trycua/cua/issues/11232)) ([02eeffb](https://github.com/trycua/cua/commit/02eeffbc6995395e61987720c8e89468350e6ff1))

## [0.36.13](https://github.com/trycua/cua/compare/cua-sdk-v0.36.12...cua-sdk-v0.36.13) (2026-12-29)


### Bug Fixes

* **cua:** never lose or misreport machines in your own cloud ([#11206](https://github.com/trycua/cua/issues/11206)) ([c21c89b](https://github.com/trycua/cua/commit/c21c89b4543ba396c89c11c689eb16061d88eaa2))

## [0.36.12](https://github.com/trycua/cua/compare/cua-sdk-v0.36.11...cua-sdk-v0.36.12) (2026-12-29)


### Bug Fixes

* **cua-bench-rl, cua-s1, cua-vmm:** keep episodes, form fields and warm-start templates apart ([#11185](https://github.com/trycua/cua/issues/11185)) ([dadf422](https://github.com/trycua/cua/commit/dadf422a7f39daa62c758ab93f88cf65e29cb5f8))
* **cua-daemon:** end deleted Space state and enforce provider network rules ([#11172](https://github.com/trycua/cua/issues/11172)) ([b4d85bc](https://github.com/trycua/cua/commit/b4d85bcf2c5ac6435def69f0b1a7e4971d96d431))
* **cua-spaces:** keep every network block when an agent changes a Space, and judge exits by address ([#11191](https://github.com/trycua/cua/issues/11191)) ([1ea18e1](https://github.com/trycua/cua/commit/1ea18e188c40711c899c9ae9deacfeff6a25f6a3))
* **cua:** harden snapshot copies, cloud host guards and pool handoff ([#11193](https://github.com/trycua/cua/issues/11193)) ([7edccc9](https://github.com/trycua/cua/commit/7edccc95d26978ac16a8e623f29eaf0b861f2fe3))
* **cua:** keep guest network rules, bulk lanes, mirrors and thread logs correct across changes and crashes ([#11194](https://github.com/trycua/cua/issues/11194)) ([25e055e](https://github.com/trycua/cua/commit/25e055e915e0803850a02f196d927260e415d278))
* **cua:** keep keys, pools, sessions and durable Spaces across races and re-creation ([#11169](https://github.com/trycua/cua/issues/11169)) ([e03ec82](https://github.com/trycua/cua/commit/e03ec821de14be9a1ac21df1626a5461a43f5aa4))
* **cua:** one site grouping for teleport and Keyvault, check chaos kill targets ([#11165](https://github.com/trycua/cua/issues/11165)) ([7b89c02](https://github.com/trycua/cua/commit/7b89c02ee27ad504a0da2facd6a2632bfbeec01d))
* **volume, cli, spacesd:** keep files, output and the access log whole when something fails ([#11183](https://github.com/trycua/cua/issues/11183)) ([24bdae3](https://github.com/trycua/cua/commit/24bdae381197a146e6e3c655aecd24c2c8e5d82a))

## [0.36.11](https://github.com/trycua/cua/compare/cua-sdk-v0.36.10...cua-sdk-v0.36.11) (2026-12-29)


### Bug Fixes

* **cua-daemon-core:** leave no port open, share live or permission behind for a deleted Space ([#11157](https://github.com/trycua/cua/issues/11157)) ([32ed318](https://github.com/trycua/cua/commit/32ed3180888bcb21bcf68b1e6af72f38503e9a5d))
* **cua-daemon,cua-teleport:** confine child Space images and budgets, keep private browser data out ([#11113](https://github.com/trycua/cua/issues/11113)) ([c904222](https://github.com/trycua/cua/commit/c904222b809dec8944e866646728cc3233b49dff))
* **cua-mesh,cua-viewer,cua-media-transport:** bound what peers can make a node hold, send and retry ([#11086](https://github.com/trycua/cua/issues/11086)) ([7f91b5c](https://github.com/trycua/cua/commit/7f91b5c32d94942f27c2d77187b55bbe5f8c3fbd))
* **cua-sdk:** stop workspace data loss and harden the TypeScript and Swift SDKs ([#11112](https://github.com/trycua/cua/issues/11112)) ([2e3ebd4](https://github.com/trycua/cua/commit/2e3ebd41264de23d70ff566a0cb3dde9517be710))
* **cua-spaces,cua-spaces-ext,cua-spaces-cli:** keep prompts, pauses, builds and deliveries to what was asked ([#11141](https://github.com/trycua/cua/issues/11141)) ([c585340](https://github.com/trycua/cua/commit/c5853404b14aa01dec6829f61458e1cc4636f7c1))
* **cua:** harden keyvault, auth, host setup and repo cache recovery ([#11111](https://github.com/trycua/cua/issues/11111)) ([9f08d55](https://github.com/trycua/cua/commit/9f08d55e488483454d24c6b3ee0ceca96196b039))
* **cua:** harden site grouping, usage unlinking, cloud links and chaos tooling ([#11115](https://github.com/trycua/cua/issues/11115)) ([b6b5bb0](https://github.com/trycua/cua/commit/b6b5bb0b9f2ddf39677c0c7c99b7de4accf3eb78))
* **cua:** keep process input, audio tracks and cloud host installs reliable ([#11075](https://github.com/trycua/cua/issues/11075)) ([18b1918](https://github.com/trycua/cua/commit/18b1918071e5a1218581783f93d4bdc375c55f34))
* **vmm:** harden the lume, qemu, container and microvm backends ([#11140](https://github.com/trycua/cua/issues/11140)) ([c21572c](https://github.com/trycua/cua/commit/c21572c643f80f4c2cb1d903ca10bc7ecffe91e2))

## [0.36.10](https://github.com/trycua/cua/compare/cua-sdk-v0.36.9...cua-sdk-v0.36.10) (2026-12-29)


### Bug Fixes

* **cua-daemon-core,cua-teleport-bundle,cua-crash:** stop leaks, lost Spaces and dead logins ([#11091](https://github.com/trycua/cua/issues/11091)) ([d82574c](https://github.com/trycua/cua/commit/d82574c735aa1897caebc0df123170aac5b97f82))
* **cua-spaces,cua-compat:** carry delivery choices to the Space, keep tool calls off one giant stack frame, number input once ([#11104](https://github.com/trycua/cua/issues/11104)) ([6b1e35c](https://github.com/trycua/cua/commit/6b1e35cdcf943ac671e0cec41fa0f55e0a8b4f8a))
* **cua:** keep live VM state, tree addresses and port connections safe ([#11114](https://github.com/trycua/cua/issues/11114)) ([c5d8b57](https://github.com/trycua/cua/commit/c5d8b573b911fb21a913e3f1771218cf50df7378))
* keep cluster hosts, volumes and local forwards safe and usable ([#11106](https://github.com/trycua/cua/issues/11106)) ([94d927a](https://github.com/trycua/cua/commit/94d927ad7daf6049abc9a35f45d9e2adf6ffc113))

## [0.36.9](https://github.com/trycua/cua/compare/cua-sdk-v0.36.8...cua-sdk-v0.36.9) (2026-12-29)


### Bug Fixes

* **agents:** harden agent runs, setup, chat listing and push delivery ([#11050](https://github.com/trycua/cua/issues/11050)) ([4052f3a](https://github.com/trycua/cua/commit/4052f3a73a397e81c07b0f36aadf261be2b5e053))
* **agents:** harden agent setup, chat history and agent runs ([#11008](https://github.com/trycua/cua/issues/11008)) ([1ab9dbb](https://github.com/trycua/cua/commit/1ab9dbbcf0f0396c48a8c84b23c4a5a517c12cfd))
* **agents:** keep every message to an agent run and serve files with odd dates ([#11083](https://github.com/trycua/cua/issues/11083)) ([12455dd](https://github.com/trycua/cua/commit/12455dd2d4b153038f6c23d696b3ee37e8701d8a))
* **cluster:** keep cancels, results and credentials safe in the job runner and pool coordinator ([#11007](https://github.com/trycua/cua/issues/11007)) ([988e5e5](https://github.com/trycua/cua/commit/988e5e5a06ce49791551cc1656c3b5b646f23631))
* **cua-auth:** drop outdated staged keychain copies on every write ([#10934](https://github.com/trycua/cua/issues/10934)) ([c20ddc7](https://github.com/trycua/cua/commit/c20ddc7c08f8856a20e2654fa6921d01129999cd))
* **cua-auth:** keep tokens and machine keys safe from hostile answers and races ([#10985](https://github.com/trycua/cua/issues/10985)) ([88d9fa2](https://github.com/trycua/cua/commit/88d9fa2e1b5b468b58e7478224184ba6bf42466b))
* **cua-auth:** never follow redirects with account credentials ([#11062](https://github.com/trycua/cua/issues/11062)) ([f08f238](https://github.com/trycua/cua/commit/f08f23848fb72b2678cb5c960520feb485fec4e6))
* **cua-cli,cua-compat:** stop two tests that failed now and then on busy Linux runners ([#11060](https://github.com/trycua/cua/issues/11060)) ([f5c2f55](https://github.com/trycua/cua/commit/f5c2f559919075d0648fd3fb87a5bcfc1a0dacfc))
* **cua-cli:** build command futures on the heap, not in the dispatcher's stack frame ([#11073](https://github.com/trycua/cua/issues/11073)) ([b181fad](https://github.com/trycua/cua/commit/b181fade9eac52b3645035dc56529c1f9275f0b2))
* **cua-cli:** keep sandbox commands off one giant stack frame, end port test race ([#11063](https://github.com/trycua/cua/issues/11063)) ([361aa2d](https://github.com/trycua/cua/commit/361aa2d6e7a43999f20ee627469ed4995fe02fd8))
* **cua-compat,cua-connections:** keep keys apart and state whole in the E2B, Daytona and Modal gateway ([#11026](https://github.com/trycua/cua/issues/11026)) ([af1a749](https://github.com/trycua/cua/commit/af1a74954d48daa8b1295b2e12b677513e487292))
* **cua-daemon:** keep child budgets, VM records and local sockets safe from hostile input and races ([#11001](https://github.com/trycua/cua/issues/11001)) ([b9d8d90](https://github.com/trycua/cua/commit/b9d8d90f5ad62e67b4f8a5176c747ecf58424823))
* **cua-host,cua-telemetry,cua-crash,cua-icon-cache:** keep credentials, opt-outs and other processes safe ([#11018](https://github.com/trycua/cua/issues/11018)) ([0b9adbe](https://github.com/trycua/cua/commit/0b9adbe7ff60059c3b9aee42b748f226cecebe14))
* **cua-hotspot:** keep one connection from holding up or exhausting the peer ([#10981](https://github.com/trycua/cua/issues/10981)) ([fd85bfe](https://github.com/trycua/cua/commit/fd85bfe376ab9f6e66393785df569aa9f8f254dc))
* **cua-keyvault, cua-home:** close gaps in Keyvault consent, storage and site grouping ([#10990](https://github.com/trycua/cua/issues/10990)) ([f9a73d3](https://github.com/trycua/cua/commit/f9a73d37cdc5879171fdd1c0bf106f8fce21b672))
* **cua-keyvault,cua-auth:** keep saved files, device keys, sign-outs and long lists intact ([#11043](https://github.com/trycua/cua/issues/11043)) ([6075152](https://github.com/trycua/cua/commit/607515289b7374cc432fab2a3d692288521ffc49))
* **cua-keyvault:** keep power cuts from locking the vault and refuse unreadable rollback counters ([#10959](https://github.com/trycua/cua/issues/10959)) ([d1ed3cb](https://github.com/trycua/cua/commit/d1ed3cbe1c04be3c286ceb3b831f7aaa87dc32f2))
* **cua-mesh,cua-byoc:** harden peers, cloud share rules and stored state ([#11002](https://github.com/trycua/cua/issues/11002)) ([2167711](https://github.com/trycua/cua/commit/2167711fa85326c8598cbb360e696a45eafc25a5))
* **cua-mesh,cua-share,cua-daemon-core:** end stale shares and access, bound what peers and agents can hold ([#11048](https://github.com/trycua/cua/issues/11048)) ([aa4c7b7](https://github.com/trycua/cua/commit/aa4c7b737b7b4efc3bbd795c0de0b17c14b161c1))
* **cua-netgw:** bound what a guest can use, apply changes to open connections and end cleanly ([#11037](https://github.com/trycua/cua/issues/11037)) ([9bc038f](https://github.com/trycua/cua/commit/9bc038fb075312c06761fde029e3e3a64635c5e4))
* **cua-sdk:** bound, redact and settle the TypeScript and Python SDKs ([#11016](https://github.com/trycua/cua/issues/11016)) ([b6c7b39](https://github.com/trycua/cua/commit/b6c7b39ca7fda5a8bdcbf058f4329d6aa63102e9))
* **cua-spaces-app-core:** gate teleport confirm on site list, pin approvals and redact secrets ([#11004](https://github.com/trycua/cua/issues/11004)) ([d28ffbb](https://github.com/trycua/cua/commit/d28ffbba9f07e08e8f11c30b26b20aff3c11c187))
* **cua-spaces, cua-sdk:** bound what a Space can cost this host and keep keys out of logs and redirects ([#11009](https://github.com/trycua/cua/issues/11009)) ([d202e34](https://github.com/trycua/cua/commit/d202e34cf06ed3f19e3882e677be3bac4c57f06e))
* **cua-spaces,cua-keyvault:** refuse endless Space lifetimes and carry teleport choices through the Keyvault ([#11061](https://github.com/trycua/cua/issues/11061)) ([fcc0e38](https://github.com/trycua/cua/commit/fcc0e38545cc6d88423272b5cff2c06cbc76227d))
* **cua-spaces:** ask before every delete, let the user time updates and keep agents apart ([#10941](https://github.com/trycua/cua/issues/10941)) ([e1cd0ce](https://github.com/trycua/cua/commit/e1cd0ce91584baf04f56c28f3f04be8e1dc398e6))
* **cua-spaces:** bound and check what a Space or a browser profile hands us ([#10992](https://github.com/trycua/cua/issues/10992)) ([f98ce18](https://github.com/trycua/cua/commit/f98ce18a83386a8db97f551eca821c504f2b7fc5))
* **cua-spacesd-server,cua-spaces:** free ended teleport uploads at once and never hold up the Space list for team names ([#11045](https://github.com/trycua/cua/issues/11045)) ([33b721e](https://github.com/trycua/cua/commit/33b721e14291e00ce4483a14787371b797219205))
* **cua-spacesd:** keep shared files, held input and doctor cleanup safe ([#11065](https://github.com/trycua/cua/issues/11065)) ([42eea96](https://github.com/trycua/cua/commit/42eea96cfaa08e95b9cfe5dec32c65cbb6685e36))
* **cua-spacesd:** open private and team shares for people with non-ASCII names ([#10965](https://github.com/trycua/cua/issues/10965)) ([9180791](https://github.com/trycua/cua/commit/918079137b49707727cb9dd8cc19f2084c8426e0))
* **cua-spaces:** enforce agent permissions and keep telemetry on exit ([#11057](https://github.com/trycua/cua/issues/11057)) ([34b6968](https://github.com/trycua/cua/commit/34b6968264c9d7a5e9a55038c00df715b2ec2cf7))
* **cua-spaces:** keep shell profiles and saved settings, confirm shares and cancel closed joins ([#10947](https://github.com/trycua/cua/issues/10947)) ([4130d32](https://github.com/trycua/cua/commit/4130d327ada9255a38536fa7b06a37f7125347cd))
* **cua-viewer:** recover from stalled servers and bound media input ([#10994](https://github.com/trycua/cua/issues/10994)) ([5292436](https://github.com/trycua/cua/commit/529243667397abaec5f178035920cc041aed98c6))
* **cua-vmm, cua-sandbox-core:** bound guest and network input, close proxies fully, keep tokens local ([#11005](https://github.com/trycua/cua/issues/11005)) ([40cd540](https://github.com/trycua/cua/commit/40cd540eb7e0c819f50c9bb862fb93f66795204b))
* **cua-vmm,cua-repo-cache,cua-host:** bound waits, disk use and logs, and escape ids ([#11058](https://github.com/trycua/cua/issues/11058)) ([aa9e875](https://github.com/trycua/cua/commit/aa9e87532932554811ed23771bfc57f492fbbb7b))
* **cua-vmm:** identify VM processes, lock state changes and survive interrupted checkpoints ([#10942](https://github.com/trycua/cua/issues/10942)) ([c1a9985](https://github.com/trycua/cua/commit/c1a9985e2ddfd58b8b90c6bb4b3dc40c58a0b151))
* **cua-vmm:** keep container egress rules, files and secrets apart and safe ([#10927](https://github.com/trycua/cua/issues/10927)) ([9874a1e](https://github.com/trycua/cua/commit/9874a1ee78fb01db26fd6e3f29c28ba499493c8b))
* **cua-vmm:** keep VM admission sums from wrapping and check WHPX setup by code ([#10952](https://github.com/trycua/cua/issues/10952)) ([78676f6](https://github.com/trycua/cua/commit/78676f699feff0a6c8663adaa2356c4c9d61e4b4))
* **cua-vmm:** keep Windows runtime installs, engines and paths apart ([#10945](https://github.com/trycua/cua/issues/10945)) ([d19470f](https://github.com/trycua/cua/commit/d19470f16d37ecf7f352d2e688730df88287cc93))
* **cua-volume,cua-share:** harden share lifetimes, key compare, sync and replication ([#10996](https://github.com/trycua/cua/issues/10996)) ([4b25e9d](https://github.com/trycua/cua/commit/4b25e9dc123ecf122762ffe450d678a230b3627f))
* **cua:** bound media, push and repo cache input from remote hosts ([#11012](https://github.com/trycua/cua/issues/11012)) ([b899d18](https://github.com/trycua/cua/commit/b899d1872e214a99f082274049f670adc7a3bfdc))
* **cua:** bound Space responses in cua-spacesd-client and html5 viewer ([#10998](https://github.com/trycua/cua/issues/10998)) ([d634f93](https://github.com/trycua/cua/commit/d634f93eeb4337328d45f21f89e4447bf2db051f))
* **cua:** harden CI runner pools, PCM audio bounds and provider credential storage ([#11072](https://github.com/trycua/cua/issues/11072)) ([98cdc26](https://github.com/trycua/cua/commit/98cdc2657eeebfa68ce629abb0772ff5b839b137))
* **cua:** harden sandbox lifetimes, state files, addresses and teleport ([#11051](https://github.com/trycua/cua/issues/11051)) ([8483b03](https://github.com/trycua/cua/commit/8483b03543a3876582c8cd99245074aaee6b9643))
* **cua:** harden the media transport, client and viewer ([#11052](https://github.com/trycua/cua/issues/11052)) ([50d62c5](https://github.com/trycua/cua/commit/50d62c58721c9770e29e1be6f5b90f9d020380ea))
* **cua:** keep hosts, sessions and process input working through faults ([#11054](https://github.com/trycua/cua/issues/11054)) ([b5abefc](https://github.com/trycua/cua/commit/b5abefcd63f6aa983cff60a6c6076fd132ea4dc2))
* harden cua-spaces-cli and cua-logging against data loss, leaks and hangs ([#11066](https://github.com/trycua/cua/issues/11066)) ([b0e8c82](https://github.com/trycua/cua/commit/b0e8c829f0fdb2b0535cbbe7db516024cbf8a620))
* harden cua-volume, cua-teleport and cua-byoc against data loss, leaks and orphans ([#11049](https://github.com/trycua/cua/issues/11049)) ([2f8b6a2](https://github.com/trycua/cua/commit/2f8b6a2dbfaa141a941a51bdff6ee31629f6a4c7))
* harden the microVM init, transcript renderer and spacesd doctor ([#11025](https://github.com/trycua/cua/issues/11025)) ([87e6cbc](https://github.com/trycua/cua/commit/87e6cbc5bcbc9409e2e623dca223a4473426facf))
* **teleport:** keep session secrets private while they are captured and sent ([#10986](https://github.com/trycua/cua/issues/10986)) ([39124b7](https://github.com/trycua/cua/commit/39124b7f792fdeede7d92398eac6152795eb24cf))
* **transcript:** make the Rust and Swift renderers follow the terminal in five cases ([#11044](https://github.com/trycua/cua/issues/11044)) ([58d79cd](https://github.com/trycua/cua/commit/58d79cde49e2363694ddcbc084b55c662ebb3c45))

## [0.36.8](https://github.com/trycua/cua/compare/cua-sdk-v0.36.7...cua-sdk-v0.36.8) (2026-12-28)


### Bug Fixes

* **cua-agent-setup:** lock the setup state and swap skills in whole ([#10913](https://github.com/trycua/cua/issues/10913)) ([01484bd](https://github.com/trycua/cua/commit/01484bdc3d1867cdd111e6dbb2a245e368fa12f0))
* **cua-agent-setup:** verify config backups before trusting them ([#10816](https://github.com/trycua/cua/issues/10816)) ([9a09d83](https://github.com/trycua/cua/commit/9a09d83dc4961ce2fedeaab3490e5e8f462a9e2e))
* **cua-auth:** keep sign-out and account switches from being undone ([#10899](https://github.com/trycua/cua/issues/10899)) ([d6a5123](https://github.com/trycua/cua/commit/d6a5123fb73c6eb791e74caa8e7fa19a28c855e6))
* **cua-cli,cua-spacesd-client:** stop the trajectory viewer without killing by pid, keep downloads private ([#10862](https://github.com/trycua/cua/issues/10862)) ([8fc9dd2](https://github.com/trycua/cua/commit/8fc9dd2896f78c14663fbc4e4b0335289dc5c411))
* **cua-cli:** authenticate the cua skills record WebSocket ([#10827](https://github.com/trycua/cua/issues/10827)) ([300f009](https://github.com/trycua/cua/commit/300f00945e11ee5fa1837e27a0fa2441fda5bf47))
* **cua-cli:** confirm AWS host teardown and keep the captioning key off argv ([#10885](https://github.com/trycua/cua/issues/10885)) ([4b9e058](https://github.com/trycua/cua/commit/4b9e0583a15e83a24357357cc03155fcae0d6085))
* **cua-cli:** keep run bundles inside the project and bound saved results ([#10877](https://github.com/trycua/cua/issues/10877)) ([703ce6d](https://github.com/trycua/cua/commit/703ce6da2a6af1f55bc86d60a2e85dfaa01208ad))
* **cua-cli:** reconnect sb port-forward when the daemon stops or restarts ([#10826](https://github.com/trycua/cua/issues/10826)) ([30b1d6f](https://github.com/trycua/cua/commit/30b1d6fd99945b90a313d82ae39b685e331faf4b)), closes [#10727](https://github.com/trycua/cua/issues/10727)
* **cua-cli:** require Host, Origin, and token validation for local trajectory viewer server ([#10821](https://github.com/trycua/cua/issues/10821)) ([2b391a4](https://github.com/trycua/cua/commit/2b391a45e69bf58b86a8dadf7fba0186a4f946e0))
* **cua-compat:** isolate builds, storage and credentials between gateway users ([#10873](https://github.com/trycua/cua/issues/10873)) ([b82e967](https://github.com/trycua/cua/commit/b82e967b9c1ee58b3b67783ee9150b16ad141241))
* **cua-compat:** pin tsx and the Modal client runtime to locked hashes ([#10890](https://github.com/trycua/cua/issues/10890)) ([4e95e99](https://github.com/trycua/cua/commit/4e95e9960d8307a71fa80ce154c0aa3daca0c1e3))
* **cua-daemon,cua-share:** require OS user presence for team/public shares and harden file serving against symlink swaps ([#10786](https://github.com/trycua/cua/issues/10786)) ([0932a43](https://github.com/trycua/cua/commit/0932a43ea1166b5c3ef337bdcf6f050bfc0e2c39))
* **cua-keyvault:** bound Windows peer checks and keep no items from a refused approval ([#10914](https://github.com/trycua/cua/issues/10914)) ([995d280](https://github.com/trycua/cua/commit/995d2803d930ed0d51c02caa91412874411c0237))
* **cua-keyvault:** check the passphrase for real when it stands in for the owner ([#10824](https://github.com/trycua/cua/issues/10824)) ([f87a27e](https://github.com/trycua/cua/commit/f87a27e025190efdbf44e54f2e1f87d35a8cd221))
* **cua-netgw:** judge reverse DNS by the rules, follow the host's name servers and bound the event log ([#10917](https://github.com/trycua/cua/issues/10917)) ([d35b565](https://github.com/trycua/cua/commit/d35b56596d9d0320bb63ee40fef388bf8ff5662c))
* **cua-netgw:** make allowed names work under none, recheck dials and cap flows ([#10896](https://github.com/trycua/cua/issues/10896)) ([6b9b9d4](https://github.com/trycua/cua/commit/6b9b9d4df06ab3c565018aeff6742e851b3cd323))
* **cua-relay:** assign a unique share label per machine ([#10878](https://github.com/trycua/cua/issues/10878)) ([a32bfc5](https://github.com/trycua/cua/commit/a32bfc59ad5c289903f75b4383a10843d11989d4))
* **cua-repo-cache:** keep the repo cache read-only and apart from job caches ([#10882](https://github.com/trycua/cua/issues/10882)) ([f606d05](https://github.com/trycua/cua/commit/f606d053e96049c3f6bd264fbe8cbf04d5d677c1))
* **cua-spaces,cua-daemon-core,cua-share:** tighten viewer proxy, exit, share and snapshot source checks ([#10879](https://github.com/trycua/cua/issues/10879)) ([f362b15](https://github.com/trycua/cua/commit/f362b15dcd58ad58f32fdbcc2970eefd7bdbb19d))
* **cua-spaces:** enforce caller isolation on shared-host Space creation, images, forks, cancels, and trees ([#10764](https://github.com/trycua/cua/issues/10764)) ([88fdfd1](https://github.com/trycua/cua/commit/88fdfd1a2dd160758d779220f0da180b832fc54d))
* **cua-spaces:** keep every saved routine and never fire one twice ([#10847](https://github.com/trycua/cua/issues/10847)) ([2616b99](https://github.com/trycua/cua/commit/2616b995e7c3800eeb5e7600425c2dc08f9ef854))
* **cua-spaces:** send only approved teleport items and open them where they landed ([#10857](https://github.com/trycua/cua/issues/10857)) ([a82c0c2](https://github.com/trycua/cua/commit/a82c0c2c4a5d02bf5c4a560000a0069b14150373))
* **cua-teleport:** bound bundles and uploads, and clean up staged sessions ([#10915](https://github.com/trycua/cua/issues/10915)) ([518091e](https://github.com/trycua/cua/commit/518091ec2c45e8c48a0dad23ec66fe3e53d2d568))
* **cua-vmm:** bound microVM output, publish images atomically and harden checkpoints ([#10908](https://github.com/trycua/cua/issues/10908)) ([e692855](https://github.com/trycua/cua/commit/e6928556a2dbec60e379673ec63e613c088ce608))
* **cua-vmm:** never delete the Windows Linux runtime's disk during setup ([#10829](https://github.com/trycua/cua/issues/10829)) ([56fbf4d](https://github.com/trycua/cua/commit/56fbf4dd9e4facf9ae2d7c27ac6dbc5c61147791))
* **cua-vmm:** never erase config.toml when sizing the Linux runtime ([#10903](https://github.com/trycua/cua/issues/10903)) ([e8b3b6f](https://github.com/trycua/cua/commit/e8b3b6f6c894c1860b8dccc3a54968f9c011a3f2))
* **cua-vmm:** pin the SSH host key of the Hyper-V runtime VM ([#10898](https://github.com/trycua/cua/issues/10898)) ([5a93df0](https://github.com/trycua/cua/commit/5a93df019961964fe4c13b0be6969e2d396388c8))
* **cua-vmm:** verify who serves the Windows engine pipe and cap dockerd.log ([#10902](https://github.com/trycua/cua/issues/10902)) ([8eeb261](https://github.com/trycua/cua/commit/8eeb2612100091bc714c9cf92549a77b93dd995f))
* **cua-volume:** authenticate local mounts and enforce atomic rename flags ([#10801](https://github.com/trycua/cua/issues/10801)) ([d67ef0c](https://github.com/trycua/cua/commit/d67ef0c1422c4cff7fb1daedf6f8f6430f95313a))
* **cua-volume:** keep versions in the store, audit events visible and scanned copies exact ([#10916](https://github.com/trycua/cua/issues/10916)) ([b447726](https://github.com/trycua/cua/commit/b44772687115bdd9eccc94fa5eb24c56934d6e37))
* **cua:** delete the Space when a thread fails to start, and ask before an unencrypted teleport ([#10855](https://github.com/trycua/cua/issues/10855)) ([08e85a0](https://github.com/trycua/cua/commit/08e85a0dd2776193917ae55ff038dd089f0e61ab))
* **cua:** enforce sealed delivery for request_site_login and harden TOFU pin validation ([#10819](https://github.com/trycua/cua/issues/10819)) ([4730a08](https://github.com/trycua/cua/commit/4730a08ecfe8fdae618d2f5be54a40e96930942c))
* **cua:** keep provider tokens from web pages and local forwards alive ([#10907](https://github.com/trycua/cua/issues/10907)) ([97534bb](https://github.com/trycua/cua/commit/97534bb166f0735be36334857a8d38ccf8729bc7))
* **cua:** keep shared-host jobs apart from the host's owner and each other ([#10856](https://github.com/trycua/cua/issues/10856)) ([244e949](https://github.com/trycua/cua/commit/244e9495eed235e59786319974d82562091cbed3))
* **cua:** never delete QEMU disk layers a VM may still need ([#10894](https://github.com/trycua/cua/issues/10894)) ([5850612](https://github.com/trycua/cua/commit/5850612f8c3ee4379161f4c646c53a7c7aadd639))
* **cua:** verify downloaded tools against pinned SHA-256 digests ([#10886](https://github.com/trycua/cua/issues/10886)) ([38eedc1](https://github.com/trycua/cua/commit/38eedc11aeeb2b870ff61cf58d74f39b6cf59aaf))
* **cua:** verify the host service, gVisor, Lume and CI installs against pinned identities ([#10887](https://github.com/trycua/cua/issues/10887)) ([c3195c3](https://github.com/trycua/cua/commit/c3195c3a26f2623a7849e0ab8f87fc22c7384488))
* **daemon:** scope env credentials, keep encoded paths and bound MCP sessions ([#10891](https://github.com/trycua/cua/issues/10891)) ([7f9460a](https://github.com/trycua/cua/commit/7f9460ae85f4dcef3ddd26571105baed6193a807))
* **daemon:** scope service credentials and contain redirects ([#10864](https://github.com/trycua/cua/issues/10864)) ([ba73a43](https://github.com/trycua/cua/commit/ba73a43243cd39c331e3f0ee47f3f2d004d30bdc))
* **lume:** keep pulled images on NAT and verify manifest digests ([#10905](https://github.com/trycua/cua/issues/10905)) ([d1d0521](https://github.com/trycua/cua/commit/d1d0521bccab89d0bdac259425e5d37e733724b1))
* **lume:** require bearer auth on HTTP server and move daemon logs to private user directories ([#10796](https://github.com/trycua/cua/issues/10796)) ([f8189f9](https://github.com/trycua/cua/commit/f8189f949942bb3990f4668c1a326484d96cfce6))
* **pi-durable:** isolate Spaces per log, enforce epoch fencing, and harden recovery ([#10851](https://github.com/trycua/cua/issues/10851)) ([35a1339](https://github.com/trycua/cua/commit/35a1339ec0f90d91dc8595385fa64fba37eba5d8))
* **sandbox:** preserve machine identity across Space restarts ([#10820](https://github.com/trycua/cua/issues/10820)) ([689fe07](https://github.com/trycua/cua/commit/689fe077a480c9a7d40cf1ec96670d0329a05015)), closes [#10781](https://github.com/trycua/cua/issues/10781)
* **spaces:** harden desktop links, page policy and the TypeScript HTTP transport ([#10875](https://github.com/trycua/cua/issues/10875)) ([a8329ac](https://github.com/trycua/cua/commit/a8329acc0a08aff051e932fd7ef373b036466c17))
* **spaces:** restrict cloud budget changes to the local user ([#10797](https://github.com/trycua/cua/issues/10797)) ([64a0a2f](https://github.com/trycua/cua/commit/64a0a2f9968bf137b97840a28ead22c0e151f8a6))
* **spaces:** sync local clipboard before forwarding paste in app viewers ([#10834](https://github.com/trycua/cua/issues/10834)) ([a6ed7fa](https://github.com/trycua/cua/commit/a6ed7fa06c7d8badcd3433d66b1b99bbc31d16f6)), closes [#10800](https://github.com/trycua/cua/issues/10800)

## [0.36.7](https://github.com/trycua/cua/compare/cua-sdk-v0.36.6...cua-sdk-v0.36.7) (2026-12-28)


### Bug Fixes

* **cua-cli:** keep read-only MCP grants from writing to the host or canceling runs ([#10788](https://github.com/trycua/cua/issues/10788)) ([04c72be](https://github.com/trycua/cua/commit/04c72be45359b78efc82f3c043df6cee9b35687c))
* **cua-vmm,cua-image:** bind registry credentials strictly to matching registry hosts ([#10785](https://github.com/trycua/cua/issues/10785)) ([e587aaa](https://github.com/trycua/cua/commit/e587aaad1ae9bcdee3fd016d8483e82fc1a52418))

## [0.36.6](https://github.com/trycua/cua/compare/cua-sdk-v0.36.5...cua-sdk-v0.36.6) (2026-12-28)


### Bug Fixes

* **cua-image:** run WSL Windows installer QMP over stdio pipes and harden staging scripts ([#10763](https://github.com/trycua/cua/issues/10763)) ([019aa0e](https://github.com/trycua/cua/commit/019aa0ec02cd45c7ebe867a84e866cbf5d24fe05))
* **cua-keyvault:** bind deliveries, grants, and rules to immutable 128-bit Space instance IDs ([#10740](https://github.com/trycua/cua/issues/10740)) ([2dc0fce](https://github.com/trycua/cua/commit/2dc0fce99d7f397f5ac985114099d7005a1e1776))
* **cua-spaces-ext:** fail closed on missing or truncated persistent home saves ([#10753](https://github.com/trycua/cua/issues/10753)) ([71e9272](https://github.com/trycua/cua/commit/71e9272fc74d34f68bf9c882e30850bfd59256d2))
* **cua-spacesd:** length-prefix signed file links and harden volume mountpoint resolution ([#10768](https://github.com/trycua/cua/issues/10768)) ([974f309](https://github.com/trycua/cua/commit/974f3093ee459fcf6bba8e5da343809e1d3c1f04))
* **cua-vmm:** verify container and Lume VM ownership before lifecycle and exec operations ([#10755](https://github.com/trycua/cua/issues/10755)) ([67a2845](https://github.com/trycua/cua/commit/67a2845da1b10b919562180d633f4289f46b93a7))
* **cua-volume:** fail closed on damaged oplogs, harden replica elections, and prevent join divergence ([#10782](https://github.com/trycua/cua/issues/10782)) ([011dd2d](https://github.com/trycua/cua/commit/011dd2d0a59b0ed57ec6528e09b7a2d9a97962cb))
* **cua:** fail closed in QEMU layer collection and harden rootfs layer unpacking ([#10769](https://github.com/trycua/cua/issues/10769)) ([23a6f09](https://github.com/trycua/cua/commit/23a6f09ae6ff6b4d1f56a4ab13895a224d8d50f0))
* **cua:** fail closed on relay seal pins and enforce network rules on build and checkpoint forks ([#10772](https://github.com/trycua/cua/issues/10772)) ([76b5581](https://github.com/trycua/cua/commit/76b558151b8f44807b061edb757b538a6e67a539))

## [0.36.5](https://github.com/trycua/cua/compare/cua-sdk-v0.36.4...cua-sdk-v0.36.5) (2026-12-27)


### Bug Fixes

* **cua-daemon:** isolate child-channel tool calls, pool runs, and cloud placement ([#10754](https://github.com/trycua/cua/issues/10754)) ([8adb10b](https://github.com/trycua/cua/commit/8adb10b0c4b4dbb8154e0875f0c1ea37e634fabb))
* **cua-spaces:** validate host download paths cross-platform and harden Volume ACL and VFS name checks ([#10749](https://github.com/trycua/cua/issues/10749)) ([33f5c47](https://github.com/trycua/cua/commit/33f5c47cccfd1134e7100d8ae4569d8bae94e6b7))
* **cua-vmm:** never remove a golden QEMU disk that a VM is layered on, and refuse foreign /dev/shm directories ([#10744](https://github.com/trycua/cua/issues/10744)) ([4a9df50](https://github.com/trycua/cua/commit/4a9df504ecdb484367d612d4ee0a9972aafa9c92))

## [0.36.4](https://github.com/trycua/cua/compare/cua-sdk-v0.36.3...cua-sdk-v0.36.4) (2026-12-27)


### Bug Fixes

* **cua-byoc:** serialize state.json with OS file lock, atomic host promotion, and fail-closed autosweep ([#10736](https://github.com/trycua/cua/issues/10736)) ([be32a95](https://github.com/trycua/cua/commit/be32a9538c5cfef7f87fc6f56dd00d599f62c1b6))
* **cua-cli:** allowlist MCP --out extensions and refuse overwrites ([#10741](https://github.com/trycua/cua/issues/10741)) ([165cbe0](https://github.com/trycua/cua/commit/165cbe026b8a803ef7d2c18e33619deeb204bc33))
* **cua-sandbox-core:** preserve and fail closed on network settings across forks and checkpoints ([#10731](https://github.com/trycua/cua/issues/10731)) ([7e60d9d](https://github.com/trycua/cua/commit/7e60d9ddca77cc4e90f4dba435565c0255f7d656))
* **cua-spacesd:** prevent Move overwrite data loss with atomic swap and safe cross-device relocation ([#10711](https://github.com/trycua/cua/issues/10711)) ([6da94fa](https://github.com/trycua/cua/commit/6da94fa0398e814132a2eadbdb5943f855389fba))
* **cua-spaces:** enforce live fail-closed Space network rules on manual hotspots ([#10737](https://github.com/trycua/cua/issues/10737)) ([95e8b6c](https://github.com/trycua/cua/commit/95e8b6c0a5ae9fb9f2ec7913a27208615521715d))
* **cua-spaces:** require affirmative relay evidence before deleting pool hosts in elastic_reconcile ([#10730](https://github.com/trycua/cua/issues/10730)) ([2164516](https://github.com/trycua/cua/commit/216451601b6667372863f6a3c2c54e44e603bceb))
* **cua-vmm:** fail closed on unreadable or invalid Lume network.json and persist durable policy ([#10726](https://github.com/trycua/cua/issues/10726)) ([4a806b9](https://github.com/trycua/cua/commit/4a806b92b5642610d51d301da38c4c2fbb2ea364))
* **cua-vmm:** validate untrusted disk image headers in Rust before qemu-img and enforce checkpoint containment ([#10724](https://github.com/trycua/cua/issues/10724)) ([7116b50](https://github.com/trycua/cua/commit/7116b500cc93419b486370c98ea5f2d651cef6a7))

## [0.36.3](https://github.com/trycua/cua/compare/cua-sdk-v0.36.2...cua-sdk-v0.36.3) (2026-12-27)


### Bug Fixes

* **cua-spaces-cluster:** harden gang dual-execution fencing across partitions, host removal, and coordinator takeover ([#10713](https://github.com/trycua/cua/issues/10713)) ([96355e6](https://github.com/trycua/cua/commit/96355e69f3e2fa6b0dd287fb1375e8b8cda4e9f1))
* **cua-spaces:** enforce host-port allowlist, per-Space serialization, and teardown retries ([#10717](https://github.com/trycua/cua/issues/10717)) ([d902d21](https://github.com/trycua/cua/commit/d902d21023047864fb5bbf3c1d6d98a8ca01ef5f))
* **cua-spaces:** fail closed on exit policy errors, apply live rule updates, and isolate hotspot ownership ([#10712](https://github.com/trycua/cua/issues/10712)) ([bce0c20](https://github.com/trycua/cua/commit/bce0c20b39e6210c6bf09055fa23deafdb822faf))
* **cua-vmm:** build microVM ext4 rootfs in-process from an in-memory OCI layer tree ([#10716](https://github.com/trycua/cua/issues/10716)) ([1f3b11d](https://github.com/trycua/cua/commit/1f3b11d1d7bd6b2bcf597d598f26e94477f16390))


### Performance Improvements

* **cua-compat:** use O(1) id lookup in Daytona::find and isolate overhead guard ([#10719](https://github.com/trycua/cua/issues/10719)) ([f701978](https://github.com/trycua/cua/commit/f701978d4af895aa4c5a35a0332bed0eff764bba))

## [0.36.2](https://github.com/trycua/cua/compare/cua-sdk-v0.36.1...cua-sdk-v0.36.2) (2026-12-27)


### Bug Fixes

* **cua-daemon-core:** unlock InstanceLock on drop ([#10705](https://github.com/trycua/cua/issues/10705)) ([a949a6a](https://github.com/trycua/cua/commit/a949a6ab5ae3f482d42ac5785bc1367faf6ddcbc))
* **cua-volume:** release replica state lock during owner disk I/O and harden takeover recovery ([#10709](https://github.com/trycua/cua/issues/10709)) ([8f7330a](https://github.com/trycua/cua/commit/8f7330ab16135a9ef160e361e500557883f136ca))

## [0.36.1](https://github.com/trycua/cua/compare/cua-sdk-v0.36.0...cua-sdk-v0.36.1) (2026-12-27)


### Bug Fixes

* **cua-compat:** support daytona 2.x v0-sdk and 0.233+ multi-node surface ([#10684](https://github.com/trycua/cua/issues/10684)) ([b91c003](https://github.com/trycua/cua/commit/b91c0034fbc54d9da1c45c0a243e59e5e877b575))
* **cua-daemon-core:** strip ai.cua.create label in warm-pool templates ([#10682](https://github.com/trycua/cua/issues/10682)) ([35a32ee](https://github.com/trycua/cua/commit/35a32ee728e1964759c90a13b2e1e308c692b400))
* **cua-vmm:** pass -config in Lume fake_running_gateway test fixture ([#10690](https://github.com/trycua/cua/issues/10690)) ([6b88de1](https://github.com/trycua/cua/commit/6b88de16e2a8c6c3d7c17bf75d4f9089bc87fd45))
* **cua-vmm:** use compact /24 tree subnets and surface rollout guard failures ([#10685](https://github.com/trycua/cua/issues/10685)) ([219f69a](https://github.com/trycua/cua/commit/219f69a0c9cd1766d1ef8d5b8615e128042ffc3f))

## [0.36.0](https://github.com/trycua/cua/compare/cua-sdk-v0.35.14...cua-sdk-v0.36.0) (2026-12-27)


### ⚠ BREAKING CHANGES

* **cua-driver:** reduce the binary to a clap CLI and daemon shell ([#10628](https://github.com/trycua/cua/issues/10628))

### Features

* **cua-driver:** reduce the binary to a clap CLI and daemon shell ([#10628](https://github.com/trycua/cua/issues/10628)) ([116adc6](https://github.com/trycua/cua/commit/116adc68e7d2311299e45740f2650f03cc4b0697))


### Bug Fixes

* **cua-cli:** fail closed on unavailable --steps and decouple linux push from docker ([#10673](https://github.com/trycua/cua/issues/10673)) ([1a51bb6](https://github.com/trycua/cua/commit/1a51bb6fe4d8ea1f51bc3ab7b1298f64ee921a16))
* **cua-relay:** settle mesh joins and revocations under one lock order ([#10675](https://github.com/trycua/cua/issues/10675)) ([05f2442](https://github.com/trycua/cua/commit/05f24421a12a26740a33c149d9f28dfd07eb7e9d))
* **cua-spaces:** avoid duplicate sample when starting resources loop ([#10654](https://github.com/trycua/cua/issues/10654)) ([dd596c5](https://github.com/trycua/cua/commit/dd596c5f2d8f69b18aa08516d2ce310a27dbe730))
* **cua-vmm:** trust the host's proxy CA in the built-in Linux runtime ([#10643](https://github.com/trycua/cua/issues/10643)) ([d948d03](https://github.com/trycua/cua/commit/d948d03a665329ce911ead95da6e54da49d037de)), closes [#7964](https://github.com/trycua/cua/issues/7964)
* **cua-volume:** eliminate shipper lost wakeup, RTT poisoning, and sim races ([#10668](https://github.com/trycua/cua/issues/10668)) ([02a1689](https://github.com/trycua/cua/commit/02a168930ab23c71b0e8ae1faa2bb0cd0e2ba29d))
* **cua-volume:** only a new acknowledgement makes writes wait for a machine again ([#10652](https://github.com/trycua/cua/issues/10652)) ([638e048](https://github.com/trycua/cua/commit/638e048b19b99186c0d95bd3aa6b12661a52871d))
* **cua-volume:** surface fs listing errors and tighten supervision ([#10680](https://github.com/trycua/cua/issues/10680)) ([a15e986](https://github.com/trycua/cua/commit/a15e986283ebdbca3d9063521731fa60b4eb7b97))
* **keyvault:** avoid SUN_LEN staging overflow and surface reclaim retry errors ([#10653](https://github.com/trycua/cua/issues/10653)) ([a39c9f6](https://github.com/trycua/cua/commit/a39c9f6cd0ee7c7f3958411af17eee2b5030f96e))

## [0.35.14](https://github.com/trycua/cua/compare/cua-sdk-v0.35.13...cua-sdk-v0.35.14) (2026-12-27)


### Bug Fixes

* **cua-cluster:** use portable PCI fixture dir names in sysinfo test ([#10611](https://github.com/trycua/cua/issues/10611)) ([ed1651e](https://github.com/trycua/cua/commit/ed1651ec84dbf3780a24e9c22a2add2c85c5ed8a)), closes [#6744](https://github.com/trycua/cua/issues/6744)
* **cua-spaces:** list agent runs without starting a process ([#10605](https://github.com/trycua/cua/issues/10605)) ([ce8d0dc](https://github.com/trycua/cua/commit/ce8d0dc4dcf1454bd52b59fdef205e8c38a8a8e2)), closes [#10341](https://github.com/trycua/cua/issues/10341)
* **cua-spaces:** report real unreachable cause instead of missing cua-spacesd ([#10609](https://github.com/trycua/cua/issues/10609)) ([c59eef9](https://github.com/trycua/cua/commit/c59eef9ecf7db2a0edf806c9db6cbb01d9d26569)), closes [#6339](https://github.com/trycua/cua/issues/6339)

## [0.35.13](https://github.com/trycua/cua/compare/cua-sdk-v0.35.12...cua-sdk-v0.35.13) (2026-12-27)


### Bug Fixes

* **cua:** clean up orphaned Lume dirs on delete and Linux pre-create failure ([#10597](https://github.com/trycua/cua/issues/10597)) ([9716724](https://github.com/trycua/cua/commit/9716724769427ecaac00c6a1f308a05908708850)), closes [#10331](https://github.com/trycua/cua/issues/10331)

## [0.35.12](https://github.com/trycua/cua/compare/cua-sdk-v0.35.11...cua-sdk-v0.35.12) (2026-12-27)


### Bug Fixes

* **agents:** stop overwriting saved Hermes configuration ([#10566](https://github.com/trycua/cua/issues/10566)) ([2ba6c31](https://github.com/trycua/cua/commit/2ba6c31596599a2939dbc3c17992d4786b900ad3))
* **sdk:** keep Keyvault payloads consistent when a batch commit fails ([#10562](https://github.com/trycua/cua/issues/10562)) ([e87b8ff](https://github.com/trycua/cua/commit/e87b8ffd0c6345de0ee178cda8aea5aadf5c443e))

## [0.35.11](https://github.com/trycua/cua/compare/cua-sdk-v0.35.10...cua-sdk-v0.35.11) (2026-12-26)


### Bug Fixes

* **cua-cli:** run cua do shell in cmd.exe on Windows and say why it failed ([#10529](https://github.com/trycua/cua/issues/10529)) ([2254557](https://github.com/trycua/cua/commit/225455703074e7fd7addc10f8a494401756d1e38))
* **cua-daemon:** stop background writers from recreating deleted homes ([#10534](https://github.com/trycua/cua/issues/10534)) ([53b7e12](https://github.com/trycua/cua/commit/53b7e12267795a20765ab8bf33c6507fb0e740d7))

## [0.35.10](https://github.com/trycua/cua/compare/cua-sdk-v0.35.9...cua-sdk-v0.35.10) (2026-12-26)


### Bug Fixes

* **cua-cli:** encode member credential names for storage ([#10503](https://github.com/trycua/cua/issues/10503)) ([61f8d5a](https://github.com/trycua/cua/commit/61f8d5ad8154cd34dbcca5379f38ae0ae2e632a5))
* **cua-sdk:** accept unset runtime paths in doctor ([#10502](https://github.com/trycua/cua/issues/10502)) ([ffeb7c8](https://github.com/trycua/cua/commit/ffeb7c8939055bf7c5e13ab1ef885d9af9770057))
* **cua-volume:** read current content on a bucket without versioning ([#10506](https://github.com/trycua/cua/issues/10506)) ([ab9484b](https://github.com/trycua/cua/commit/ab9484b71e478f5b15c3f5ab88e12ae77f77620a))
* **cua:** unblock agent home save and restore in macOS Spaces ([#10505](https://github.com/trycua/cua/issues/10505)) ([5ad88b9](https://github.com/trycua/cua/commit/5ad88b9257f6fe0433bfec6671421b9836fc3bf7))
* **runtime:** setup lume starts the pinned built-in Lume its plan names ([#10504](https://github.com/trycua/cua/issues/10504)) ([02985d0](https://github.com/trycua/cua/commit/02985d05642c1c7f482ad7c7ffbf46362040ece4))

## [0.35.9](https://github.com/trycua/cua/compare/cua-sdk-v0.35.8...cua-sdk-v0.35.9) (2026-12-26)


### Bug Fixes

* **agents:** suppress replayed history when resuming ACP sessions ([#10491](https://github.com/trycua/cua/issues/10491)) ([25f3ccf](https://github.com/trycua/cua/commit/25f3ccf3a662397e530745a4e422c6eda9149597))

## [0.35.8](https://github.com/trycua/cua/compare/cua-sdk-v0.35.7...cua-sdk-v0.35.8) (2026-12-26)


### Bug Fixes

* **cua-cluster:** share scarcity-gated host memory pressure via cua-home ([#10465](https://github.com/trycua/cua/issues/10465)) ([ccd7401](https://github.com/trycua/cua/commit/ccd74011d84a044e9acea51bfd6feb9dfac723bf))

## [0.35.7](https://github.com/trycua/cua/compare/cua-sdk-v0.35.6...cua-sdk-v0.35.7) (2026-12-25)


### Performance Improvements

* **keyvault:** save the index once per delivery ([#10353](https://github.com/trycua/cua/issues/10353)) ([482f9c0](https://github.com/trycua/cua/commit/482f9c037a5c6c77ca2048f53a5414d7cf51ffc6))

## [0.35.6](https://github.com/trycua/cua/compare/cua-sdk-v0.35.5...cua-sdk-v0.35.6) (2026-12-25)


### Bug Fixes

* **cua:** defer Lume start metadata until the VM exists ([#10393](https://github.com/trycua/cua/issues/10393)) ([8fd0647](https://github.com/trycua/cua/commit/8fd0647a582631508764f226ae37d8e8a8479495))


### Performance Improvements

* **cua-cli:** stop loading the system certificates in every command ([#10348](https://github.com/trycua/cua/issues/10348)) ([54508c4](https://github.com/trycua/cua/commit/54508c4e2d0f79311071ee10650dddd7c9dc1bcb))

## [0.35.5](https://github.com/trycua/cua/compare/cua-sdk-v0.35.4...cua-sdk-v0.35.5) (2026-12-25)


### Bug Fixes

* **sdk:** say "not found" once when a Volume path is missing ([#6276](https://github.com/trycua/cua/issues/6276)) ([e3cd39a](https://github.com/trycua/cua/commit/e3cd39a17f757a3e970202dba876ce303721b8ba))

## [0.35.4](https://github.com/trycua/cua/compare/cua-sdk-v0.35.3...cua-sdk-v0.35.4) (2026-12-25)


### Bug Fixes

* **cua:** secure container starts probe the engine host once, and the RL-rollout guard times cold creates ([#9149](https://github.com/trycua/cua/issues/9149)) ([7f42da4](https://github.com/trycua/cua/commit/7f42da4161e167e36430207ccea0d4be9284438c)), closes [#7624](https://github.com/trycua/cua/issues/7624)

## [0.35.3](https://github.com/trycua/cua/compare/cua-sdk-v0.35.2...cua-sdk-v0.35.3) (2026-12-25)


### Bug Fixes

* **bench:** report peak running count for density runs ([#9922](https://github.com/trycua/cua/issues/9922)) ([c847bdd](https://github.com/trycua/cua/commit/c847bdd0378e9f7032e23066b8b2afb3db34df04))

## [0.35.2](https://github.com/trycua/cua/compare/cua-sdk-v0.35.1...cua-sdk-v0.35.2) (2026-12-25)


### Bug Fixes

* **cua-daemon-core:** cut a long error to fit in a status ([#9203](https://github.com/trycua/cua/issues/9203)) ([41f2453](https://github.com/trycua/cua/commit/41f2453a5d93a39080f6f35cf0d21223403d64a7))
* **cua-sdk:** keep presence cursors off QUIC through a daemon passthrough ([#8944](https://github.com/trycua/cua/issues/8944)) ([f5c9e0a](https://github.com/trycua/cua/commit/f5c9e0a2bf021e108a85a45439cad88584dd7eae))
* **spaces:** cancel the volume relay after guest detach ([#8962](https://github.com/trycua/cua/issues/8962)) ([2d5d993](https://github.com/trycua/cua/commit/2d5d993f30c1280886efdb6cc9498909a2ec5c21))

## [0.35.1](https://github.com/trycua/cua/compare/cua-sdk-v0.35.0...cua-sdk-v0.35.1) (2026-12-25)


### Bug Fixes

* **cua-vmm:** correct Windows host wording in runtime diagnostics ([#10243](https://github.com/trycua/cua/issues/10243)) ([0ec86d2](https://github.com/trycua/cua/commit/0ec86d245877a4c4b9a640d39db73b7d2bbcf18b))

## [0.35.0](https://github.com/trycua/cua/compare/cua-sdk-v0.34.10...cua-sdk-v0.35.0) (2026-12-24)


### ⚠ BREAKING CHANGES

* **cua-driver:** Use browser CDP for pages, click and press_key for gestures, get_desktop_state for display and pointer metadata, and set_agent_cursor for live cursor updates. Migrate Spaces, generated SDK bindings, CLI documentation, and test clients together.

### Features

* **cua-driver:** retire the page stack and consolidate desktop tools ([#10280](https://github.com/trycua/cua/issues/10280)) ([d283957](https://github.com/trycua/cua/commit/d2839575820c9eb8339412f42b1a704d81ee2919))

## [0.34.10](https://github.com/trycua/cua/compare/cua-sdk-v0.34.9...cua-sdk-v0.34.10) (2026-12-23)


### Bug Fixes

* **cua-cli:** clarify which AWS resources receive --tag (CUA-5356) ([#10267](https://github.com/trycua/cua/issues/10267)) ([4b8c778](https://github.com/trycua/cua/commit/4b8c77837acc4cf1922890d20fbbd46e7814ee68)), closes [#8808](https://github.com/trycua/cua/issues/8808)

## [0.34.9](https://github.com/trycua/cua/compare/cua-sdk-v0.34.8...cua-sdk-v0.34.9) (2026-12-23)


### Bug Fixes

* **keyvault:** verify Linux AppImage peers via FUSE mount and bundle pin (CUA-5356) ([#10259](https://github.com/trycua/cua/issues/10259)) ([4cf5e5d](https://github.com/trycua/cua/commit/4cf5e5d46ad7956aba10407a97cf8f5b27dd437f)), closes [#9231](https://github.com/trycua/cua/issues/9231)

## [0.34.8](https://github.com/trycua/cua/compare/cua-sdk-v0.34.7...cua-sdk-v0.34.8) (2026-12-23)


### Bug Fixes

* **cua-vmm:** track, stop, and reap orphaned pasta helpers ([#10237](https://github.com/trycua/cua/issues/10237)) ([c81f596](https://github.com/trycua/cua/commit/c81f5964a2d1607f2ac29edba30c44fc98ffd28c)), closes [#9320](https://github.com/trycua/cua/issues/9320)
* **relay,mesh:** eliminate mesh netmap recomputation stalls and delivery gaps ([#10240](https://github.com/trycua/cua/issues/10240)) ([af4ccfb](https://github.com/trycua/cua/commit/af4ccfb9309918c896e761d7e67f69b453fcda02)), closes [#6041](https://github.com/trycua/cua/issues/6041)

## [0.34.7](https://github.com/trycua/cua/compare/cua-sdk-v0.34.6...cua-sdk-v0.34.7) (2026-12-23)


### Bug Fixes

* **spaces:** list persisted local sandboxes not yet in spaces.json ([#10235](https://github.com/trycua/cua/issues/10235)) ([d3dbcaa](https://github.com/trycua/cua/commit/d3dbcaab0ad56bbd686fcb347a9d84d7c2766888)), closes [#4819](https://github.com/trycua/cua/issues/4819)

## [0.34.6](https://github.com/trycua/cua/compare/cua-sdk-v0.34.5...cua-sdk-v0.34.6) (2026-12-23)


### Bug Fixes

* **sandbox:** scope create rollback to the attempt that created the sandbox ([#10221](https://github.com/trycua/cua/issues/10221)) ([5919731](https://github.com/trycua/cua/commit/591973179e89b1bf324fe1e8a17e463b256cfea0)), closes [#10086](https://github.com/trycua/cua/issues/10086)
* **spaces,cluster:** resolve locally provided durable Spaces and recover single-host pending state ([#10224](https://github.com/trycua/cua/issues/10224)) ([0ae900d](https://github.com/trycua/cua/commit/0ae900d3151c3d6248b48ae99bb28958e2d772c7)), closes [#6257](https://github.com/trycua/cua/issues/6257)

## [0.34.5](https://github.com/trycua/cua/compare/cua-sdk-v0.34.4...cua-sdk-v0.34.5) (2026-12-23)


### Bug Fixes

* **cua-cli:** exit 4 from cua auth whoami when no session is stored ([#10210](https://github.com/trycua/cua/issues/10210)) ([5ab5050](https://github.com/trycua/cua/commit/5ab5050fec5b831f5b076e9bf8fa5278f8c58bac)), closes [#4705](https://github.com/trycua/cua/issues/4705)
* **spaces:** classify direct hosts as computers and surface host lookup errors ([#10201](https://github.com/trycua/cua/issues/10201)) ([97b11b7](https://github.com/trycua/cua/commit/97b11b76e16bea3952639aefbeb81e6a089504ae))

## [0.34.4](https://github.com/trycua/cua/compare/cua-sdk-v0.34.3...cua-sdk-v0.34.4) (2026-12-23)


### Bug Fixes

* **daemon:** enforce single-instance takeover and stop concurrent launches ([#10196](https://github.com/trycua/cua/issues/10196)) ([be9186d](https://github.com/trycua/cua/commit/be9186dced1c6c61cc287adf025a77daef66e62b))

## [0.34.3](https://github.com/trycua/cua/compare/cua-sdk-v0.34.2...cua-sdk-v0.34.3) (2026-12-23)


### Bug Fixes

* **cua-daemon,cua-spaces:** refresh endpoints and re-attach volume/relay on restart ([#10179](https://github.com/trycua/cua/issues/10179)) ([ccfeea9](https://github.com/trycua/cua/commit/ccfeea943b2501302181f83459afe3eb9aa4cde7))
* **cua-vmm:** resolve Podman bridge interfaces and preserve probe errors ([#10194](https://github.com/trycua/cua/issues/10194)) ([55c7baf](https://github.com/trycua/cua/commit/55c7baf331d87f823c50291e25ba8cfa8eaae876)), closes [#9643](https://github.com/trycua/cua/issues/9643)
* **host:** require --rename to change an existing host's display name ([#10188](https://github.com/trycua/cua/issues/10188)) ([11f3bff](https://github.com/trycua/cua/commit/11f3bff9b7021260c7997cbd0a5218ed308138a1)), closes [#4786](https://github.com/trycua/cua/issues/4786)
* **release:** ship cua-netgw.exe in Windows CLI and Spaces releases ([#10199](https://github.com/trycua/cua/issues/10199)) ([1728ebb](https://github.com/trycua/cua/commit/1728ebb5e6685de18766767e4d0ab2165e6949fb)), closes [#9182](https://github.com/trycua/cua/issues/9182)
* **teleport:** deliver all matched site items in one grant use ([#10177](https://github.com/trycua/cua/issues/10177)) ([1a83fdd](https://github.com/trycua/cua/commit/1a83fddc295473f2f871a56fdf171eaa9646c529)), closes [#5717](https://github.com/trycua/cua/issues/5717)

## [0.34.2](https://github.com/trycua/cua/compare/cua-sdk-v0.34.1...cua-sdk-v0.34.2) (2026-12-23)


### Bug Fixes

* **cua-sdk:** pin Node runtime Cargo dependencies with a lockfile ([#10169](https://github.com/trycua/cua/issues/10169)) ([af485b0](https://github.com/trycua/cua/commit/af485b05fdfbd552e6fab1711ef10b5ece315d86)), closes [#5941](https://github.com/trycua/cua/issues/5941)

## [0.34.1](https://github.com/trycua/cua/compare/cua-sdk-v0.34.0...cua-sdk-v0.34.1) (2026-12-22)


### Bug Fixes

* **cua-cli:** enable aws feature in SDK release CLI builds ([#10153](https://github.com/trycua/cua/issues/10153)) ([e2390c6](https://github.com/trycua/cua/commit/e2390c66e95a7ee465784851d3e4045942134f22)), closes [#7911](https://github.com/trycua/cua/issues/7911)

## [0.34.0](https://github.com/trycua/cua/compare/cua-sdk-v0.33.9...cua-sdk-v0.34.0) (2026-12-22)


### ⚠ BREAKING CHANGES

* **cua-driver:** event-driven BrowserState + raw CDP browser tool, remove legacy browser engine ([#9974](https://github.com/trycua/cua/issues/9974))

### Features

* **cua-driver:** event-driven BrowserState + raw CDP browser tool, remove legacy browser engine ([#9974](https://github.com/trycua/cua/issues/9974)) ([f1a0978](https://github.com/trycua/cua/commit/f1a09780fea94d093874b042f4d350a4b752a1d8))


### Bug Fixes

* **cua-host,cua-spaces:** confirm host restarts on configure/resume and align stopped-service UI ([#10144](https://github.com/trycua/cua/issues/10144)) ([ed2fc9f](https://github.com/trycua/cua/commit/ed2fc9f861fa7c8687b941859751e19e84380c72)), closes [#9842](https://github.com/trycua/cua/issues/9842)
* **cua:** allow checkpoint-fork labels and reconcile Lume checkpoint state and gateways ([#10131](https://github.com/trycua/cua/issues/10131)) ([293e387](https://github.com/trycua/cua/commit/293e38765feaeb6a6e31289124fce0396de8a962)), closes [#8258](https://github.com/trycua/cua/issues/8258)

## [0.33.9](https://github.com/trycua/cua/compare/cua-sdk-v0.33.8...cua-sdk-v0.33.9) (2026-12-22)


### Bug Fixes

* **cua-spacesd:** declare no frame reordering in the macOS H.264 SPS ([#10128](https://github.com/trycua/cua/issues/10128)) ([d4daf0c](https://github.com/trycua/cua/commit/d4daf0c8abc7c9ca33d7666fd35b908a1b8af703))
* **cua-vmm:** run macOS guest commands over the gateway's SSH forward ([#10127](https://github.com/trycua/cua/issues/10127)) ([0112373](https://github.com/trycua/cua/commit/011237321e3939d2358e38372faeb19516f5b78d))
* **cua-vmm:** treat CUA_MESH as host infrastructure on non-Linux VM guests ([#10126](https://github.com/trycua/cua/issues/10126)) ([b23104c](https://github.com/trycua/cua/commit/b23104ccf6332d50903eeb05ec14961b8ba53f13)), closes [#8805](https://github.com/trycua/cua/issues/8805)
* **cua:** preserve Windows guest OS for catalog refs and report full timeout budget ([#10116](https://github.com/trycua/cua/issues/10116)) ([cc7cf81](https://github.com/trycua/cua/commit/cc7cf8140a6ec62b1d72c015ae420189ba2790c6)), closes [#8395](https://github.com/trycua/cua/issues/8395)

## [0.33.8](https://github.com/trycua/cua/compare/cua-sdk-v0.33.7...cua-sdk-v0.33.8) (2026-12-22)


### Bug Fixes

* **cua-cli:** bundle and sign cua-netgw in SDK release archives ([#10114](https://github.com/trycua/cua/issues/10114)) ([247e42e](https://github.com/trycua/cua/commit/247e42e68637dffca6ca75ac35857aea9292d87c)), closes [#7904](https://github.com/trycua/cua/issues/7904)

## [0.33.7](https://github.com/trycua/cua/compare/cua-sdk-v0.33.6...cua-sdk-v0.33.7) (2026-12-22)


### Bug Fixes

* **cua-vmm:** support split-/usr engines in the privileged helper ([#10103](https://github.com/trycua/cua/issues/10103)) ([a9e25c9](https://github.com/trycua/cua/commit/a9e25c9eb03928efb8723e8ebb8c4ced940ddeae)), closes [#8713](https://github.com/trycua/cua/issues/8713)

## [0.33.6](https://github.com/trycua/cua/compare/cua-sdk-v0.33.5...cua-sdk-v0.33.6) (2026-12-22)


### Bug Fixes

* **cua-cluster:** honor cancels while recording job acceptance ([#10078](https://github.com/trycua/cua/issues/10078)) ([47e018b](https://github.com/trycua/cua/commit/47e018b0e031e14f5a50e5c96aa44f0552871b7a))
* **cua-spacesd:** restore repeated viewer clipboard pastes ([#10083](https://github.com/trycua/cua/issues/10083)) ([adecd24](https://github.com/trycua/cua/commit/adecd24fbb904ebf0426f3504e30840630d57680))

## [0.33.5](https://github.com/trycua/cua/compare/cua-sdk-v0.33.4...cua-sdk-v0.33.5) (2026-12-22)


### Bug Fixes

* **cluster:** let a sleeping NVIDIA GPU sleep through status reports ([#9940](https://github.com/trycua/cua/issues/9940)) ([da1fcf6](https://github.com/trycua/cua/commit/da1fcf607d734f08d49dfe9b54d71ead3966db0d)), closes [#9925](https://github.com/trycua/cua/issues/9925)

## [0.33.4](https://github.com/trycua/cua/compare/cua-sdk-v0.33.3...cua-sdk-v0.33.4) (2026-12-22)


### Bug Fixes

* **deps:** clear npm/pnpm Medium Dependabot alerts ([#10009](https://github.com/trycua/cua/issues/10009)) ([6b0b9b7](https://github.com/trycua/cua/commit/6b0b9b7de168379b3b95150e529f35c3ab7534d0)), closes [#9781](https://github.com/trycua/cua/issues/9781)

## [0.33.3](https://github.com/trycua/cua/compare/cua-sdk-v0.33.2...cua-sdk-v0.33.3) (2026-12-22)


### Bug Fixes

* **cua-host:** guard unix mode assertions in host unit test for Windows ([#10003](https://github.com/trycua/cua/issues/10003)) ([ab545e4](https://github.com/trycua/cua/commit/ab545e446afd923f2c56ad902bacadb2a3cff0cf))
* **teleport:** read cookies from Chrome profiles in a custom folder on macOS ([#9825](https://github.com/trycua/cua/issues/9825)) ([1ccf4cf](https://github.com/trycua/cua/commit/1ccf4cfc9a54ce6f09dc531047d6a0df92cca6fd))

## [0.33.2](https://github.com/trycua/cua/compare/cua-sdk-v0.33.1...cua-sdk-v0.33.2) (2026-12-22)


### Bug Fixes

* **cua-host:** confirm Windows service restarts with verified-PID exit wait and rollback ([#9993](https://github.com/trycua/cua/issues/9993)) ([2c41069](https://github.com/trycua/cua/commit/2c410692fd7d2a09386de85d80a9337214782429))

## [0.33.1](https://github.com/trycua/cua/compare/cua-sdk-v0.33.0...cua-sdk-v0.33.1) (2026-12-21)


### Bug Fixes

* **cua:** retire cua-agent package and remove workspace dependencies ([#9806](https://github.com/trycua/cua/issues/9806)) ([8efbf70](https://github.com/trycua/cua/commit/8efbf7065cc2f3a302331cc053cd9aebbef1e4c7))

## [0.33.0](https://github.com/trycua/cua/compare/cua-sdk-v0.32.0...cua-sdk-v0.33.0) (2026-12-21)


### ⚠ BREAKING CHANGES

* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903))

### Features

* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903)) ([cac33bb](https://github.com/trycua/cua/commit/cac33bb5539dcc09d25b077e517ff92372b89ab2))

## [0.32.0](https://github.com/trycua/cua/compare/cua-sdk-v0.31.28...cua-sdk-v0.32.0) (2026-12-20)


### Features

* **spaces:** prepare installers for cua-spaces CLI and cua-spaces-app GUI ([#9831](https://github.com/trycua/cua/issues/9831)) ([618b5ee](https://github.com/trycua/cua/commit/618b5ee7e4fbf28a22a90fc645048a247b545dc8))

## [0.31.28](https://github.com/trycua/cua/compare/cua-sdk-v0.31.27...cua-sdk-v0.31.28) (2026-12-19)


### Bug Fixes

* **deps:** remediate open High/Critical Dependabot alerts (litellm, dhcp) and clear Medium Python lockfile alerts [CUA-5212] ([#9759](https://github.com/trycua/cua/issues/9759)) ([cbc91d3](https://github.com/trycua/cua/commit/cbc91d3ab2a93b615a37df27f266eb955e5ba1df))

## [0.31.27](https://github.com/trycua/cua/compare/cua-sdk-v0.31.26...cua-sdk-v0.31.27) (2026-12-14)


### Bug Fixes

* **cua:** keep a stopped Space's network, and start a Space whose network was removed ([#9622](https://github.com/trycua/cua/issues/9622)) ([2f82b8f](https://github.com/trycua/cua/commit/2f82b8f2ff58fed019c5afc3db9de4006f0f5797)), closes [#9621](https://github.com/trycua/cua/issues/9621)

## [0.31.26](https://github.com/trycua/cua/compare/cua-sdk-v0.31.25...cua-sdk-v0.31.26) (2026-12-13)


### Bug Fixes

* **cua:** make the supercomputer skill description valid YAML ([#9576](https://github.com/trycua/cua/issues/9576)) ([b152f07](https://github.com/trycua/cua/commit/b152f071518ac5e58d0d11cac0c5b3b6ddad8811))

## [0.31.25](https://github.com/trycua/cua/compare/cua-sdk-v0.31.24...cua-sdk-v0.31.25) (2026-12-13)


### Bug Fixes

* **cua-volume:** report head counts when the batch replication test times out ([#9540](https://github.com/trycua/cua/issues/9540)) ([a9238b8](https://github.com/trycua/cua/commit/a9238b84ca42e86c2f5416d0655562b545931bf3))

## [0.31.24](https://github.com/trycua/cua/compare/cua-sdk-v0.31.23...cua-sdk-v0.31.24) (2026-12-12)


### Bug Fixes

* **cua:** collect warm-pool images across the macOS runtime switch ([#9486](https://github.com/trycua/cua/issues/9486)) ([f7d4f93](https://github.com/trycua/cua/commit/f7d4f93fd538332cfe9e1f3e362adcf0ab4f0dd5))

## [0.31.23](https://github.com/trycua/cua/compare/cua-sdk-v0.31.22...cua-sdk-v0.31.23) (2026-12-12)


### Bug Fixes

* **cua-cli:** load the relay session for embedded doctor --machine ([#9458](https://github.com/trycua/cua/issues/9458)) ([b7a62f6](https://github.com/trycua/cua/commit/b7a62f6fd4576244b469f26962a12593ca3356b7))

## [0.31.22](https://github.com/trycua/cua/compare/cua-sdk-v0.31.21...cua-sdk-v0.31.22) (2026-12-10)


### Bug Fixes

* **cua-daemon:** wait for the Space's relay row to come online in relay_spaces test ([#9406](https://github.com/trycua/cua/issues/9406)) ([2cbfd89](https://github.com/trycua/cua/commit/2cbfd8935b1456d7d76f20d5edbb77c97e39ee66)), closes [#8039](https://github.com/trycua/cua/issues/8039)

## [0.31.21](https://github.com/trycua/cua/compare/cua-sdk-v0.31.20...cua-sdk-v0.31.21) (2026-12-10)


### Bug Fixes

* **cua:** install the daemon's SIGTERM handler before it publishes daemon.json ([#9396](https://github.com/trycua/cua/issues/9396)) ([1f2d89e](https://github.com/trycua/cua/commit/1f2d89e7774a7bbeec393753203529ecaf4bcfc4))

## [0.31.20](https://github.com/trycua/cua/compare/cua-sdk-v0.31.19...cua-sdk-v0.31.20) (2026-12-10)


### Bug Fixes

* **cua-daemon:** find a runtime provider installed in the same clock tick as the last scan ([#9395](https://github.com/trycua/cua/issues/9395)) ([acd3a21](https://github.com/trycua/cua/commit/acd3a21c5f9fbae8faa8d363f0f90dc5ebe07ad7)), closes [#8025](https://github.com/trycua/cua/issues/8025)

## [0.31.19](https://github.com/trycua/cua/compare/cua-sdk-v0.31.18...cua-sdk-v0.31.19) (2026-12-09)


### Bug Fixes

* **cua-auth:** fall back to Windows DPAPI when Credential Manager refuses writes ([#9312](https://github.com/trycua/cua/issues/9312)) ([651eb0a](https://github.com/trycua/cua/commit/651eb0adfe3591d39092d8d32ace8aac2dfe90a3))

## [0.31.18](https://github.com/trycua/cua/compare/cua-sdk-v0.31.17...cua-sdk-v0.31.18) (2026-12-08)


### Bug Fixes

* **cua:** start Windows status helpers without a console window ([#9258](https://github.com/trycua/cua/issues/9258)) ([cb9173e](https://github.com/trycua/cua/commit/cb9173efb4c2bf6e8131df46e69e27be967384fd))

## [0.31.17](https://github.com/trycua/cua/compare/cua-sdk-v0.31.16...cua-sdk-v0.31.17) (2026-12-08)


### Bug Fixes

* **cua-mesh:** a dropped mesh forward's port is closed before forget returns ([#9257](https://github.com/trycua/cua/issues/9257)) ([65e6ee7](https://github.com/trycua/cua/commit/65e6ee76cc9fc1609113b09987468b1c119c2ed9))

## [0.31.16](https://github.com/trycua/cua/compare/cua-sdk-v0.31.15...cua-sdk-v0.31.16) (2026-12-05)


### Performance Improvements

* **cua-vmm:** ask the engine host what nftables supports once, not on every create ([#9216](https://github.com/trycua/cua/issues/9216)) ([3f3a48a](https://github.com/trycua/cua/commit/3f3a48aa6c7252713f456f7c69c16786ed3bf434))

## [0.31.15](https://github.com/trycua/cua/compare/cua-sdk-v0.31.14...cua-sdk-v0.31.15) (2026-12-05)


### Bug Fixes

* **cua-vmm:** a fork of a memory checkpoint keeps the source's mounts ([#9202](https://github.com/trycua/cua/issues/9202)) ([faddc0f](https://github.com/trycua/cua/commit/faddc0f018c69153da0f01eb3f339f2d3f70fd0d))

## [0.31.14](https://github.com/trycua/cua/compare/cua-sdk-v0.31.13...cua-sdk-v0.31.14) (2026-12-04)


### Bug Fixes

* **spaces:** keep a container Space's files across stop and start, with files: keep | discard ([#9195](https://github.com/trycua/cua/issues/9195)) ([8d05201](https://github.com/trycua/cua/commit/8d052010372eedbc860172c87f88fbd0e81ed13e))

## [0.31.13](https://github.com/trycua/cua/compare/cua-sdk-v0.31.12...cua-sdk-v0.31.13) (2026-12-03)


### Bug Fixes

* **cua-cli:** read a Space's console log from the engine it runs on ([#9160](https://github.com/trycua/cua/issues/9160)) ([cf2a865](https://github.com/trycua/cua/commit/cf2a865102f89b26aef0674fea1065edbf4b8a91)), closes [#8554](https://github.com/trycua/cua/issues/8554)
* **cua-daemon:** keep a stored Space's sharing and durable name in ListSpaces and GetSpace ([#9156](https://github.com/trycua/cua/issues/9156)) ([a90b656](https://github.com/trycua/cua/commit/a90b65685d5fa200336cc1334374ebe1060f718d)), closes [#8689](https://github.com/trycua/cua/issues/8689)
* **cua-spaces-cluster:** do not dial idle draining direct hosts before the first discovery ([#9158](https://github.com/trycua/cua/issues/9158)) ([ef1df82](https://github.com/trycua/cua/commit/ef1df827417965e6b19930898eb71ba7730f9afa)), closes [#8811](https://github.com/trycua/cua/issues/8811)
* **cua-spaces:** register a relay /m/&lt;id&gt; URL as its own Space ([#9157](https://github.com/trycua/cua/issues/9157)) ([cf2eaa9](https://github.com/trycua/cua/commit/cf2eaa92d6820a087efed0135af007a92ddb791b)), closes [#8688](https://github.com/trycua/cua/issues/8688)
* **cua-vmm:** let the localhost preset reach a host alias inside another tree's subnet ([#9159](https://github.com/trycua/cua/issues/9159)) ([1bef6dc](https://github.com/trycua/cua/commit/1bef6dc9548e9320a938b2a7ca9d4d221b87ede3)), closes [#8551](https://github.com/trycua/cua/issues/8551)

## [0.31.12](https://github.com/trycua/cua/compare/cua-sdk-v0.31.11...cua-sdk-v0.31.12) (2026-12-02)


### Bug Fixes

* **deps:** patch node-tar and ws CVEs ([#9094](https://github.com/trycua/cua/issues/9094)) ([6dbad6a](https://github.com/trycua/cua/commit/6dbad6affa498d9408eceb1a33bb56f99742a7b2))

## [0.31.11](https://github.com/trycua/cua/compare/cua-sdk-v0.31.10...cua-sdk-v0.31.11) (2026-12-01)


### Bug Fixes

* **deps:** bump cross-spawn to 7.1.2 (CVE-2026-137199) ([#8997](https://github.com/trycua/cua/issues/8997)) ([f3d8a3f](https://github.com/trycua/cua/commit/f3d8a3fbb89d0475ae24bdfa70ce6a9bb70155bb))

## [0.31.10](https://github.com/trycua/cua/compare/cua-sdk-v0.31.9...cua-sdk-v0.31.10) (2026-12-01)


### Bug Fixes

* **cua-sdk:** route Spaces media WebSockets through the HTTP proxy ([#8981](https://github.com/trycua/cua/issues/8981)) ([7585f27](https://github.com/trycua/cua/commit/7585f27c84447d683fd3c491693f85fcee185820))

## [0.31.9](https://github.com/trycua/cua/compare/cua-sdk-v0.31.8...cua-sdk-v0.31.9) (2026-12-01)


### Bug Fixes

* **spaces:** release keys the viewer holds on a Space when it loses focus ([#8954](https://github.com/trycua/cua/issues/8954)) ([5fe8e7e](https://github.com/trycua/cua/commit/5fe8e7e631021a3c17dbe225c0ee0ce028256173))

## [0.31.8](https://github.com/trycua/cua/compare/cua-sdk-v0.31.7...cua-sdk-v0.31.8) (2026-12-01)


### Bug Fixes

* **cua-driver:** keep window ids above 2^53 exact over MCP ([#8942](https://github.com/trycua/cua/issues/8942)) ([5b66639](https://github.com/trycua/cua/commit/5b66639230c5d7680707ec24b8515ed272aeb12d))

## [0.31.7](https://github.com/trycua/cua/compare/cua-sdk-v0.31.6...cua-sdk-v0.31.7) (2026-11-29)


### Bug Fixes

* **host:** roll back a first host setup that fails after registering ([#8879](https://github.com/trycua/cua/issues/8879)) ([e6c9f3c](https://github.com/trycua/cua/commit/e6c9f3cee5ae8eaff74909def7b0bad8c1cdc46d))

## [0.31.6](https://github.com/trycua/cua/compare/cua-sdk-v0.31.5...cua-sdk-v0.31.6) (2026-11-29)


### Bug Fixes

* **host:** fail fast when host setup needs a TTY, and never prompt sign-in with --pair ([#8870](https://github.com/trycua/cua/issues/8870)) ([1ed3cd8](https://github.com/trycua/cua/commit/1ed3cd837e8bec3b46eab87d33df6cd68518b8b6))

## [0.31.5](https://github.com/trycua/cua/compare/cua-sdk-v0.31.4...cua-sdk-v0.31.5) (2026-11-27)


### Bug Fixes

* **cua-agent-setup,cua-volume:** finish the Windows CI lane (CUA-4556) ([#8789](https://github.com/trycua/cua/issues/8789)) ([259a950](https://github.com/trycua/cua/commit/259a950c267f67f37022539d8c2283def0bd307d))

## [0.31.4](https://github.com/trycua/cua/compare/cua-sdk-v0.31.3...cua-sdk-v0.31.4) (2026-11-27)


### Bug Fixes

* **ci:** clear the Windows test failures and show every failure in one run ([#8780](https://github.com/trycua/cua/issues/8780)) ([9aaed68](https://github.com/trycua/cua/commit/9aaed68f618d01ed7ab0080362adeef34e15cea5))

## [0.31.3](https://github.com/trycua/cua/compare/cua-sdk-v0.31.2...cua-sdk-v0.31.3) (2026-11-27)


### Bug Fixes

* **cua-volume:** a write waits for a holder whose link is briefly down ([#8777](https://github.com/trycua/cua/issues/8777)) ([ebc4848](https://github.com/trycua/cua/commit/ebc48482f12e27a395dcc87491ef39df60cb69c8))

## [0.31.2](https://github.com/trycua/cua/compare/cua-sdk-v0.31.1...cua-sdk-v0.31.2) (2026-11-27)


### Bug Fixes

* **ci:** make the cua SDK workflow finish and pass on main ([#8765](https://github.com/trycua/cua/issues/8765)) ([16dc4e3](https://github.com/trycua/cua/commit/16dc4e377940baf38ce6ee5606478103eba8c5fd))

## [0.31.1](https://github.com/trycua/cua/compare/cua-sdk-v0.31.0...cua-sdk-v0.31.1) (2026-11-25)


### Performance Improvements

* **cua-sdk:** link the cua SDK release binaries with fat LTO to slow PyPI project growth ([#8715](https://github.com/trycua/cua/issues/8715)) ([53a43ed](https://github.com/trycua/cua/commit/53a43edb4e3b0b194d1f139e7ef942009eea935b))

## [0.31.0](https://github.com/trycua/cua/compare/cua-sdk-v0.30.1...cua-sdk-v0.31.0) (2026-11-21)


### Features

* **cua-vmm:** Linux runtime in a Hyper-V VM on Windows without WSL 2 ([#8417](https://github.com/trycua/cua/issues/8417)) ([e1209b5](https://github.com/trycua/cua/commit/e1209b5ac48ac6ed9890871965b49150544e9b88))

## [0.30.1](https://github.com/trycua/cua/compare/cua-sdk-v0.30.0...cua-sdk-v0.30.1) (2026-11-21)


### Bug Fixes

* **cua-vmm:** pin runtime-gvisor 0.1.0-rc2 (the amd64 disk boots on Hyper-V) ([#8414](https://github.com/trycua/cua/issues/8414)) ([37123d2](https://github.com/trycua/cua/commit/37123d250f351fb03ea03c6adfb53ec7492f0237))

## [0.30.0](https://github.com/trycua/cua/compare/cua-sdk-v0.29.4...cua-sdk-v0.30.0) (2026-11-20)


### Features

* **spaces:** send Super from the right ⌘ to Linux and Windows Spaces ([#8236](https://github.com/trycua/cua/issues/8236)) ([711bb76](https://github.com/trycua/cua/commit/711bb769f2a6162e723257b878d76a218877ebd2))

## [0.29.4](https://github.com/trycua/cua/compare/cua-sdk-v0.29.3...cua-sdk-v0.29.4) (2026-11-20)


### Bug Fixes

* **cua-host:** set the Windows host up over SSH, and say when nothing will start it after a restart ([#8274](https://github.com/trycua/cua/issues/8274)) ([3770bdb](https://github.com/trycua/cua/commit/3770bdb67a2638b3b6f0b64c112e7f51ccb77312))

## [0.29.3](https://github.com/trycua/cua/compare/cua-sdk-v0.29.2...cua-sdk-v0.29.3) (2026-11-20)


### Bug Fixes

* **deps:** python security bumps (Twisted, pypdf, filelock, virtualenv, litellm, transformers, pyasn1, GitPython, fsspec, joserfc, black, langgraph-sdk) ([#8312](https://github.com/trycua/cua/issues/8312)) ([ee59258](https://github.com/trycua/cua/commit/ee592588b4a6ff6fc8ea929a4354dcb62c64076f))

## [0.29.2](https://github.com/trycua/cua/compare/cua-sdk-v0.29.1...cua-sdk-v0.29.2) (2026-11-20)


### Bug Fixes

* **deps:** js security bumps (52 Dependabot alerts) ([#8313](https://github.com/trycua/cua/issues/8313)) ([38d718e](https://github.com/trycua/cua/commit/38d718e66565ec7a4490ff9dd63caee39ff157a2))

## [0.29.1](https://github.com/trycua/cua/compare/cua-sdk-v0.29.0...cua-sdk-v0.29.1) (2026-11-20)


### Bug Fixes

* **deps:** bump aiohttp to 3.14.5 (44 Dependabot alerts) ([#8309](https://github.com/trycua/cua/issues/8309)) ([006c897](https://github.com/trycua/cua/commit/006c897412aef0820e43a67beab8fe262a4a9886))

## [0.29.0](https://github.com/trycua/cua/compare/cua-sdk-v0.28.6...cua-sdk-v0.29.0) (2026-11-20)


### Features

* **spaces:** stream direct Spaces over the advertised QUIC media endpoint ([#8083](https://github.com/trycua/cua/issues/8083)) ([ecde561](https://github.com/trycua/cua/commit/ecde5618f7d20cff7fb66a6c2ce0dba16a473c55))

## [0.28.6](https://github.com/trycua/cua/compare/cua-sdk-v0.28.5...cua-sdk-v0.28.6) (2026-11-19)


### Bug Fixes

* **cua-vmm:** wait for a starting container engine, name and retry its failed pings ([#8241](https://github.com/trycua/cua/issues/8241)) ([fd4e019](https://github.com/trycua/cua/commit/fd4e01991b42350dc8cf0e807c9f211ada44e0bd))

## [0.28.5](https://github.com/trycua/cua/compare/cua-sdk-v0.28.4...cua-sdk-v0.28.5) (2026-11-19)


### Bug Fixes

* **spaces:** deliver agent messages once ([#8218](https://github.com/trycua/cua/issues/8218)) ([a88ded9](https://github.com/trycua/cua/commit/a88ded951c5e66285bc788b75fddc1c1cdff5eb0))

## [0.28.4](https://github.com/trycua/cua/compare/cua-sdk-v0.28.3...cua-sdk-v0.28.4) (2026-11-19)


### Bug Fixes

* **spaces:** send the Mac clipboard on paste in the native viewer ([#8145](https://github.com/trycua/cua/issues/8145)) ([54312cf](https://github.com/trycua/cua/commit/54312cfce862d13a57f0c28851bd399e261c8e70))

## [0.28.3](https://github.com/trycua/cua/compare/cua-sdk-v0.28.2...cua-sdk-v0.28.3) (2026-11-18)


### Bug Fixes

* **cua-spacesd:** probe hardware encoders off the GetCapabilities path ([#8161](https://github.com/trycua/cua/issues/8161)) ([9346cab](https://github.com/trycua/cua/commit/9346cabc2e0614a2ec9d9b629ab0db39b44db4bb))

## [0.28.2](https://github.com/trycua/cua/compare/cua-sdk-v0.28.1...cua-sdk-v0.28.2) (2026-11-17)


### Bug Fixes

* **packaging:** ship LICENSE files in Python distributions ([#8056](https://github.com/trycua/cua/issues/8056)) ([be4ba4b](https://github.com/trycua/cua/commit/be4ba4ba8250e127aebc053b6450eb57710f40d5))

## [0.28.1](https://github.com/trycua/cua/compare/cua-sdk-v0.28.0...cua-sdk-v0.28.1) (2026-11-17)


### Bug Fixes

* **spaces:** keep a deleted prepared agent home removed ([#7979](https://github.com/trycua/cua/issues/7979)) ([59debb5](https://github.com/trycua/cua/commit/59debb541b94da819fb94869a3cabdec2f7f08b7))

## [0.28.0](https://github.com/trycua/cua/compare/cua-sdk-v0.27.7...cua-sdk-v0.28.0) (2026-11-16)


### Features

* **spaces:** delete one or all notifications, and prune old read ones ([#7396](https://github.com/trycua/cua/issues/7396)) ([5fe2ca9](https://github.com/trycua/cua/commit/5fe2ca9a4715469a467c65e04ce7ca0a7b44a64d))


### Bug Fixes

* **agents:** install Hermes dependencies in macOS spaces ([#7978](https://github.com/trycua/cua/issues/7978)) ([a090ad5](https://github.com/trycua/cua/commit/a090ad5f5e7f3333b0c5649ff96ea1e34c607ac5))
* **cua-cli:** say containers accept --network none under the Secure default ([#7990](https://github.com/trycua/cua/issues/7990)) ([3a0b44f](https://github.com/trycua/cua/commit/3a0b44fc40504ed146ff98dc06ced0d767d936b0))
* **cua-sdk:** check image-pull free space on the engine's data root ([#7989](https://github.com/trycua/cua/issues/7989)) ([0efaeeb](https://github.com/trycua/cua/commit/0efaeeb15e4e0324c417c45ed9a31f0d9b802414))
* **cua-sdk:** keep HTTP MCP reply waits cancellable ([#7980](https://github.com/trycua/cua/issues/7980)) ([d735f38](https://github.com/trycua/cua/commit/d735f383d43a2abecc100c08be23c4540f4cba95))
* **cua-spaces:** compile with reduced feature sets ([#4846](https://github.com/trycua/cua/issues/4846)) ([c871171](https://github.com/trycua/cua/commit/c8711718ebc2f4aad364caf3daed74631deab5fa))

## [0.27.7](https://github.com/trycua/cua/compare/cua-sdk-v0.27.6...cua-sdk-v0.27.7) (2026-11-15)


### Bug Fixes

* **cua-cli:** two fixes re-landed from [#6199](https://github.com/trycua/cua/issues/6199) and [#6230](https://github.com/trycua/cua/issues/6230) ([#7864](https://github.com/trycua/cua/issues/7864)) ([a49f60a](https://github.com/trycua/cua/commit/a49f60ae8a106735e2568f9f54594e830c2af816))
* **cua-daemon:** name a digest-pinned Lume image's digest once and check what Lume pulled ([#7868](https://github.com/trycua/cua/issues/7868)) ([b729604](https://github.com/trycua/cua/commit/b729604b0fab2a926ea47603784e78938e8c7702))
* **spaces:** pass saved custom endpoints to persistent agents ([#7417](https://github.com/trycua/cua/issues/7417)) ([7b3a88d](https://github.com/trycua/cua/commit/7b3a88d6752a039cd077510ce02cd98591c8e23b))

## [0.27.6](https://github.com/trycua/cua/compare/cua-sdk-v0.27.5...cua-sdk-v0.27.6) (2026-11-15)


### Bug Fixes

* **teleport:** copy browser databases data-only (macOS 27 EPERM) ([#4844](https://github.com/trycua/cua/issues/4844)) ([b1632d3](https://github.com/trycua/cua/commit/b1632d30af832a7572288007bca63a34842f4da7))

## [0.27.5](https://github.com/trycua/cua/compare/cua-sdk-v0.27.4...cua-sdk-v0.27.5) (2026-11-14)


### Bug Fixes

* **cua-agent-setup:** bundle the cua-driver skill from its release source ([#7774](https://github.com/trycua/cua/issues/7774)) ([6fc85a5](https://github.com/trycua/cua/commit/6fc85a57b4052f22261a5d62e494fef14798e60d))

## [0.27.4](https://github.com/trycua/cua/compare/cua-sdk-v0.27.3...cua-sdk-v0.27.4) (2026-11-13)


### Bug Fixes

* **deps:** upgrade pillow to 13.0.0 and soupsieve to 4.1 (CVE-2026-128066, CVE-2026-128067, CVE-2026-126190) ([#7598](https://github.com/trycua/cua/issues/7598)) ([4d14f88](https://github.com/trycua/cua/commit/4d14f88d9482528ea0e9bdf2c7020d002bcd488d))

## [0.27.3](https://github.com/trycua/cua/compare/cua-sdk-v0.27.2...cua-sdk-v0.27.3) (2026-11-13)


### Bug Fixes

* **host:** name and, where possible, fix what a headless Linux computer needs for Spaces ([#7310](https://github.com/trycua/cua/issues/7310)) ([#7399](https://github.com/trycua/cua/issues/7399)) ([9653f85](https://github.com/trycua/cua/commit/9653f85f38b76f7293c833673775d5c8b00b033d))

## [0.27.2](https://github.com/trycua/cua/compare/cua-sdk-v0.27.1...cua-sdk-v0.27.2) (2026-11-13)


### Bug Fixes

* **cua-driver:** do not strip proc-macro dylibs in release builds ([#7540](https://github.com/trycua/cua/issues/7540)) ([8837363](https://github.com/trycua/cua/commit/8837363d65a36292c7692b5c9c37e77d44e9326d))

## [0.27.1](https://github.com/trycua/cua/compare/cua-sdk-v0.27.0...cua-sdk-v0.27.1) (2026-11-12)


### Bug Fixes

* **cua-spaces:** build the github_auth tests on Windows ([#7515](https://github.com/trycua/cua/issues/7515)) ([2319d45](https://github.com/trycua/cua/commit/2319d4561feb3086a8dc66edeb9cbd5eb509c5a5))

## [0.27.0](https://github.com/trycua/cua/compare/cua-sdk-v0.26.0...cua-sdk-v0.27.0) (2026-11-12)


### ⚠ BREAKING CHANGES

* **cua-driver:** the `page` tool no longer accepts `execute_javascript`, `click_element`, `insert_text`, `type_keystrokes` or `enable_javascript_apple_events`; use the typed `browser_*` tools.

### Features

* **cua-driver:** deprecate replay_trajectory, install_ffmpeg, get_accessibility_tree ([#7483](https://github.com/trycua/cua/issues/7483)) ([b13430e](https://github.com/trycua/cua/commit/b13430e04a8a71cf933266a047c9e88e9573d3b9))

## [0.26.0](https://github.com/trycua/cua/compare/cua-sdk-v0.25.2...cua-sdk-v0.26.0) (2026-11-12)


### Features

* **cua-sdk:** ship cua-cli on PyPI as a thin wheel that fetches the signed CLI ([#7474](https://github.com/trycua/cua/issues/7474)) ([b890fca](https://github.com/trycua/cua/commit/b890fcada5e762fa5bd2820548ae1fffa63f452c))


### Bug Fixes

* **cua-driver:** deprecate Computer History, removal after 26 Nov 2026 ([#7478](https://github.com/trycua/cua/issues/7478)) ([0b6922b](https://github.com/trycua/cua/commit/0b6922bad2363be5215c9e527307c2ff6657b3be))
* **cua-driver:** render macOS cursors on every display and remove all action marks ([#7458](https://github.com/trycua/cua/issues/7458)) ([8fb8d67](https://github.com/trycua/cua/commit/8fb8d67e3bdecd3b030298c945929efe4f02cb77))

## [0.25.2](https://github.com/trycua/cua/compare/cua-sdk-v0.25.1...cua-sdk-v0.25.2) (2026-11-12)


### Bug Fixes

* **vmm:** gate container-only code so cua-vmm builds with any backend feature set ([#7433](https://github.com/trycua/cua/issues/7433)) ([6637de4](https://github.com/trycua/cua/commit/6637de44fb669fea965ee0197ced5ac6a95cf11e))
* **vmm:** skip resolv.conf removal for containers without one ([#7429](https://github.com/trycua/cua/issues/7429)) ([4a5f90b](https://github.com/trycua/cua/commit/4a5f90baf4478943f08c8b38724c7ee8b06d7667))

## [0.25.1](https://github.com/trycua/cua/compare/cua-sdk-v0.25.0...cua-sdk-v0.25.1) (2026-11-12)


### Bug Fixes

* **spaces:** forward create_space CPU and memory limits ([#7428](https://github.com/trycua/cua/issues/7428)) ([f2201ac](https://github.com/trycua/cua/commit/f2201ac55ce19fb513c4b53569d04d2016bce4b8))

## [0.25.0](https://github.com/trycua/cua/compare/cua-sdk-v0.24.2...cua-sdk-v0.25.0) (2026-11-12)


### Features

* **spaces:** setup shows each agent connection step live, connects Cua Driver and sets up This Mac (CUA-4067) ([#7389](https://github.com/trycua/cua/issues/7389)) ([d2c5abb](https://github.com/trycua/cua/commit/d2c5abbb3b4b4cbece4079ad59da74e99dc7b473))


### Bug Fixes

* **cua-vmm:** run the engine helper's chroot from PATH and build sandbox overlays on 24.04 ([#7409](https://github.com/trycua/cua/issues/7409)) ([10cd739](https://github.com/trycua/cua/commit/10cd739d46db34a0373245531c8219babf606c1f))

## [0.24.2](https://github.com/trycua/cua/compare/cua-sdk-v0.24.1...cua-sdk-v0.24.2) (2026-11-11)


### Bug Fixes

* **cua-vmm:** boot cold when a guest cannot take a restored identity; one readiness budget per start ([#7354](https://github.com/trycua/cua/issues/7354)) ([82412af](https://github.com/trycua/cua/commit/82412afdca85c7fca0ca3c63d1be3f080fb0e9c2))

## [0.24.1](https://github.com/trycua/cua/compare/cua-sdk-v0.24.0...cua-sdk-v0.24.1) (2026-11-11)


### Bug Fixes

* **runtime:** setup runsc no longer says already available on a runc-only Docker ([#7314](https://github.com/trycua/cua/issues/7314)) ([bc640ca](https://github.com/trycua/cua/commit/bc640ca8186aed9999f98596decf4b5a9cd9a607))

## [0.24.0](https://github.com/trycua/cua/compare/cua-sdk-v0.23.0...cua-sdk-v0.24.0) (2026-11-11)


### Features

* **spaces:** closing the window keeps Cua Spaces running, Quit stops the background service ([#7136](https://github.com/trycua/cua/issues/7136)) ([4af5875](https://github.com/trycua/cua/commit/4af587598509724ca1c716cbda5092d13794b8ea))

## [0.23.0](https://github.com/trycua/cua/compare/cua-sdk-v0.22.0...cua-sdk-v0.23.0) (2026-11-10)


### Features

* **spaces:** Home shows your computers as one supercomputer (CUA-3976) ([#7166](https://github.com/trycua/cua/issues/7166)) ([49f716e](https://github.com/trycua/cua/commit/49f716e9c7e224db0f1bafbb2957be385f308e01))


### Performance Improvements

* **cua-sdk:** build libcua_sdk in its own crate so cua-sdk is rlib-only (CUA-3971) ([#7250](https://github.com/trycua/cua/issues/7250)) ([73b54ae](https://github.com/trycua/cua/commit/73b54aeb62c5c5a253be761d30f4026dea2f1fd5))

## [0.22.0](https://github.com/trycua/cua/compare/cua-sdk-v0.21.0...cua-sdk-v0.22.0) (2026-11-10)


### Features

* **spaces:** Agents tab starts agents from the Home box, one entry per Space, easy to clear ([#7275](https://github.com/trycua/cua/issues/7275)) ([5a0b65f](https://github.com/trycua/cua/commit/5a0b65f7d6af5a1c09e7f3aced03d809cbd4d521))
* **spaces:** show a child Space's window in the parent's Stream section and stream it directly from the child ([#6819](https://github.com/trycua/cua/issues/6819)) ([5f09d89](https://github.com/trycua/cua/commit/5f09d890ad10a68c02de0cfd4e3fe24096537059))


### Bug Fixes

* **cua-spaces:** read spaces.json once per connect ([#7235](https://github.com/trycua/cua/issues/7235)) ([1344c86](https://github.com/trycua/cua/commit/1344c86d1cf892002c454b5c73139b9bca62f47a))
* **spaces:** a computer's row opens its shared desktop's Space page ([#7263](https://github.com/trycua/cua/issues/7263)) ([7b8d889](https://github.com/trycua/cua/commit/7b8d889130252a72972319d4f6791b59aeb442cb))
* **spaces:** first agent on This Mac after Set up no longer fails to reach it ([#7161](https://github.com/trycua/cua/issues/7161)) ([4611678](https://github.com/trycua/cua/commit/46116784b637483e750f624ef0ef6fb74c745bde))
* **spaces:** the relay row follows the Provide Spaces setting, and a Space on the account is listed once ([#7132](https://github.com/trycua/cua/issues/7132)) ([75fff6c](https://github.com/trycua/cua/commit/75fff6c8cc827d1dd85b81a07cc849778d1f2dee))
* **volume:** a stalled sync never hangs an agent start or the mount (CUA-4002) ([#7237](https://github.com/trycua/cua/issues/7237)) ([7f4a358](https://github.com/trycua/cua/commit/7f4a35873a00a101563394f54f8497d1288a3c8b))


### Performance Improvements

* **cua-ci:** build cua-ci beside cua-sdk, not after it (CUA-3971) ([#7240](https://github.com/trycua/cua/issues/7240)) ([1d23545](https://github.com/trycua/cua/commit/1d23545a03689800046f5fd7ecf78c3d128dec61))
* **cua-cli:** build cua-compat beside cua-cli, not before it (CUA-3971) ([#7222](https://github.com/trycua/cua/issues/7222)) ([5bf6559](https://github.com/trycua/cua/commit/5bf6559ab9942885cb5972928dd764bca5b6f7e2))
* **cua:** split cua-daemon into cua-daemon-core and the server (CUA-3971) ([#7214](https://github.com/trycua/cua/issues/7214)) ([9058fbe](https://github.com/trycua/cua/commit/9058fbe9f873c5ccc038a8350472045869275895))

## [0.21.0](https://github.com/trycua/cua/compare/cua-sdk-v0.20.0...cua-sdk-v0.21.0) (2026-11-10)


### Features

* **cua:** show each Space's progress when spaces create makes several ([#7185](https://github.com/trycua/cua/issues/7185)) ([c4403a6](https://github.com/trycua/cua/commit/c4403a69674986ac086666b3108903cd60e1ab46))
* **spaces:** agent chip shows model and reasoning level, with an inline Reasoning row ([#6861](https://github.com/trycua/cua/issues/6861)) ([bec0f80](https://github.com/trycua/cua/commit/bec0f80852f79ff8c4f6201436a10dcc29ad58d5))
* **spaces:** Child Spaces and Warm start are always on, their Labs switches are gone (CUA-3751) ([#6873](https://github.com/trycua/cua/issues/6873)) ([57942a0](https://github.com/trycua/cua/commit/57942a0e67625dffe0f79f9ea146395ff1cdac53))
* **spaces:** fold the side panel's sections and dock the desktop beside the thread ([#6797](https://github.com/trycua/cua/issues/6797)) ([6ae00f1](https://github.com/trycua/cua/commit/6ae00f1cf9cac8f2ecad5d37e56c10d4d95018fb))


### Bug Fixes

* **cua-daemon:** gate client-only code so the build without the client feature is warning-free ([#7209](https://github.com/trycua/cua/issues/7209)) ([ac6e7bf](https://github.com/trycua/cua/commit/ac6e7bff58ed7884ceb59bf6dedd74681e45e340))
* **spaces:** an offline computer reads offline within seconds, not minutes (CUA-3981) ([#7175](https://github.com/trycua/cua/issues/7175)) ([ac7d344](https://github.com/trycua/cua/commit/ac7d344d5d7e5fedb83cf8d61f50252f49f02c52))
* **spaces:** new-user friction from the 10 Nov device test (CUA-3980) ([#7176](https://github.com/trycua/cua/issues/7176)) ([55730e3](https://github.com/trycua/cua/commit/55730e3f48d43038276e22c6a8cf1fbf1934d9a5))

## [0.20.0](https://github.com/trycua/cua/compare/cua-sdk-v0.19.0...cua-sdk-v0.20.0) (2026-11-10)


### Features

* **cua-driver:** connect --replace switches an agent from another Cua Driver ([#7190](https://github.com/trycua/cua/issues/7190)) ([e15e9dd](https://github.com/trycua/cua/commit/e15e9dd47cdc970e7cbed5fec87e377c28ddae0f))


### Bug Fixes

* **cua-spaces:** hold Child Spaces on in the relay_publish opt-out test ([#7181](https://github.com/trycua/cua/issues/7181)) ([5b89d98](https://github.com/trycua/cua/commit/5b89d98fb55496c104ecac4221229bb2080ebdb9))

## [0.19.0](https://github.com/trycua/cua/compare/cua-sdk-v0.18.1...cua-sdk-v0.19.0) (2026-11-10)


### Features

* **cua:** report agent run and Space create status to the terminal (OSC 7501) ([#5155](https://github.com/trycua/cua/issues/5155)) ([f54ca3d](https://github.com/trycua/cua/commit/f54ca3de1cd7468a5ec2e74be571a80d9b2b532b))

## [0.18.1](https://github.com/trycua/cua/compare/cua-sdk-v0.18.0...cua-sdk-v0.18.1) (2026-11-10)


### Bug Fixes

* **cua-vmm:** one constant for the oldest Lume cua runs on ([#6946](https://github.com/trycua/cua/issues/6946)) ([311d525](https://github.com/trycua/cua/commit/311d525ab705dcebdc82dceefa175c32d2da1e18))

## [0.18.0](https://github.com/trycua/cua/compare/cua-sdk-v0.17.1...cua-sdk-v0.18.0) (2026-11-09)


### Features

* **agents:** official sign-in on each computer, stop copying sign-ins by default (CUA-3907) ([#7045](https://github.com/trycua/cua/issues/7045)) ([5a14a01](https://github.com/trycua/cua/commit/5a14a01e43fc350dead0f5098d08958b68cff3ce))
* **spaces-macos:** install-local.sh --development for fast dev-loop builds ([#7019](https://github.com/trycua/cua/issues/7019)) ([7f9f5c2](https://github.com/trycua/cua/commit/7f9f5c20440510a999851010c00034d2afd433d1))


### Bug Fixes

* **auth:** redact tokens in Debug output ([#7071](https://github.com/trycua/cua/issues/7071)) ([#7097](https://github.com/trycua/cua/issues/7097)) ([646d5eb](https://github.com/trycua/cua/commit/646d5eb76db3ffaef409aef77986ac7d368be1a6))
* **crash:** scrub tokens before sending to Sentry ([#7098](https://github.com/trycua/cua/issues/7098)) ([0d1eb93](https://github.com/trycua/cua/commit/0d1eb93c301e6ab1a9b1492ddb1db93f11f5fe7d))
* **spaces:** dogfood fixes from 8 Nov (setup, sign-in, Cua Driver, Local Network, Home) ([#7046](https://github.com/trycua/cua/issues/7046)) ([14f9e88](https://github.com/trycua/cua/commit/14f9e8845134af1c13a71e2f57e5b18565df0320))

## [0.17.1](https://github.com/trycua/cua/compare/cua-sdk-v0.17.0...cua-sdk-v0.17.1) (2026-11-09)


### Bug Fixes

* **cluster:** GPU jobs are admitted by free video memory and run on Windows hosts ([#6943](https://github.com/trycua/cua/issues/6943)) ([c62abf3](https://github.com/trycua/cua/commit/c62abf39ba407f385701b0a82a5a4d8b8eacc426))
* **cua-volume:** a saved presence heartbeat replaces the last one, and a saved change whose bytes are gone is forgotten (fixes [#6859](https://github.com/trycua/cua/issues/6859)) ([#6864](https://github.com/trycua/cua/issues/6864)) ([2349735](https://github.com/trycua/cua/commit/2349735830d4f6e8391c97557d578374e79a4ee2))
* **spaces:** runs from a Space are confined children and a Space cannot start its own daemon ([#7055](https://github.com/trycua/cua/issues/7055)) ([8275285](https://github.com/trycua/cua/commit/82752858f6256eaf4e8eccf9033cf27ad3163cea))

## [0.17.0](https://github.com/trycua/cua/compare/cua-sdk-v0.16.0...cua-sdk-v0.17.0) (2026-11-09)


### Features

* **spaces:** a Space uses the pool, its runs are its children and are cleaned up with it ([#6945](https://github.com/trycua/cua/issues/6945)) ([a35099d](https://github.com/trycua/cua/commit/a35099d7bcc5548d9d1b86b901d20e025a0594b9))
* **spaces:** Ask first and Secure Spaces are always on, their Labs switches are gone (CUA-3551) ([#6775](https://github.com/trycua/cua/issues/6775)) ([cc67e71](https://github.com/trycua/cua/commit/cc67e715d11b7450a82663bf7e308e6680422beb))


### Bug Fixes

* **cua-agents:** an agent's log event bigger than the read window no longer stalls the reader, and the journal keeps lines small ([#7004](https://github.com/trycua/cua/issues/7004)) ([8b339c5](https://github.com/trycua/cua/commit/8b339c56feb1b03252d3e72ff7a6e3d961af856f))
* **spaces:** hold back an agent's narration of its own process in the thread ([#7027](https://github.com/trycua/cua/issues/7027)) ([fa605be](https://github.com/trycua/cua/commit/fa605be7c8dc15c7042205ae98d5a85699c36a47))

## [0.16.0](https://github.com/trycua/cua/compare/cua-sdk-v0.15.1...cua-sdk-v0.16.0) (2026-11-08)


### Features

* **spaces:** show "Local · Staging" or "Local · Prod" in the title bar (CUA-3814) ([#6962](https://github.com/trycua/cua/issues/6962)) ([17b37ef](https://github.com/trycua/cua/commit/17b37ef5775b4b06f0d1483bf0a9db6074a8d2ff))


### Bug Fixes

* **cua-agents:** say a lost provider connection in plain words, not raw http2 ([#6963](https://github.com/trycua/cua/issues/6963)) ([a2bbc28](https://github.com/trycua/cua/commit/a2bbc280957e5ca674d5ca5a0422da22be1d6cdf))
* **spaces:** Ready lists only the picked agent's chats, and shows at once (CUA-3774) ([#6916](https://github.com/trycua/cua/issues/6916)) ([4392fe0](https://github.com/trycua/cua/commit/4392fe0502790f4fdd1d9b9e5bc42c1418281146))
* **vmm:** the runtime doctor's report makes no Local Network connect, so macOS doesn't ask at launch ([#6969](https://github.com/trycua/cua/issues/6969)) ([e002d4f](https://github.com/trycua/cua/commit/e002d4f29f58a1457fe998874ba4ea2e8dbc3016))

## [0.15.1](https://github.com/trycua/cua/compare/cua-sdk-v0.15.0...cua-sdk-v0.15.1) (2026-11-08)


### Bug Fixes

* **cua:** ship the static cua-spacesd in every platform wheel ([#6959](https://github.com/trycua/cua/issues/6959)) ([16ac156](https://github.com/trycua/cua/commit/16ac1561354530107bd86cc721b044587d448f6c))

## [0.15.0](https://github.com/trycua/cua/compare/cua-sdk-v0.14.0...cua-sdk-v0.15.0) (2026-11-08)


### Features

* **spaces:** record the Ready screen, Copy, chat pickup and Done in the first-run funnel ([#6924](https://github.com/trycua/cua/issues/6924)) ([2a1b66e](https://github.com/trycua/cua/commit/2a1b66e731d446c05fa443916eaaaa6ba26c22aa))


### Bug Fixes

* **cua-vmm:** forward the agent port of a macOS Space behind the secure gateway ([#6793](https://github.com/trycua/cua/issues/6793)) ([55eaa9b](https://github.com/trycua/cua/commit/55eaa9b6c618bbe2f723ec392436ceb9e2b4e541))
* **spaces:** a slow-starting desktop no longer keeps a sleeping Space awake ([#6868](https://github.com/trycua/cua/issues/6868)) ([066f837](https://github.com/trycua/cua/commit/066f837d6e9a84483d02076dcd8a3ea5f67fe29c))
* **spaces:** start Claude agents on Sonnet 5.5 and list the Claude 5 family ([#6810](https://github.com/trycua/cua/issues/6810)) ([1511490](https://github.com/trycua/cua/commit/15114908cae2b3d70a85356651142faa1414ebf8))


### Performance Improvements

* **spaces:** connect Space desktop streams in under a second ([#6818](https://github.com/trycua/cua/issues/6818)) ([1f060b6](https://github.com/trycua/cua/commit/1f060b62491bce2fb010b64a6569bb1974decdc0))

## [0.14.0](https://github.com/trycua/cua/compare/cua-sdk-v0.13.0...cua-sdk-v0.14.0) (2026-11-07)


### Features

* **spaces:** setup says what Spaces is for, asks for the rest after the first job, offers only what this computer can make ([#6787](https://github.com/trycua/cua/issues/6787)) ([7ecb202](https://github.com/trycua/cua/commit/7ecb202e25329e41985b19b66025f9c02480e25d))


### Bug Fixes

* **spaces:** Home's apps row opens again after a relaunch and shows each switch live (CUA-3551) ([#6872](https://github.com/trycua/cua/issues/6872)) ([26858cd](https://github.com/trycua/cua/commit/26858cd5050728f64aaa1ef78a9bf3a248fdccc8))

## [0.13.0](https://github.com/trycua/cua/compare/cua-sdk-v0.12.1...cua-sdk-v0.13.0) (2026-11-07)


### Features

* **spaces:** put quiet agent home Spaces to sleep ([#6754](https://github.com/trycua/cua/issues/6754)) ([c131a07](https://github.com/trycua/cua/commit/c131a070740605de7b0d86243ddfece22ba9f88d))


### Bug Fixes

* **spaces:** every agent message is appended to the thread, child Spaces work from inside a Space, and child agents show in the chat ([#6733](https://github.com/trycua/cua/issues/6733)) ([515371a](https://github.com/trycua/cua/commit/515371a48a616aea3bba5f0ea13e0863c8a26041))
* **spaces:** say computers in use at once for the plan limit (CUA-3690) ([#6790](https://github.com/trycua/cua/issues/6790)) ([891ccb7](https://github.com/trycua/cua/commit/891ccb7153dde86f6219da719c583d2de0b88b14))

## [0.12.1](https://github.com/trycua/cua/compare/cua-sdk-v0.12.0...cua-sdk-v0.12.1) (2026-11-07)


### Bug Fixes

* **cua-spaces:** the relay-turned-off mesh test no longer waits out the reconnect spread, and CI runs cua-spaces unit tests ([#6795](https://github.com/trycua/cua/issues/6795)) ([6c52391](https://github.com/trycua/cua/commit/6c52391390d721a22e53073176edabf010cc7db9))

## [0.12.0](https://github.com/trycua/cua/compare/cua-sdk-v0.11.0...cua-sdk-v0.12.0) (2026-11-07)


### Features

* **spaces:** Local dev builds keep agent keys in a private file without the Keychain; install-local.sh signs with its own Keychain ([#6587](https://github.com/trycua/cua/issues/6587)) ([ffa4c06](https://github.com/trycua/cua/commit/ffa4c068ac246b015c13b30982b1f57086443b5c))


### Bug Fixes

* **cua-vmm:** macOS Spaces run on Lume 0.7.0, the first release that takes a network gateway ([#6767](https://github.com/trycua/cua/issues/6767)) ([b7b1ae2](https://github.com/trycua/cua/commit/b7b1ae20b78ba27ecfb7cc08779db4ceffa97f92))
* **spaces:** explain a refused new computer and offer a code from another computer ([#6710](https://github.com/trycua/cua/issues/6710)) ([327f41c](https://github.com/trycua/cua/commit/327f41c89be3e8209a4bfc3b5785cb423f97de9c))
* **spaces:** New Space Continue did nothing for a Windows image on a Windows PC ([#6724](https://github.com/trycua/cua/issues/6724)) ([2f2af69](https://github.com/trycua/cua/commit/2f2af6925c21eb372b0a2a90a3b0f1fb09d1222c))
* **spaces:** say This PC (not This Mac) for the current computer on Windows ([#6735](https://github.com/trycua/cua/issues/6735)) ([35407b5](https://github.com/trycua/cua/commit/35407b58467cfddd049547aae9f944d7e0956ded))
* **spaces:** start never pulls a moved image, pending first message for a new home, pet-name default names ([#6707](https://github.com/trycua/cua/issues/6707)) ([8ef19f2](https://github.com/trycua/cua/commit/8ef19f259a99e2b3b1153bf3e53025f730409736))

## [0.11.0](https://github.com/trycua/cua/compare/cua-sdk-v0.10.1...cua-sdk-v0.11.0) (2026-11-06)


### Features

* **cua-driver:** opt-in refusal of ungranted macOS Automation scripting ([#5777](https://github.com/trycua/cua/issues/5777)) ([8d9ec70](https://github.com/trycua/cua/commit/8d9ec709d2e2a73f6ebdaf5b5d838d2b5baf0014))
* **images:** the slim Linux image carries the cua CLI and a spawn-capable cua-spacesd; drop agent-home ([#6515](https://github.com/trycua/cua/issues/6515)) ([a1d98e8](https://github.com/trycua/cua/commit/a1d98e8ba0510b6decc63b0840f51345adae00c1))
* **relay,spacesd:** a removed computer deletes its Spaces when it next comes online (CUA-3479) ([#6532](https://github.com/trycua/cua/issues/6532)) ([e7e78c8](https://github.com/trycua/cua/commit/e7e78c8217b126e4bd02ff67ef7d733d11ec243f))
* **spaces-macos:** Cua Driver built into Cua Spaces (CUA-2771, CUA-2775) ([#6505](https://github.com/trycua/cua/issues/6505)) ([b5125d2](https://github.com/trycua/cua/commit/b5125d2eaf2463b7bbac219b19fd281420213e1a))
* **spaces:** ask first, CI runners, TCP shares, secure networks and the phone app, behind experiments ([#6355](https://github.com/trycua/cua/issues/6355)) ([8cfff8e](https://github.com/trycua/cua/commit/8cfff8ef0e4a904c1534eac44cea3d65e741e6fd))
* **spaces:** every running Space of a signed-in computer shows on your account and phone ([#6487](https://github.com/trycua/cua/issues/6487)) ([1ca3a30](https://github.com/trycua/cua/commit/1ca3a30cfebfc6fde6910bb2412f19e2ab44454c))
* **spaces:** Network picker with an "Also allow" list (localhost and local network are siblings) ([#6610](https://github.com/trycua/cua/issues/6610)) ([dff4d01](https://github.com/trycua/cua/commit/dff4d01d8e4fce3fa65c1c20264ea8b06605a599))
* **spaces:** pick up where you left off in the first run (CUA-3319) ([#6463](https://github.com/trycua/cua/issues/6463)) ([a79ecf8](https://github.com/trycua/cua/commit/a79ecf8dddf225d11367360cc2dfcf6a9c135340))
* **spaces:** Secure Spaces, child Spaces, conformance, space jobs and the macOS developer-tools image, behind experiments ([#6306](https://github.com/trycua/cua/issues/6306)) ([4715a72](https://github.com/trycua/cua/commit/4715a723a450610cdf77f688776c1fdd40660149))
* **spaces:** Spaces as a tree and a default Space, behind Labs, with the SDK bindings and CLI (CUA-3413) ([#6508](https://github.com/trycua/cua/issues/6508)) ([b6090f6](https://github.com/trycua/cua/commit/b6090f6fb2f55ba8e75a458b7dbb4fc815ef161d))
* **spaces:** Stable / Nightly update channel; betas move to Nightly (CUA-3503) ([#6548](https://github.com/trycua/cua/issues/6548)) ([53dd9d8](https://github.com/trycua/cua/commit/53dd9d868fc1c6b513257ba84f00161ddf999cc1))
* **spaces:** the new prompt box with a model and an optional repo ([#6490](https://github.com/trycua/cua/issues/6490)) ([2ea6cf3](https://github.com/trycua/cua/commit/2ea6cf34dde37afd37913566ce47ea92413c1cb3))
* **spaces:** the new setup prepares the first Space while you set up, behind Labs (CUA-2851) ([#6360](https://github.com/trycua/cua/issues/6360)) ([2829e00](https://github.com/trycua/cua/commit/2829e00b180dfb08ca5ff4cbd7c95e0a14ad3409))
* **spaces:** the warming home stays out of the top bar and off the phone until a person writes into it ([#6513](https://github.com/trycua/cua/issues/6513)) ([a7f27cc](https://github.com/trycua/cua/commit/a7f27ccecbf8c6fcb0fdb4093dcb45b3eb42940d))
* **spaces:** warm pools, a prepared Linux Space and agent harnesses ready in about one second (behind the warm-pools experiment) ([#6472](https://github.com/trycua/cua/issues/6472)) ([d592250](https://github.com/trycua/cua/commit/d592250ea79f607f948b13de8fa557f8299d673b))
* **spaces:** Windows Spaces on nested AWS KVM hosts (windows-kvm experiment, off by default) ([#6358](https://github.com/trycua/cua/issues/6358)) ([6bdfdc5](https://github.com/trycua/cua/commit/6bdfdc53972063fa1def9cc8886d627404c53ffe))
* **telemetry:** report which step a Space start failed at (CUA-3139) ([#6377](https://github.com/trycua/cua/issues/6377)) ([4d985c1](https://github.com/trycua/cua/commit/4d985c120924e3210b9fdcd60907377a74eae579))


### Bug Fixes

* **ci:** cua-auth tests never ran on GitHub; fix the broken flows tests (CUA-3363) ([#6478](https://github.com/trycua/cua/issues/6478)) ([1d18983](https://github.com/trycua/cua/commit/1d18983a470ca5e31f9b2de2b2faaf015e83deee))
* **cua-cli:** bound process start and Space lookup so a silent relay stream fails instead of hanging ([#6601](https://github.com/trycua/cua/issues/6601)) ([c6129be](https://github.com/trycua/cua/commit/c6129be4b8ed61e42eaf355bc07d81dc6e736984))
* **cua-cli:** run the spacesd mock test on an 8 MiB stack ([#6640](https://github.com/trycua/cua/issues/6640)) ([aec5fa1](https://github.com/trycua/cua/commit/aec5fa1d82f9044d8399ed751b0250c577b98501))
* **cua-compat:** build Basic auth test headers at runtime ([#6639](https://github.com/trycua/cua/issues/6639)) ([3d9c982](https://github.com/trycua/cua/commit/3d9c9828ee4459d5264dc19487ed7091e0b0a2b3))
* **cua-compat:** keep sweeping a Space a dead gateway's create makes late ([#6544](https://github.com/trycua/cua/issues/6544)) ([24bf099](https://github.com/trycua/cua/commit/24bf09959b36b289886d2a9570e9129d71b5fadd))
* **cua-compat:** name root to a guest agent that switches users itself ([#6459](https://github.com/trycua/cua/issues/6459)) ([c2b7a90](https://github.com/trycua/cua/commit/c2b7a906cac682aaa67a0ed0334f2c670641db45))
* **cua-compat:** name the user on file calls to an agent that switches users ([#6523](https://github.com/trycua/cua/issues/6523)) ([1e1b948](https://github.com/trycua/cua/commit/1e1b9489f736d00a7f841db0ea4127dd75dc682c))
* **cua-compat:** wait for cua-spacesd when a gateway creates a Space ([#6480](https://github.com/trycua/cua/issues/6480)) ([915281d](https://github.com/trycua/cua/commit/915281d210651bbce7a20726e8fad7ee1189da76))
* **cua-daemon:** give the density burst tests a vCPU limit that fits the burst ([#6474](https://github.com/trycua/cua/issues/6474)) ([9b83a6c](https://github.com/trycua/cua/commit/9b83a6c3972fadd3f21856f27fa8901dca078f02))
* **cua-daemon:** list Spaces added by address in the sandbox list ([#6414](https://github.com/trycua/cua/issues/6414)) ([7cf6874](https://github.com/trycua/cua/commit/7cf68742443419c2c7892c098473182338fc5122))
* **cua-daemon:** name the holder's pid when a second daemon is refused on Windows ([#6402](https://github.com/trycua/cua/issues/6402)) ([c4b67c4](https://github.com/trycua/cua/commit/c4b67c4a5fec7cf65e6056c6ea70f229fd469a86))
* **cua-daemon:** wait for the lock after release in the instance-lock test ([#6492](https://github.com/trycua/cua/issues/6492)) ([1618ca1](https://github.com/trycua/cua/commit/1618ca188893df1d9c77453e9186002205b9560f))
* **cua-driver:** admit any native Wayland app to Hyprland background input ([#6706](https://github.com/trycua/cua/issues/6706)) ([895aec7](https://github.com/trycua/cua/commit/895aec7e51b0409b2b22c958920d52c22b0d2b03))
* **cua-driver:** move the skill version under metadata.version ([#6647](https://github.com/trycua/cua/issues/6647)) ([0402233](https://github.com/trycua/cua/commit/0402233c44647f16e5af1bef23af5bc89e64d2ab))
* **cua-driver:** stop the Node runtime leaking a libuv handle per future poll ([#5691](https://github.com/trycua/cua/issues/5691)) ([f49571c](https://github.com/trycua/cua/commit/f49571cf3f96d4b8ced7807ca634bd4f978eda8e))
* **cua-host:** keep staging and production host services apart; Windows host online right after setup ([#6557](https://github.com/trycua/cua/issues/6557)) ([126b01e](https://github.com/trycua/cua/commit/126b01ec330951195b7275cd2b5936d4a707e2fb))
* **cua-mesh:** a client that hangs up mid-dial, a connection burst and a forward's UDP flows no longer hold descriptors (CUA-2159) ([#6475](https://github.com/trycua/cua/issues/6475)) ([2cac516](https://github.com/trycua/cua/commit/2cac516f93eb5eeb9a5734f87bc8b978782a7e33))
* **cua-mesh:** a failed dial no longer answers for a peer that came online since ([#6479](https://github.com/trycua/cua/issues/6479)) ([ebf96e5](https://github.com/trycua/cua/commit/ebf96e5ff17a12d92f67f7d32a740662a1bc435c))
* **cua-mesh:** a mesh forward keeps its UDP port when Windows excludes a UDP range ([#6418](https://github.com/trycua/cua/issues/6418)) ([d685580](https://github.com/trycua/cua/commit/d6855806e6eebfa9813b91986f59931e7f103a51))
* **cua-mesh:** the NAT rebinding test accepts either of the client's new ports (CUA-3277) ([#6509](https://github.com/trycua/cua/issues/6509)) ([f02a9a0](https://github.com/trycua/cua/commit/f02a9a061c99dbc8aa5afeeb6630d5677d6902b3))
* **cua-spacesd-client:** mock runs commands and files as the user they name ([#6527](https://github.com/trycua/cua/issues/6527)) ([f294774](https://github.com/trycua/cua/commit/f2947748770bc9e3215b8417965d6193dddfbfe1))
* **cua-spaces:** publish running Spaces on the relay after a late cua-spacesd ([#6581](https://github.com/trycua/cua/issues/6581)) ([2ee2221](https://github.com/trycua/cua/commit/2ee22216370dafd161436e18364dd4c5cf26b2d7))
* **cua-spaces:** retire interrupted-create journals whose sandbox is gone ([#6650](https://github.com/trycua/cua/issues/6650)) ([1bb7e7f](https://github.com/trycua/cua/commit/1bb7e7f2b54e839784a090f374e37f7a933d0c0f))
* **cua-spaces:** save relay-reported.json off the connect path ([#6456](https://github.com/trycua/cua/issues/6456)) ([2acdbd9](https://github.com/trycua/cua/commit/2acdbd9f690c35f7848f8232d7982a82f71ff603))
* **cua-volume:** a store being created by a clone is no longer taken for removed ([#6496](https://github.com/trycua/cua/issues/6496)) ([cbc348f](https://github.com/trycua/cua/commit/cbc348fba9a70addd1634b2ff56beb034d6106a8))
* **cua-volume:** sync an installed version through a writable handle on Windows ([#6455](https://github.com/trycua/cua/issues/6455)) ([38d3929](https://github.com/trycua/cua/commit/38d39292a4534d930ecb683b8aa4f4f699ee8576))
* **cua:** split the rest of create runtime errors and explain the macOS VM limit (CUA-1356) ([#5243](https://github.com/trycua/cua/issues/5243)) ([3a4ec34](https://github.com/trycua/cua/commit/3a4ec34a77ee607be3d6460b7ea0d44bccaf08d6))
* **spaces:** a computer keeps one identity when re-enabled, renamed or removed (CUA-3316, CUA-3315) ([#6486](https://github.com/trycua/cua/issues/6486)) ([2163887](https://github.com/trycua/cua/commit/21638877b566df572f7d1f728086f0c09762b46f))
* **spaces:** a new message and an agent's tool calls no longer wait on a slow Space ([#6619](https://github.com/trycua/cua/issues/6619)) ([b2e8df8](https://github.com/trycua/cua/commit/b2e8df864277ec93098acf429eafbab3560a2794))
* **spaces:** a sign-in during the first run never fails silently (CUA-3144) ([#6408](https://github.com/trycua/cua/issues/6408)) ([7885b58](https://github.com/trycua/cua/commit/7885b58da7df43951382b6365e6533f7639ce341))
* **spaces:** Cua Driver runs after the new first run, whatever the Mac shares (CUA-3485) ([#6534](https://github.com/trycua/cua/issues/6534)) ([97eabde](https://github.com/trycua/cua/commit/97eabde88dd1fdf4548dbe2d12af8396211ff4ff))
* **spacesd:** volume attach no longer deadlocks a 1 vCPU Space ([#6565](https://github.com/trycua/cua/issues/6565)) ([8a708ab](https://github.com/trycua/cua/commit/8a708abf6a60b76894df8d95ff94450436a3032f))
* **spaces:** open picked-up agent chats from the end of their file, never read them whole (CUA-3548) ([#6577](https://github.com/trycua/cua/issues/6577)) ([d152839](https://github.com/trycua/cua/commit/d152839d00991547e59fa8b63cd77f3a6858cf7a))
* **spaces:** reach macOS VMs over vsock, not Local Network or VPN routes (CUA-3139) ([#6380](https://github.com/trycua/cua/issues/6380)) ([37af9df](https://github.com/trycua/cua/commit/37af9dffdd0a79d9bcbcee0667832272b556435a))
* **spaces:** say why a running Space is not on your account ([#6536](https://github.com/trycua/cua/issues/6536)) ([84a1353](https://github.com/trycua/cua/commit/84a1353ca5ee43c5c3f1ab8ef9b9b827453d5480))
* **spaces:** say why a warm-pool refill waits, and end the agents of a deleted Space ([#6632](https://github.com/trycua/cua/issues/6632)) ([1c4cfba](https://github.com/trycua/cua/commit/1c4cfba90f013998e983a64dbaeaa5244c707977))
* **spaces:** signing in to Claude Code, Codex and Hermes from the chat says what happened ([#6576](https://github.com/trycua/cua/issues/6576)) ([0c5e26f](https://github.com/trycua/cua/commit/0c5e26f86e16809afee3c5d5c9ddd0e8925f0585))
* **spaces:** three first-run fixes for the new setup (CUA-3193) ([#6409](https://github.com/trycua/cua/issues/6409)) ([a6005a4](https://github.com/trycua/cua/commit/a6005a4a490e4cfbc5596c419ce4d0209a1be4d7))
* **windows:** no firewall prompt for cua and cua-spacesd, and a real publisher name ([#6558](https://github.com/trycua/cua/issues/6558)) ([0d196ad](https://github.com/trycua/cua/commit/0d196ad7669848951b7f5fa336af01e3f571d1f8))


### Performance Improvements

* **pool:** a home claims the warm Space that serves it ([#6566](https://github.com/trycua/cua/issues/6566)) ([4316dc7](https://github.com/trycua/cua/commit/4316dc7cb193d1cc4009e3c9457f85a95938b176))
* **pool:** a warm member is prepared for every harness the app offers ([#6611](https://github.com/trycua/cua/issues/6611)) ([6dd499f](https://github.com/trycua/cua/commit/6dd499f5561df29c901e4255bff1377be8c171f4))
* **spaces:** a new home is warm as soon as the person's agents are prepared ([#6645](https://github.com/trycua/cua/issues/6645)) ([397c66c](https://github.com/trycua/cua/commit/397c66c05e97bb8d4b85918d66e600b11079e313))

## [0.10.1](https://github.com/trycua/cua/compare/cua-sdk-v0.10.0...cua-sdk-v0.10.1) (2026-11-02)


### Bug Fixes

* **cua-sdk:** a restarted microVM comes back, restart waits for the guest, and Apple's Containerization pulls private images ([#6308](https://github.com/trycua/cua/issues/6308)) ([f48a905](https://github.com/trycua/cua/commit/f48a905ca688303bac07a4134784a116b928a042))
* **cua-sdk:** the QEMU monitor listens on a private socket and the display asks for a password ([#6301](https://github.com/trycua/cua/issues/6301)) ([504c0a4](https://github.com/trycua/cua/commit/504c0a4828d2687905cd7b82fbc9e55207e35e86))
* **cua-spacesd:** a file write on the Cua Volume mount no longer fails after the file is in place ([#6322](https://github.com/trycua/cua/issues/6322)) ([8c55aa4](https://github.com/trycua/cua/commit/8c55aa4ca8b998c0198625b4df517c5987ecfb0e))
* **e2e:** Python/TS fork-batch no longer writes to the real ~/.cua; batched forks keep their first error (CUA-3092) ([#6312](https://github.com/trycua/cua/issues/6312)) ([662432d](https://github.com/trycua/cua/commit/662432d9ecdd58941c99b3e65ee0e482cc9275f2))
* **spaces:** plain message when a Mac cannot run Spaces, and first-run fixes (CUA-3063) ([#6323](https://github.com/trycua/cua/issues/6323)) ([7f3b4dd](https://github.com/trycua/cua/commit/7f3b4dd742d128bbd867ca20974ef08b69ccbdd9))

## [0.10.0](https://github.com/trycua/cua/compare/cua-sdk-v0.9.0...cua-sdk-v0.10.0) (2026-11-02)


### Features

* **cli:** cua machines rm removes a computer that is gone ([#6092](https://github.com/trycua/cua/issues/6092)) ([6660c7d](https://github.com/trycua/cua/commit/6660c7d56ba73649bfd4018637f69396e956bfaf))
* **cluster:** place durable Spaces on the most reliable machine ([#6279](https://github.com/trycua/cua/issues/6279)) ([ed887bb](https://github.com/trycua/cua/commit/ed887bb55f0eb27491b061764d679fb086e5a583))
* **connections:** one Connections list driven by a provider registry ([#6134](https://github.com/trycua/cua/issues/6134)) ([74ff486](https://github.com/trycua/cua/commit/74ff486506e5e203b3a6fd371931ed717a405dba))
* **connections:** per-provider model lists and a connectors.models op ([#6173](https://github.com/trycua/cua/issues/6173)) ([1976208](https://github.com/trycua/cua/commit/19762088609eeac34becee1848459ed3da75019a))
* **cua-cli:** cua spaces ls tags this computer's own row "(this computer)" ([#6112](https://github.com/trycua/cua/issues/6112)) ([ded0c17](https://github.com/trycua/cua/commit/ded0c1748619687613e19051ae60453bdbf700aa))
* **cua-cli:** one --share desktop|spaces|both|none flag for cua host setup ([#6096](https://github.com/trycua/cua/issues/6096)) ([903d8c5](https://github.com/trycua/cua/commit/903d8c5b7d942faa632cabdade4145af9f368ca7))
* **cua-vmm:** support Windows 11 ARM64 guests with an automatic swtpm TPM ([#5506](https://github.com/trycua/cua/issues/5506)) ([56725dd](https://github.com/trycua/cua/commit/56725dd7e47dc62bc13ab8229f9e242a0d4467d5))
* **mesh:** report each machine's path and pin it, with plain reasons ([#6278](https://github.com/trycua/cua/issues/6278)) ([4ece1e9](https://github.com/trycua/cua/commit/4ece1e9161aa8265b567a8f97a2f034b8985ab75))
* **relay:** keep path mode beside a host domain, send old share links to their origin ([#6061](https://github.com/trycua/cua/issues/6061)) ([8ed5bd3](https://github.com/trycua/cua/commit/8ed5bd3c5d041cb24428e57bceef7f5224b11374))
* **settings:** Providers section as compact rows, per-app Uses switcher, bundled provider marks ([#6170](https://github.com/trycua/cua/issues/6170)) ([34f12df](https://github.com/trycua/cua/commit/34f12df58fc0d9f58c0a4134f0dfaf3424ceb3fc))
* **spaces:** add a machine by address from New Space's arrow, system order, short Disk ([#6208](https://github.com/trycua/cua/issues/6208)) ([0e2a7b0](https://github.com/trycua/cua/commit/0e2a7b0f7d3cd76354edf32ad06fe4417f6f87c7))
* **spaces:** contextual Pro and Teams limit cards behind the upsell_cards flag ([#5952](https://github.com/trycua/cua/issues/5952)) ([e3d0e52](https://github.com/trycua/cua/commit/e3d0e5291e56b339a981a31a269c3bd00553abc6))
* **spaces:** drop the line under Kind; MicroVM status in Settings, Advanced (CUA-2446) ([#6048](https://github.com/trycua/cua/issues/6048)) ([a87d74c](https://github.com/trycua/cua/commit/a87d74c401778bff4a5371cbab0c751cbe8a14dc))
* **spaces:** keep the Volume on all your machines, started by the daemon ([#6286](https://github.com/trycua/cua/issues/6286)) ([e6a88bf](https://github.com/trycua/cua/commit/e6a88bf12766b6ab85e4ab51aac6e5007588e747))
* **spaces:** link System Status from Help, Settings About and the troubleshoot guide (CUA-2228) ([#5902](https://github.com/trycua/cua/issues/5902)) ([aab2775](https://github.com/trycua/cua/commit/aab27757205bf1dba41e9ea4d91df61a22b92764))
* **spaces:** list signed-in devices under "Your devices" on the Machines page ([#6085](https://github.com/trycua/cua/issues/6085)) ([9758f85](https://github.com/trycua/cua/commit/9758f8518b6e6b37a7bfb5d23c97378319046c0f))
* **spaces:** onboarding Back on every step, and a try request per system ([#5885](https://github.com/trycua/cua/issues/5885)) ([f59e242](https://github.com/trycua/cua/commit/f59e242271cd211a24329d48bb79e05eeb89f699))
* **spaces:** onboarding v2 PostHog funnel events (CUA-2292) ([#5951](https://github.com/trycua/cua/issues/5951)) ([feafec6](https://github.com/trycua/cua/commit/feafec648a406d0cffba14c0b4d84aaa29662f86))
* **spaces:** pin Spaces and shared machine desktops to the notch ([#6163](https://github.com/trycua/cua/issues/6163)) ([b269d38](https://github.com/trycua/cua/commit/b269d38db580afbd7b9f3b1d8409d0df540e1b21))
* **spaces:** Sentry crash reporting for the desktop app + crash gate in auto rollout (CUA-2343) ([#6011](https://github.com/trycua/cua/issues/6011)) ([d991e3b](https://github.com/trycua/cua/commit/d991e3b4cc229881a6b5a3018956668a14b61e5b))
* **spaces:** show a Space another computer is still creating (CUA-2349) ([#6010](https://github.com/trycua/cua/issues/6010)) ([7b24a2c](https://github.com/trycua/cua/commit/7b24a2c61546bf38d9cfdcd11c1aa66e1377bfe6))
* **spaces:** Stop frees a local VM's memory; cua spaces suspend and resize ([#5912](https://github.com/trycua/cua/issues/5912)) ([ff40ec3](https://github.com/trycua/cua/commit/ff40ec3e2c8aacc77d67e60f8dc3e1eeae43f247))
* **spaces:** talk to agents without typing @ every time ([#6135](https://github.com/trycua/cua/issues/6135)) ([19c1f22](https://github.com/trycua/cua/commit/19c1f22cbeb09e8f133cdde8d499606c36b5cb52))
* **telemetry:** report how durable agents behave in the field ([#6207](https://github.com/trycua/cua/issues/6207)) ([514b2a8](https://github.com/trycua/cua/commit/514b2a8f0c0cc38acd0fd2c23dff5931514ed9b9))
* **volume:** replicate the Volume across the account's machines ([#6280](https://github.com/trycua/cua/issues/6280)) ([74657cf](https://github.com/trycua/cua/commit/74657cf5a9b44ab73127c2b1fd29df3e28f35bd6))


### Bug Fixes

* **agents:** a durable drive keeps its journal across a driver restart on the same machine ([#6228](https://github.com/trycua/cua/issues/6228)) ([7509a74](https://github.com/trycua/cua/commit/7509a74060fc144b0c49103010ca38ea7c8b2db8))
* **agents:** a durable harness driver reserves 1 CPU and 1.5 GiB, so four run on 8 GB ([#6245](https://github.com/trycua/cua/issues/6245)) ([93adeae](https://github.com/trycua/cua/commit/93adeaef137e39536cbd49b44bd6009601076694))
* **agents:** a durable Hermes drive that lost its session opens a new one instead of ending the task ([#6234](https://github.com/trycua/cua/issues/6234)) ([e101c99](https://github.com/trycua/cua/commit/e101c9956b944b0afb5b289cc28ab13f8e0669f6))
* **agents:** a durable OpenCode call that asks permission twice is approved, not refused as a repeat ([#6235](https://github.com/trycua/cua/issues/6235)) ([2b7bd1b](https://github.com/trycua/cua/commit/2b7bd1b9046b63079f684810e8729a84f967a128))
* **agents:** a durable Pi agent runs through the durable ACP driver ([#6242](https://github.com/trycua/cua/issues/6242)) ([7c68907](https://github.com/trycua/cua/commit/7c689079d238d507927ae86282b191c8a26478c7))
* **agents:** an idle agent run on the Cua Volume starts again, and a start that fails says what is missing (CUA-2830) ([#6174](https://github.com/trycua/cua/issues/6174)) ([1e8a808](https://github.com/trycua/cua/commit/1e8a8082fdfdbe28e94fa0567018a9f51b1cd3ec))
* **agents:** Codex persistent agent keeps its SQLite state off the Volume (CUA-2856) ([#6179](https://github.com/trycua/cua/issues/6179)) ([0d278d9](https://github.com/trycua/cua/commit/0d278d9d1ef339140f441f6ffb3638e2f738c04c))
* **agents:** cua agent logs session:NAME shows what the agent did ([#6243](https://github.com/trycua/cua/issues/6243)) ([414ab83](https://github.com/trycua/cua/commit/414ab83b3a44068cc350bed9fea08689305f574f))
* **agents:** durable agents start again: give the harness an absolute working folder ([#6220](https://github.com/trycua/cua/issues/6220)) ([cba650d](https://github.com/trycua/cua/commit/cba650dab5add68c4cf770e45437e732a3ddb818))
* **agents:** import the Claude Code sign-in instead of running claude setup-token ([#6136](https://github.com/trycua/cua/issues/6136)) ([08a2f0d](https://github.com/trycua/cua/commit/08a2f0df1cf2ac61014b8c49c700fc5c7a277cb9))
* **agents:** install Hermes in a job Space without git, and fail a permanent install error at once ([#6229](https://github.com/trycua/cua/issues/6229)) ([6e029a9](https://github.com/trycua/cua/commit/6e029a92cfaa2bc87ef11e229536cdb1d95f9546))
* **agents:** plain words for how many drives a durable agent used and why one failed ([#6247](https://github.com/trycua/cua/issues/6247)) ([321938c](https://github.com/trycua/cua/commit/321938ca5b143aba0aea83765bebb0ca3527d9ce))
* **agent:** surface rejected model keys and silent runs; refuse --wire without --base-url (CUA-3069) ([#6293](https://github.com/trycua/cua/issues/6293)) ([f595a4f](https://github.com/trycua/cua/commit/f595a4fb6f524e555e5e422aab81c3457fe4a713))
* **cli:** cua agent add --durable takes --max-attempts and --stall-secs ([#6241](https://github.com/trycua/cua/issues/6241)) ([7e94c85](https://github.com/trycua/cua/commit/7e94c857ae9e812f540896adb40272e7ae89dc7f))
* **cli:** give a durable harness driver a Space big enough to install and run the harness ([#6222](https://github.com/trycua/cua/issues/6222)) ([0f31704](https://github.com/trycua/cua/commit/0f317041321fe7ce040daa29c4afe53f35c8818d))
* **cli:** stream stdin into remote Spaces in large batches, retry would-block reads (CUA-2188) ([#5886](https://github.com/trycua/cua/issues/5886)) ([d6ee37b](https://github.com/trycua/cua/commit/d6ee37b4fb7bed81f6c495e1a2a2a21d2298d015))
* **cli:** warn when a durable agent can move to a machine that does not see its files ([#6246](https://github.com/trycua/cua/issues/6246)) ([b1b5679](https://github.com/trycua/cua/commit/b1b567975bab08536cad32fe7d1f3eba14d21b08))
* **connections:** clearer Connect sheet header, per-app provider status, why only a key ([#6161](https://github.com/trycua/cua/issues/6161)) ([f4b7649](https://github.com/trycua/cua/commit/f4b76494e0dcfe18bfc35415c7454525458cda80))
* **cua-cli:** Cua Spaces Local's hints and errors name cua-local, not cua ([#5892](https://github.com/trycua/cua/issues/5892)) ([5309f1e](https://github.com/trycua/cua/commit/5309f1edd49be0edd06a6f0a91c5a171f3f29be2))
* **cua-cli:** Cua Spaces uninstall leaves Cua Driver's agent entries alone (CUA-2223) ([#5891](https://github.com/trycua/cua/issues/5891)) ([d68aaf2](https://github.com/trycua/cua/commit/d68aaf216d2db09acb4c4c08aa5dd35d66591c81))
* **cua-host:** warn when host setup falls back to a plain process ([#6087](https://github.com/trycua/cua/issues/6087)) ([d6fde99](https://github.com/trycua/cua/commit/d6fde9926e10dc528c516599e9a3b414e5ca34f7))
* **cua-sdk:** `cua runtime setup` with no components no longer exits 2 on "managed" ([#6283](https://github.com/trycua/cua/issues/6283)) ([aa52b7d](https://github.com/trycua/cua/commit/aa52b7d67a964ed5f1710dbb43da1c7cf8551410))
* **cua-sdk:** a skill installed another way no longer leaves an agent "not set up" ([#6282](https://github.com/trycua/cua/issues/6282)) ([9cad89e](https://github.com/trycua/cua/commit/9cad89e24d4fde039c001256286b79ac9592a523))
* **cua-sdk:** keep no history for a device's presence record in the local Volume store ([#6290](https://github.com/trycua/cua/issues/6290)) ([173eddf](https://github.com/trycua/cua/commit/173eddfdaabeed0c0dd98966e2119930a62e10b4))
* **cua-vmm:** count a fork's checkpoint RAM once when it is the first to map it ([#5890](https://github.com/trycua/cua/issues/5890)) ([c961059](https://github.com/trycua/cua/commit/c96105986c391a43ed07a721e12bd5a030c9c687))
* **cua-vmm:** count a recording VM's RAM file once; say when one VM is bigger than the cap ([#5877](https://github.com/trycua/cua/issues/5877)) ([1382b4f](https://github.com/trycua/cua/commit/1382b4fecfa2263d1bef0e1522f8a888e62a2c6d))
* **cua:** Spaces created on a host use its runtime; clear runtime errors; the daemon stops on SIGTERM ([#6013](https://github.com/trycua/cua/issues/6013)) ([3dea77a](https://github.com/trycua/cua/commit/3dea77a7a58ba3625740895a2cd99a857a50d860))
* **cua:** the daemon ignores caller headers from loopback clients ([#5887](https://github.com/trycua/cua/issues/5887)) ([b7d1b29](https://github.com/trycua/cua/commit/b7d1b29944aff4a20af4c3c088e3982cd2c03cd0))
* **host:** sign-in as another account enrolls this computer with a new key (CUA-2293) ([#5955](https://github.com/trycua/cua/issues/5955)) ([62d1dc3](https://github.com/trycua/cua/commit/62d1dc3779c66655b8669d85dc5d63b7035d683a))
* **host:** Windows setup no longer fails at download when the host service is running ([#5949](https://github.com/trycua/cua/issues/5949)) ([58f22b9](https://github.com/trycua/cua/commit/58f22b9cd8f26807916abb65fb99880fdf4ab25b))
* **mesh:** honour 429 Retry-After, send a client version, retire a taken-over identity; relay holds refused connects (CUA-2362) ([#6016](https://github.com/trycua/cua/issues/6016)) ([87650e1](https://github.com/trycua/cua/commit/87650e144354783f0d9cee17f48e4f91bd2fdd41))
* **pool:** a coordinator's own 404 is an answer, not "this relay has no pool API" ([#6236](https://github.com/trycua/cua/issues/6236)) ([a9902d2](https://github.com/trycua/cua/commit/a9902d272655b65180fa713a8b1f2f1c1935e70b))
* **spaces-macos:** run cua-spacesd from Contents/Helpers so opening the app shows a window ([#5871](https://github.com/trycua/cua/issues/5871)) ([92c4cbe](https://github.com/trycua/cua/commit/92c4cbe2241190b5f5a1488ba2a94859e7e51829))
* **spaces-macos:** uninstall-local.sh takes this Mac off the relay and Local's entries out of your coding agents (CUA-2212, CUA-2222) ([#5882](https://github.com/trycua/cua/issues/5882)) ([b43f30b](https://github.com/trycua/cua/commit/b43f30bd667ebba0c188f6cce541124c3fd5703d))
* **spaces:** "Skip for now" sticks across launches, and Local's agent setup names are guarded (CUA-2221) ([#5889](https://github.com/trycua/cua/issues/5889)) ([59cf287](https://github.com/trycua/cua/commit/59cf2877722c49671ebf7b697cec706fa71ef00f))
* **spaces:** a damaged settings file is kept as settings.json.damaged ([#6066](https://github.com/trycua/cua/issues/6066)) ([92706b2](https://github.com/trycua/cua/commit/92706b2a01c0558a5ec34cee55aa4995cb76fb05))
* **spaces:** a durable driver whose Space container is killed is noticed in seconds, not by the stall limit ([#6233](https://github.com/trycua/cua/issues/6233)) ([0aebcf2](https://github.com/trycua/cua/commit/0aebcf2b4a0a94fbb6f87a99fb4844c63e5c9cdc))
* **spaces:** a macOS create on a Mac nobody is at fails fast with the no-screen fix (CUA-2090) ([#5756](https://github.com/trycua/cua/issues/5756)) ([788a575](https://github.com/trycua/cua/commit/788a575dc9929cecd7f9a25722334e1d4346eeb1))
* **spaces:** a Space placed in your cloud by auto or overflow keeps its network rules or is refused ([#6070](https://github.com/trycua/cua/issues/6070)) ([dec726e](https://github.com/trycua/cua/commit/dec726eaa63a1efcb4e9f7b6f31f6810c7e8f74d))
* **spaces:** calmer onboarding layout and clearer words (CUA-2284) ([#5935](https://github.com/trycua/cua/issues/5935)) ([05f5dc8](https://github.com/trycua/cua/commit/05f5dc80e922d5fba1f8596b01e0670021b6fdc5))
* **spaces:** Cua Spaces Local uses the bundle id com.trycua.spaces.macos.local ([#5884](https://github.com/trycua/cua/issues/5884)) ([152a565](https://github.com/trycua/cua/commit/152a5653b482cbfbd01520343d0f6243f1fca467))
* **spaces:** dogfooding polish (welcome copy first) ([#5893](https://github.com/trycua/cua/issues/5893)) ([928fe85](https://github.com/trycua/cua/commit/928fe850d48b3a9d591ba7b18e93fd4f8db239a1))
* **spacesd:** teleport lands a Chrome session in one profile and launches the guest's Chromium (CUA-2853) ([#6180](https://github.com/trycua/cua/issues/6180)) ([dbf08f7](https://github.com/trycua/cua/commit/dbf08f753422fad92a6eef0093dfe5a5dd95f1f7))
* **spaces:** honest numbers in a Space's resources dialog ([#6058](https://github.com/trycua/cua/issues/6058)) ([9c7d8b5](https://github.com/trycua/cua/commit/9c7d8b5c4a4e945f0c2c740166a02787b13ba03f))
* **spaces:** mesh reconnects back off with jitter instead of looping (CUA-2276) ([#5932](https://github.com/trycua/cua/issues/5932)) ([b126954](https://github.com/trycua/cua/commit/b12695426c82738c227a6f1d7116617c17dcad14))
* **spaces:** never show an empty Spaces page while computers are still answering ([#5905](https://github.com/trycua/cua/issues/5905)) ([a0f98b1](https://github.com/trycua/cua/commit/a0f98b1a35dcce9aac11653efab82a9972484aad))
* **spaces:** one teleport setup sheet and a profile picker (CUA-2855, CUA-2853) ([#6194](https://github.com/trycua/cua/issues/6194)) ([2d974f1](https://github.com/trycua/cua/commit/2d974f1843c7343a70affba9d21e7362979edec3))
* **spaces:** remove the job Spaces a daemon restart leaves behind ([#6244](https://github.com/trycua/cua/issues/6244)) ([d0739a8](https://github.com/trycua/cua/commit/d0739a8c3fe2f2445b6e953f847ecd0f1467c52e))
* **spaces:** retry 'too many requests' and say so in plain words (CUA-2275) ([#5929](https://github.com/trycua/cua/issues/5929)) ([c421b1c](https://github.com/trycua/cua/commit/c421b1caa948c3f54f72425d70c0891ac08074d0))
* **spaces:** show a machine's shared desktop in its Machines row instead of "No Spaces" ([#6084](https://github.com/trycua/cua/issues/6084)) ([d537387](https://github.com/trycua/cua/commit/d5373879e9e0baf5a63999ac4d26902340c0ce20))
* **spaces:** show running Spaces first in the notch, never cut them for stopped ones ([#6215](https://github.com/trycua/cua/issues/6215)) ([a68e2c9](https://github.com/trycua/cua/commit/a68e2c986eb29cf70c38dcde1f9fa961af3144e6))
* **spaces:** sign-in that never comes back offers a code (CUA-2291) ([#5950](https://github.com/trycua/cua/issues/5950)) ([3cc240d](https://github.com/trycua/cua/commit/3cc240d9f2f2c3aefc670fc20ee915f5ec96372b))
* **spaces:** signing in as another account recovers the daemon session, host registration and mesh key (CUA-2295) ([#5961](https://github.com/trycua/cua/issues/5961)) ([3c0c264](https://github.com/trycua/cua/commit/3c0c26456d176672b5ce6880e0f80eac3b51c00e))
* **spaces:** Start an agent here uses real harness ids, teleport honors --profile (CUA-2857, CUA-2853) ([#6178](https://github.com/trycua/cua/issues/6178)) ([23c168b](https://github.com/trycua/cua/commit/23c168b06aae11e7ab1ef2463e314e73d14323f7))
* **spaces:** stop re-attaching the Cua Volume of a Space that stopped on its own (CUA-1759) ([#5293](https://github.com/trycua/cua/issues/5293)) ([be8490a](https://github.com/trycua/cua/commit/be8490ae49383f66d22e164580d7b5ce2bb06ccf))
* **spaces:** stop the pool re-adding a direct host under a new name every 30 s ([#6206](https://github.com/trycua/cua/issues/6206)) ([cd395c3](https://github.com/trycua/cua/commit/cd395c30df3ce1b55c1198082fa1f3411fe945ca))
* **spaces:** tell a Windows PC without QEMU before a virtual computer create (CUA-2089) ([#5755](https://github.com/trycua/cua/issues/5755)) ([1b99a27](https://github.com/trycua/cua/commit/1b99a27ee41af5bc2d8d05d555c53992132d9a7e))
* **spaces:** tell VPN users how to keep their VPN on when it blocks a macOS Space ([#6262](https://github.com/trycua/cua/issues/6262)) ([29c1f75](https://github.com/trycua/cua/commit/29c1f756971f4f4d2276c8bacad8d309395705d9))
* **spaces:** the notch counts only running or starting Spaces and collapses at zero ([#5872](https://github.com/trycua/cua/issues/5872)) ([3a31781](https://github.com/trycua/cua/commit/3a317816793479208da4c7b138680f9a438de6d6))
* **teams:** say a device waits for approval instead of "still starting" (CUA-2835) ([#6168](https://github.com/trycua/cua/issues/6168)) ([8e314e4](https://github.com/trycua/cua/commit/8e314e40971804663868359c89cda7f7cfc80b65))
* **teleport:** push --url reads in the local daemon with Keyvault consent (CUA-2854) ([#6193](https://github.com/trycua/cua/issues/6193)) ([00d7a30](https://github.com/trycua/cua/commit/00d7a3015c0ce940cbeb68c663b47505f6c8c5a0))
* **teleport:** say what macOS permission is missing before a teleport fails (CUA-2854) ([#6183](https://github.com/trycua/cua/issues/6183)) ([f4c3516](https://github.com/trycua/cua/commit/f4c3516d6b9e67daf9577478ef1e49875184ec84))


### Performance Improvements

* **cua-mesh:** an offline or unresponsive computer no longer holds up the others ([#5907](https://github.com/trycua/cua/issues/5907)) ([3a4b0aa](https://github.com/trycua/cua/commit/3a4b0aa68fb9b434538961121332c446249180d9))
* **cua-spaces:** dial a slow computer once, not once a poll ([#5908](https://github.com/trycua/cua/issues/5908)) ([45a0cb1](https://github.com/trycua/cua/commit/45a0cb1106ef6a71181d7bad0d287d2c5d69960a))
* **spaces:** a Space starting or stopping on another computer shows within a second, pushed by the daemon ([#5915](https://github.com/trycua/cua/issues/5915)) ([74a6057](https://github.com/trycua/cua/commit/74a6057dba1bbb04ff624ef92685366307f79e2d))
* **spaces:** fill in the Agents page as Spaces answer, bound slow machines ([#6177](https://github.com/trycua/cua/issues/6177)) ([886179f](https://github.com/trycua/cua/commit/886179f87f2610d143de9e0a24012dbb80704126))
* **spaces:** reconnect to a Space's desktop in under a second (CUA-2850) ([#6176](https://github.com/trycua/cua/issues/6176)) ([8aa59c7](https://github.com/trycua/cua/commit/8aa59c7eb48b67c0cd8e363cbdef6a9219db9b4b))

## [0.9.0](https://github.com/trycua/cua/compare/cua-sdk-v0.8.0...cua-sdk-v0.9.0) (2026-10-24)


### Features

* **cua-home:** CuaChannel, the names that keep Cua Spaces Local apart from stable (CUA-1776) ([#5800](https://github.com/trycua/cua/issues/5800)) ([e896967](https://github.com/trycua/cua/commit/e896967501382d6dc26ef6d96282c0f8af882648))
* **spaces:** agent-first onboarding and a quieter Home ([#5869](https://github.com/trycua/cua/issues/5869)) ([be2dad3](https://github.com/trycua/cua/commit/be2dad3345b53b6195192505a63db0538fcc035d))


### Bug Fixes

* **cua-sdk:** ship the cua CLI as its own cua-cli wheel, guard wheel size ([#5852](https://github.com/trycua/cua/issues/5852)) ([63b54fd](https://github.com/trycua/cua/commit/63b54fd55ddb3769c41b043a364517d4f60eb30d))
* **cua-sdk:** strip release binaries and allow publishing without PyPI ([#5847](https://github.com/trycua/cua/issues/5847)) ([6883d6a](https://github.com/trycua/cua/commit/6883d6aadb983cb5295e6d7c06632a30e5a0c562))
* **cua:** guest volume paths are POSIX on every host; Windows test fixes ([#5860](https://github.com/trycua/cua/issues/5860)) ([7ce3324](https://github.com/trycua/cua/commit/7ce332441a1b07e797b6cc7c02fefecc938a9ea7))
* **spaces-app:** host setup follows CUA_ENV for the relay (CUA-1610) ([#5241](https://github.com/trycua/cua/issues/5241)) ([601963f](https://github.com/trycua/cua/commit/601963fc09589ca415b2eba56e194e173b44a0dd))

## [0.8.0](https://github.com/trycua/cua/compare/cua-sdk-v0.7.0...cua-sdk-v0.8.0) (2026-10-24)


### Features

* compat gateways for E2B and Daytona, Hetzner as your own cloud, the elastic pool, cua share and the public relay ([#5778](https://github.com/trycua/cua/issues/5778)) ([d4f3f80](https://github.com/trycua/cua/commit/d4f3f8063d7b30a3b3bda2b4c05c565a9dfcb460))
* **spaces-macos:** run the host service as the Cua Spaces app itself, one name in System Settings (CUA-1885) ([#5494](https://github.com/trycua/cua/issues/5494)) ([cd134c2](https://github.com/trycua/cua/commit/cd134c2431ee9c88118080b5a40a0b120eaaecd1))
* **spaces:** onboarding agents step: pick any agents or none, per computer, with Codex's ChatGPT sign-in (CUA-1995) ([#5707](https://github.com/trycua/cua/issues/5707)) ([4a44f4d](https://github.com/trycua/cua/commit/4a44f4d39677c2d906d588b5b205a85aa8353354))


### Bug Fixes

* **cua:** stabilize the known flaky release-gate tests ([#5538](https://github.com/trycua/cua/issues/5538)) ([c3b557e](https://github.com/trycua/cua/commit/c3b557e1dced1238bf5b479af876aad9ea409498))
* **spaces-macos:** newer-Cua note with a real action, shared desktop listed first, bundle new cua in Cua Spaces (CUA-1989) ([#5702](https://github.com/trycua/cua/issues/5702)) ([b131466](https://github.com/trycua/cua/commit/b131466103eccede0c65213a59ef2d082813fb9e))
* **spaces:** recognize configured Claude Code without PATH evidence ([#5749](https://github.com/trycua/cua/issues/5749)) ([4ecb58e](https://github.com/trycua/cua/commit/4ecb58e45b9a9af3e2235d44e2ac57c79d502a98))
* **spaces:** show every sign-in state, with a reason and Try again ([#5708](https://github.com/trycua/cua/issues/5708)) ([c2a21e7](https://github.com/trycua/cua/commit/c2a21e764e2cc8b3a0a187aa9ca7d688265fe389))
* **spaces:** this Mac's own desktop says why instead of loading forever (CUA-2072) ([#5735](https://github.com/trycua/cua/issues/5735)) ([eac64d7](https://github.com/trycua/cua/commit/eac64d72828a33c82be4068a7119edf1fa09d2a4))

## [0.7.0](https://github.com/trycua/cua/compare/cua-sdk-v0.6.0...cua-sdk-v0.7.0) (2026-10-21)


### Features

* **mesh:** the mesh is on by default for every client (CUA-1947) ([#5630](https://github.com/trycua/cua/issues/5630)) ([e5d09e4](https://github.com/trycua/cua/commit/e5d09e40291a080124da6469b3c7023e02e229fd))
* **sdk:** cua sb exec -i streams a command's stdio into a Space (CUA-1949) ([#5629](https://github.com/trycua/cua/issues/5629)) ([cd50985](https://github.com/trycua/cua/commit/cd509859675ec2e16ad8509eb484f846302ef0bc))


### Bug Fixes

* **sdk:** gate the Unix-only exec -i signal test, format test_compile_lane (CUA-1949) ([#5666](https://github.com/trycua/cua/issues/5666)) ([7b590f5](https://github.com/trycua/cua/commit/7b590f5bc98340432cf9d4b5ba753fc9a4dbf09d))
* **sdk:** scope the Duration import to the Unix-only exec -i test (CUA-1949) ([#5668](https://github.com/trycua/cua/issues/5668)) ([f8f1bc2](https://github.com/trycua/cua/commit/f8f1bc2ee9d4b7471867ca95d7227085e10c37a0))
* **sdk:** unused variable in exec -i on Windows, format the e2e (CUA-1949) ([#5662](https://github.com/trycua/cua/issues/5662)) ([d86b5a3](https://github.com/trycua/cua/commit/d86b5a309d8951f531ad5ab181a75bd29b1bd149))
* **telemetry:** Cua Cloud-ended creates report cloud_ended, not unsupported (CUA-1957) ([#5644](https://github.com/trycua/cua/issues/5644)) ([1516be7](https://github.com/trycua/cua/commit/1516be78c69c2924e779187d0c45804cb7f64ba1))
* **vmm:** retry a container image pull when the network drops (CUA-1957) ([#5646](https://github.com/trycua/cua/issues/5646)) ([af9a819](https://github.com/trycua/cua/commit/af9a81994ac77404fc75c8a035a936176953a161))

## [0.6.0](https://github.com/trycua/cua/compare/cua-sdk-v0.5.0...cua-sdk-v0.6.0) (2026-10-20)


### Features

* **cli:** cua sb info --connection prints a Space's spacesd URL and token (CUA-1902) ([#5551](https://github.com/trycua/cua/issues/5551)) ([b8c764e](https://github.com/trycua/cua/commit/b8c764e34e2f907f3cc0943fc4ad7c9bc630cd06))
* **cua-driver:** install the skill pack when setting up an agent, and add get_guide ([#5491](https://github.com/trycua/cua/issues/5491)) ([8637cae](https://github.com/trycua/cua/commit/8637cae79b3decfd8e9e43291a63ffab66bfb867))
* **sdk:** publish cua-sdk and the proto contract so you can build your own harness (CUA-1902) ([#5532](https://github.com/trycua/cua/issues/5532)) ([78175bd](https://github.com/trycua/cua/commit/78175bd5d425c4945df8887aa308bfafd682cd2b))
* **spaces:** "remote hours" everywhere users see it; self-hosting under Settings → Advanced ([#5461](https://github.com/trycua/cua/issues/5461)) ([b9f1874](https://github.com/trycua/cua/commit/b9f1874ba871a13b9e8efc772cb39472a9b0dd58))
* **spaces:** core returns message codes for teleport opt-ins (CUA-1928) ([#5599](https://github.com/trycua/cua/issues/5599)) ([12720d6](https://github.com/trycua/cua/commit/12720d6ab44e99550728d3b54500004b85183046))
* **spaces:** core returns message codes for the sidebar (CUA-1928) ([#5608](https://github.com/trycua/cua/issues/5608)) ([4cddeec](https://github.com/trycua/cua/commit/4cddeec8308871eedb0f26e57f76f3fff065505c))
* **spaces:** each computer's issues on the Machines page from its own health checks, cua doctor --machine (CUA-1820) ([#5379](https://github.com/trycua/cua/issues/5379)) ([904436a](https://github.com/trycua/cua/commit/904436adc45435959566f911290d9e56dd79c516))
* **spaces:** one first run everywhere: connect your agent, then This Mac is your first Space (0.10.0) ([#5462](https://github.com/trycua/cua/issues/5462)) ([c4b4b09](https://github.com/trycua/cua/commit/c4b4b0922f7f0c4d87982a972eea0a0c073e5883))
* **spaces:** preflight checks before creating a local Space (CUA-1916) ([#5553](https://github.com/trycua/cua/issues/5553)) ([7bfb8e1](https://github.com/trycua/cua/commit/7bfb8e17e5a1baecf43a5682835821f7dbc1cd47))
* **spaces:** resources view, daemon resource sampler, relay summaries, CLI columns and SDK resources API (CUA-1880) ([#5469](https://github.com/trycua/cua/issues/5469)) ([5380f80](https://github.com/trycua/cua/commit/5380f800502440243ec6db76e99f731b0e853b29))
* **spaces:** Run an agent here when the first Space is ready, teleport explainer, Skip on first run (CUA-1915, CUA-1917) ([#5550](https://github.com/trycua/cua/issues/5550)) ([5e6b6a3](https://github.com/trycua/cua/commit/5e6b6a3840b5a3950487ab17b7ec921882f3e0f3))
* **spaces:** second-agent and risky-action prompts for This Mac ([#5459](https://github.com/trycua/cua/issues/5459)) ([41648bc](https://github.com/trycua/cua/commit/41648bc84e65d21223db86e01075740e74480f06))
* **telemetry:** installer funnel events and an agent-used-a-Space event (CUA-1881) ([#5457](https://github.com/trycua/cua/issues/5457)) ([ba3e14f](https://github.com/trycua/cua/commit/ba3e14fd8beb441c532bf75e3ef84c29d454213c))
* **telemetry:** link signed-in usage data to an opaque account id, off until the policy is published (CUA-1881) ([#5472](https://github.com/trycua/cua/issues/5472)) ([911fc16](https://github.com/trycua/cua/commit/911fc16042b2f7327947f47dd935095e174e6b1c))
* **telemetry:** ui_locale on cua_app_active (CUA-1928) ([#5569](https://github.com/trycua/cua/issues/5569)) ([e4b0baa](https://github.com/trycua/cua/commit/e4b0baaf5f3c91cd0da739e91a76a866550812be))


### Bug Fixes

* **cua-cli:** treat provisionable Mac engines as usable in runtime checks ([b31ff43](https://github.com/trycua/cua/commit/b31ff4332cbd547dcbc7d5d6f3d3a4ae0dc7ad46))
* **cua-driver:** fix Windows selected-browser launch guidance ([50313e7](https://github.com/trycua/cua/commit/50313e7a7475846a459048b89758e6d0bc14df6d))
* **cua-driver:** launch the installed app by path, stop daemons from any copy, drop extra copies ([#5471](https://github.com/trycua/cua/issues/5471)) ([41eee2f](https://github.com/trycua/cua/commit/41eee2fb91c20a77a9e55e4f013fc968081ad74c))
* **cua-spaces:** teleport_app moves only the selected items ([#5504](https://github.com/trycua/cua/issues/5504)) ([d247bf3](https://github.com/trycua/cua/commit/d247bf36adb77f9b76bac43f6295defa2a8769bc))
* **sdk:** delete the Fleet SDK, pools and claims from the Rust SDK, cua-sandbox, Cua Bench and the apps (CUA-1836) ([#5488](https://github.com/trycua/cua/issues/5488)) ([348c47c](https://github.com/trycua/cua/commit/348c47cc30b1d222844480838ccc4acf53f7a511))
* **security:** distrust the compromised eMudhra intermediates in every Cua client (CUA-1948) ([#5622](https://github.com/trycua/cua/issues/5622)) ([149ea51](https://github.com/trycua/cua/commit/149ea51c613cc840c3760dec822c57b7e65df05a))
* **spaces:** honest Done screen that sees the CLI and sign-in you already have (CUA-1862) ([#5447](https://github.com/trycua/cua/issues/5447)) ([bea1cfd](https://github.com/trycua/cua/commit/bea1cfd3f55b36af6f1d3d290e67d316dfecf5ff))
* **spaces:** Linux Share in remote desktops asks for the password, says what to do when it cannot, and cua_share says why it failed (CUA-1725, CUA-1855) ([#5273](https://github.com/trycua/cua/issues/5273)) ([522e032](https://github.com/trycua/cua/commit/522e032fb3ac340aca1f0e1301413d7f08839e31))
* **spaces:** plain plan errors and a way to upgrade when adding a team computer ([#5217](https://github.com/trycua/cua/issues/5217)) ([db87d66](https://github.com/trycua/cua/commit/db87d6676d820da152291072df3715c05a0d7e62))
* **spaces:** say computer instead of machine (CUA-1863) ([#5508](https://github.com/trycua/cua/issues/5508)) ([5cbe31c](https://github.com/trycua/cua/commit/5cbe31c7109fa70eb596b6bde3b5964449e8676e))

## [0.5.0](https://github.com/trycua/cua/compare/cua-sdk-v0.4.1...cua-sdk-v0.5.0) (2026-10-19)


### ⚠ BREAKING CHANGES

* **cua-driver:** publish Vertex-compatible tool input schemas ([#4888](https://github.com/trycua/cua/issues/4888))

### Features

* **cli:** let cua do target relay Spaces ([#4797](https://github.com/trycua/cua/issues/4797)) ([ad563fe](https://github.com/trycua/cua/commit/ad563fef24973df11f9186f6bb8205cf91f69ebe))
* **cua-driver:** attach to an existing Chrome profile in the background when Chrome is on another Space (macOS) ([#5052](https://github.com/trycua/cua/issues/5052)) ([10c5d3f](https://github.com/trycua/cua/commit/10c5d3f3d40f96009ac542fd3725b832b2ff7a36))
* **cua-driver:** six agent cursor motion styles ([#4659](https://github.com/trycua/cua/issues/4659)) ([5e5370f](https://github.com/trycua/cua/commit/5e5370f7c9a57e9540eadc17c19b5bfeca0d9d91))
* **cua:** add a machine with a one-time pairing code (cua host setup --pair, installers --pair) (CUA-1358) ([#5003](https://github.com/trycua/cua/issues/5003)) ([2a5a7ca](https://github.com/trycua/cua/commit/2a5a7caacd323f0e39b94c4c607d189374a89718))
* **cua:** CUA_ENV=staging targets the Cua staging deployment (CUA-1395) ([#5013](https://github.com/trycua/cua/issues/5013)) ([72f329d](https://github.com/trycua/cua/commit/72f329d85246c42458b900d6b21b8cd34b830d05))
* **spaces-macos:** Machines page, Get started checklist, ⌘K palette, ⌘1-4 (CUA-1412) ([#5035](https://github.com/trycua/cua/issues/5035)) ([5b4a16a](https://github.com/trycua/cua/commit/5b4a16a522c71a3d154cea251b87225750a17fdc))
* **spaces-web:** Spaces filter box, ⌘K machine keywords, power errors on tiles ([#5101](https://github.com/trycua/cua/issues/5101)) ([1ec1c09](https://github.com/trycua/cua/commit/1ec1c09bd2ced296024373826b551841fe7c0411))
* **spaces:** empty home with one-click Linux and macOS create ([#4870](https://github.com/trycua/cua/issues/4870)) ([2e4736b](https://github.com/trycua/cua/commit/2e4736b3ebff61ef99e8c0c74270b5cd75894643))
* **spaces:** end-to-end encrypted connections between your machines, an opt-in beta (CUA-1505) ([#5094](https://github.com/trycua/cua/issues/5094)) ([ae2c117](https://github.com/trycua/cua/commit/ae2c117cd96673bb2dc0c2b3bff023ad70586b92))
* **spaces:** getting-started checklist in the shared web UI (CUA-1359) ([#4999](https://github.com/trycua/cua/issues/4999)) ([9ad6a39](https://github.com/trycua/cua/commit/9ad6a396cd1961827b0ddb89a5a56f3324ee68d3))
* **spaces:** new shared UI — React web UI in the Mac app and an Electron app (preview) ([#4893](https://github.com/trycua/cua/issues/4893)) ([7cc4bd0](https://github.com/trycua/cua/commit/7cc4bd0bfc3ce1a3246ae47fe02948dc9f64f010))
* **spaces:** New UI on by default for Beta (0.8.1), saved only as an explicit choice (CUA-1514) ([#5108](https://github.com/trycua/cua/issues/5108)) ([3eb7c09](https://github.com/trycua/cua/commit/3eb7c09ce3cd343cf4e1d5b2dba7ce49c6e47989))
* **spaces:** real Teams screen, api.cua.ai and app.cua.ai (0.8.1) ([#5113](https://github.com/trycua/cua/issues/5113)) ([8c02482](https://github.com/trycua/cua/commit/8c02482e3d10e67f1b7a084aa83ecb5b4eae03c4))
* **spaces:** relay allowance usage and upgrade notice in the app and CLI (CUA-1360) ([#5002](https://github.com/trycua/cua/issues/5002)) ([c9a6079](https://github.com/trycua/cua/commit/c9a607993875d341f70124c7d7f4398297317016))
* **spaces:** relay usage row and allowance notice on the Mac app (CUA-1410) ([#5034](https://github.com/trycua/cua/issues/5034)) ([a329fcf](https://github.com/trycua/cua/commit/a329fcf435191655a8dc8271c0df9ea824c2b564))
* **spaces:** T3-style in-app updates on macOS, Windows and Linux (CUA-1780) ([#5326](https://github.com/trycua/cua/issues/5326)) ([a6de100](https://github.com/trycua/cua/commit/a6de100971b217395cad6445f5ec547cdef5c3e8))
* **spaces:** Teams on by default, CUA_EXPERIMENTAL_TEAMS=0 as kill switch ([#5142](https://github.com/trycua/cua/issues/5142)) ([e0a49bc](https://github.com/trycua/cua/commit/e0a49bcc392460fc815093895d6b26e34ba1a1b0))


### Bug Fixes

* **cli:** fail fast on a daemon share without a terminal; test shared relay Spaces ([#5017](https://github.com/trycua/cua/issues/5017)) ([5c74ac3](https://github.com/trycua/cua/commit/5c74ac36b357c7413e9c256fb3c51ad0b478481c))
* **cli:** unselect a direct cua do target that stops answering ([#4868](https://github.com/trycua/cua/issues/4868)) ([97ef165](https://github.com/trycua/cua/commit/97ef165a7b5024087861879ff3b43d96f309e7b7)), closes [#4788](https://github.com/trycua/cua/issues/4788)
* **cua mcp:** act as a named agent so Spaces draw its cursor (CUA-1750) ([#5290](https://github.com/trycua/cua/issues/5290)) ([afed1fc](https://github.com/trycua/cua/commit/afed1fcbba64acadcc154b8d5d377549ae62bc7e))
* **cua-agent-setup:** run Claude Code's own exe on Windows, hide the console (CUA-1703) ([#5261](https://github.com/trycua/cua/issues/5261)) ([850e4d7](https://github.com/trycua/cua/commit/850e4d7e982e8315e352b74a56df30d6bebd5c01))
* **cua-auth:** keep the sign-in under ai.cua.session and move it from run.cua.ai (CUA-1877) ([#5436](https://github.com/trycua/cua/issues/5436)) ([7eb732a](https://github.com/trycua/cua/commit/7eb732acd3643741c6c13ccbe41f79124fb7fcc5))
* **cua-auth:** never wait on a macOS keychain prompt without a terminal ([#5427](https://github.com/trycua/cua/issues/5427)) ([04f75fa](https://github.com/trycua/cua/commit/04f75fa0d34c842e6e204ff69670ae49a397640e))
* **cua-cli:** gate agents_login Pty::output to Unix so Windows clippy passes ([#5449](https://github.com/trycua/cua/issues/5449)) ([eb679b9](https://github.com/trycua/cua/commit/eb679b9e021146c5d948e58b8422e6b0589cf3b1))
* **cua-cli:** make cloud providers an opt-in byoc feature ([#4969](https://github.com/trycua/cua/issues/4969)) ([fa8c81d](https://github.com/trycua/cua/commit/fa8c81de38c587f9d18ffde5daeea40f26dce69a))
* **cua-cli:** never take a stray key or end of input as the answer to the agents question (CUA-1862) ([#5435](https://github.com/trycua/cua/issues/5435)) ([5df19ea](https://github.com/trycua/cua/commit/5df19ea9ba78a4aa0a396c682685c69ae1eca51a))
* **cua-cli:** open the sign-in URL on Windows without cmd.exe (CUA-1701) ([#5260](https://github.com/trycua/cua/issues/5260)) ([c6fed85](https://github.com/trycua/cua/commit/c6fed85957547ca4c5aef8cccd755ff7c11cf9e3))
* **cua-daemon:** compile without the client feature ([#4937](https://github.com/trycua/cua/issues/4937)) ([ac967b9](https://github.com/trycua/cua/commit/ac967b9006aafa10870aadb5a645b038cba9721a))
* **cua-daemon:** replace another app's daemon whose executable is gone or replaced ([#4942](https://github.com/trycua/cua/issues/4942)) ([d7a713c](https://github.com/trycua/cua/commit/d7a713c0338d78bf3dcbe997e911fa0a0d34d8e1))
* **cua-daemon:** stop the setup tests running the real Lume installer ([#5428](https://github.com/trycua/cua/issues/5428)) ([044ed87](https://github.com/trycua/cua/commit/044ed871aa2df4dd54e56575efcc66fe9d245043))
* **cua-driver:** background browser clicks reach pointer-driven rows ([#5110](https://github.com/trycua/cua/issues/5110)) ([a7c4a0e](https://github.com/trycua/cua/commit/a7c4a0ea5e197fdfb422fa07a53649419296e842))
* **cua-driver:** publish Vertex-compatible tool input schemas ([#4888](https://github.com/trycua/cua/issues/4888)) ([9f78f0e](https://github.com/trycua/cua/commit/9f78f0e4f598866f210f069e7e66b27a19c661f7))
* **cua-driver:** refuse background existing-profile attach on macOS instead of bringing Chrome forward ([#5007](https://github.com/trycua/cua/issues/5007)) ([e1a6396](https://github.com/trycua/cua/commit/e1a6396b42a0f0dae992a79560522aefbd53cf8c))
* **cua-host:** Windows unattended access without admin rights (CUA-1702) ([#5262](https://github.com/trycua/cua/issues/5262)) ([7f7114c](https://github.com/trycua/cua/commit/7f7114caa84003d0392fc5a19012d3496783e91c))
* **cua-sdk:** confirm daemon exit before replacement ([#5086](https://github.com/trycua/cua/issues/5086)) ([97fea58](https://github.com/trycua/cua/commit/97fea581e214dbec0a80132945886409aa5c3874))
* **cua-spaces-macos:** ask before installing cua and adding it to PATH ([#5039](https://github.com/trycua/cua/issues/5039)) ([80ae9a4](https://github.com/trycua/cua/commit/80ae9a47ad9998a819bd5636b84e7eccb4a15841))
* **cua-spaces:** a brief relay outage no longer flashes "Could not refresh Spaces" (CUA-1770) ([#5315](https://github.com/trycua/cua/issues/5315)) ([84a55c2](https://github.com/trycua/cua/commit/84a55c29d4838bd9ab831e3b2629a335a17ae90e))
* **cua-spacesd:** stream 6K displays and carry tool results over 4 MiB ([#4850](https://github.com/trycua/cua/issues/4850)) ([a88f100](https://github.com/trycua/cua/commit/a88f100b428a3eb9a73bd60757540d6ecd1fd00f)), closes [#4623](https://github.com/trycua/cua/issues/4623)
* **cua-spaces:** fail a macOS create within seconds when its image download stops ([#5214](https://github.com/trycua/cua/issues/5214)) ([0bd9d11](https://github.com/trycua/cua/commit/0bd9d113fe84640c723a0c170480d08186f5db58))
* **cua-spaces:** keep a create on another machine alive while it downloads (CUA-1760) ([#5295](https://github.com/trycua/cua/issues/5295)) ([4fe8c46](https://github.com/trycua/cua/commit/4fe8c461f600e827b9e4418a1332e7536a083ca1))
* **cua-spaces:** name a local Space what it was created as ([#4849](https://github.com/trycua/cua/issues/4849)) ([b0a6348](https://github.com/trycua/cua/commit/b0a6348133a34b3d158eae38d06a606215eec6df)), closes [#4707](https://github.com/trycua/cua/issues/4707)
* **cua-spaces:** onboarding This machine Continue button, launch at login default, static prompts ([#5317](https://github.com/trycua/cua/issues/5317)) ([861c4b0](https://github.com/trycua/cua/commit/861c4b0f9e74fc51935333692374b8bb4d8618da))
* **cua-spaces:** report missing Spaces in share queries ([#4730](https://github.com/trycua/cua/issues/4730)) ([149b35c](https://github.com/trycua/cua/commit/149b35cc3298cad93644619c1dbf5e67c827d560)), closes [#4706](https://github.com/trycua/cua/issues/4706)
* **cua-spaces:** show a create's real stages and download progress, also on another machine ([#5198](https://github.com/trycua/cua/issues/5198)) ([13facff](https://github.com/trycua/cua/commit/13facfffdd95927ebac4218f10b8275d69f40759))
* **cua-spaces:** typed resource values, the generated Space name, and picking saved passwords ([#5205](https://github.com/trycua/cua/issues/5205)) ([a14eadd](https://github.com/trycua/cua/commit/a14eadd3b8a563dc4b73d58ff07cd4a2df1a9dc1))
* **cua-vmm:** detect live processes on Windows in pid_alive ([#4845](https://github.com/trycua/cua/issues/4845)) ([43e4c42](https://github.com/trycua/cua/commit/43e4c42ed3cfc3af1a31015715d6429cc47976a1)), closes [#4756](https://github.com/trycua/cua/issues/4756)
* **cua-vmm:** explain KVM fallback and refuse unusable /dev/kvm for native guests ([#4971](https://github.com/trycua/cua/issues/4971)) ([e9dc657](https://github.com/trycua/cua/commit/e9dc65780bdbf6e68d42aafa959c1925dbba2a56))
* **cua-vmm:** make /dev/kvm usable in cua runtime setup qemu ([8f9a41d](https://github.com/trycua/cua/commit/8f9a41d1fc5ca2a53232cba241a9f2912a761644))
* **cua-vmm:** refresh apt before installing QEMU and print the plan that runs ([#4972](https://github.com/trycua/cua/issues/4972)) ([8ac7727](https://github.com/trycua/cua/commit/8ac7727281ec72b76258ce0821ecb43359690768))
* **cua-vmm:** reserve overlay-sized space for QEMU creates and check it before pulling ([#5042](https://github.com/trycua/cua/issues/5042)) ([40f82b4](https://github.com/trycua/cua/commit/40f82b4b61d3d2fc00c38e7be457140c6b981d87))
* **cua:** CUA_ENV=staging signs in at auth.staging.cua.ai (CUA-1522) ([#5107](https://github.com/trycua/cua/issues/5107)) ([c2a16d3](https://github.com/trycua/cua/commit/c2a16d3b27cbf18beb396fc86284b87d1b9449c9))
* **cua:** end an old cua daemon that never exits after an app update ([#5191](https://github.com/trycua/cua/issues/5191)) ([7bdb2a2](https://github.com/trycua/cua/commit/7bdb2a2fed02c77f50fc01942249ee3002af84a5))
* **cua:** open a direct Space added by address with its registered token ([#5077](https://github.com/trycua/cua/issues/5077)) ([c543782](https://github.com/trycua/cua/commit/c54378228377c5792c9f70e414121fbf0a810ab8))
* **cua:** split create runtime errors by cause; actionable engine and cloud hints ([#5000](https://github.com/trycua/cua/issues/5000)) ([43a76de](https://github.com/trycua/cua/commit/43a76de6f8dea32b7f76a5b0b47e33303b0c405f))
* **cua:** support host-only sign-in from a remote machine ([#4675](https://github.com/trycua/cua/issues/4675)) ([ea763a1](https://github.com/trycua/cua/commit/ea763a110ff967e8caaea4ff551b1b083d113849))
* **daemon:** run bare images on QEMU when no container engine is installed ([#5022](https://github.com/trycua/cua/issues/5022)) ([dfb4901](https://github.com/trycua/cua/commit/dfb49015a741851c99f2c4ab3b726cf599629b68))
* **keyvault:** delete items whose delivery target or import is gone ([#4889](https://github.com/trycua/cua/issues/4889)) ([cf1217c](https://github.com/trycua/cua/commit/cf1217ce90092f1409b195d951cf2bb40be3cbba)), closes [#4887](https://github.com/trycua/cua/issues/4887)
* **sandbox:** name a Local Network block when a resumed Space waits for its services (CUA-1807) ([#5363](https://github.com/trycua/cua/issues/5363)) ([3bfb1d1](https://github.com/trycua/cua/commit/3bfb1d1d146408a628345af7d23b6b16648dd316))
* **sandbox:** report the live status of local VMs in sandbox ls ([#4657](https://github.com/trycua/cua/issues/4657)) ([9db2208](https://github.com/trycua/cua/commit/9db2208f942460445c0f5b589f6862b91ebf09a6))
* **sdk:** honor HTTP proxies for controller RPC ([#4795](https://github.com/trycua/cua/issues/4795)) ([23e23d4](https://github.com/trycua/cua/commit/23e23d4cc321b1e64f5832d44a150667ff0d5c04))
* **spaces:** boot local Windows VMs from AHCI like the image build ([#4851](https://github.com/trycua/cua/issues/4851)) ([7d0354f](https://github.com/trycua/cua/commit/7d0354fdfbe4ad8135ad8c4e7f9d0755f72bf3d8)), closes [#4777](https://github.com/trycua/cua/issues/4777)
* **spaces:** drop the last run.cua.ai billing link from the Swift fixture ([8c02482](https://github.com/trycua/cua/commit/8c02482e3d10e67f1b7a084aa83ecb5b4eae03c4))
* **spaces:** GPU acceleration works for a macOS Space created from the app (CUA-1778) ([#5328](https://github.com/trycua/cua/issues/5328)) ([384077f](https://github.com/trycua/cua/commit/384077f579b2229c428b16ddd2f0c2eb3ea33906))
* **spaces:** leave the machines that provide Spaces out of the menu bar count ([#5050](https://github.com/trycua/cua/issues/5050)) ([97b2394](https://github.com/trycua/cua/commit/97b2394fc1173588e04af6901385a167d7f89029))
* **spaces:** let Linux Spaces use the Mac's memory instead of a fixed 4 GiB runtime (CUA-1759) ([#5298](https://github.com/trycua/cua/issues/5298)) ([57af836](https://github.com/trycua/cua/commit/57af836ee0e8aca4ee39c258a658c47d9ade5824))
* **spaces:** list only Spaces in the notch, never the machines that provide them ([#5190](https://github.com/trycua/cua/issues/5190)) ([1ed129f](https://github.com/trycua/cua/commit/1ed129f64eceaa97cb9f0a082d91512f58f523a7))
* **spaces:** make the Ubuntu .deb removable and close the Linux gaps (CUA-1521, CUA-1524, CUA-1530) ([#5104](https://github.com/trycua/cua/issues/5104)) ([b1ec651](https://github.com/trycua/cua/commit/b1ec651278660affe5f43223d3faa3c587c26acc))
* **spaces:** mount a Space's Cua Volume again once it is back, instead of saying its cua-spacesd predates the volume (CUA-1759) ([#5300](https://github.com/trycua/cua/issues/5300)) ([2fa609c](https://github.com/trycua/cua/commit/2fa609c12a65daf5f99c605f90d48ed549a3f72e))
* **spaces:** name the app blocked from the Local Network in cua doctor, the daemon log and Turn on (CUA-1819) ([#5378](https://github.com/trycua/cua/issues/5378)) ([075add5](https://github.com/trycua/cua/commit/075add55cf938f4e351b74539efa18d4976696ae))
* **spaces:** name why a Space create failed, and wait for Local Network access on macOS (CUA-1368) ([#4998](https://github.com/trycua/cua/issues/4998)) ([cd07939](https://github.com/trycua/cua/commit/cd07939d962de8be30f053ad21f2e97971ca3429))
* **spaces:** one machine state in both UIs, from the core (CUA-1617) ([#5188](https://github.com/trycua/cua/issues/5188)) ([f820274](https://github.com/trycua/cua/commit/f8202745a66a844bbafc4811878f3a43da0c36fb))
* **spaces:** one owner for relay machine state ([9994fc2](https://github.com/trycua/cua/commit/9994fc2e41a87808514cdaa0b62f9e20bfc235db)), closes [#4784](https://github.com/trycua/cua/issues/4784)
* **spaces:** one-time migration turns Space sharing on for 0.9.0 settings (CUA-1668) ([#5225](https://github.com/trycua/cua/issues/5225)) ([749636a](https://github.com/trycua/cua/commit/749636a5df27e773aaeee03baf083e9761a7f99d))
* **spaces:** prefill the computer name and explain host setup in plain words (CUA-1862) ([#5440](https://github.com/trycua/cua/issues/5440)) ([9215d41](https://github.com/trycua/cua/commit/9215d41ae20f92e80fdd867f5ca07ca2d36e6137))
* **spaces:** preserve live OS metadata and show unknown honestly ([#4671](https://github.com/trycua/cua/issues/4671)) ([f25fe36](https://github.com/trycua/cua/commit/f25fe3691e651cc8ac6adf92931940ed25d9a6bb))
* **spaces:** rc.2 smoke fixes: Continue on This machine, example prompts, update defaults, plain errors (CUA-1816) ([#5367](https://github.com/trycua/cua/issues/5367)) ([9fd19f3](https://github.com/trycua/cua/commit/9fd19f31db4d05196e7ea2775063bb2b1322b607))
* **spaces:** reach a macOS Space again after lume serve exits ([#4661](https://github.com/trycua/cua/issues/4661)) ([bba73a6](https://github.com/trycua/cua/commit/bba73a6e51339567819120f91f1c7c65fce0d999))
* **spaces:** refuse a Windows VM create without QEMU before the 6 GB pull (CUA-1761) ([#5294](https://github.com/trycua/cua/issues/5294)) ([e16a462](https://github.com/trycua/cua/commit/e16a462d854bb78079ea4d8679b20b5e2c68d9b2))
* **spaces:** register gVisor with --allow-suid so the Space user can sudo and mount FUSE ([#4852](https://github.com/trycua/cua/issues/4852)) ([cacc440](https://github.com/trycua/cua/commit/cacc4409baedd1693017029a4876e4109a126e06)), closes [#4667](https://github.com/trycua/cua/issues/4667)
* **spaces:** renew rejected device sessions during discovery ([#4780](https://github.com/trycua/cua/issues/4780)) ([12af913](https://github.com/trycua/cua/commit/12af9135471d03d96863a910f9020b2845d67a21))
* **spaces:** report directory refresh failures ([#4716](https://github.com/trycua/cua/issues/4716)) ([1f96a4b](https://github.com/trycua/cua/commit/1f96a4bf0e3f02dcf79ab83d78a4fc9c017d24ff))
* **spaces:** same checklist count and every machine in every UI ([#5106](https://github.com/trycua/cua/issues/5106)) ([ff6079b](https://github.com/trycua/cua/commit/ff6079bef5b6089a5ef649c9447e441c72c9519b))
* **spaces:** say why a Space stopped on its own (out of memory) (CUA-1759) ([#5303](https://github.com/trycua/cua/issues/5303)) ([9737d6f](https://github.com/trycua/cua/commit/9737d6f22bad592038335fd156d1e02766fe768b))
* **spaces:** shorten the macOS team-share refusal message ([#5056](https://github.com/trycua/cua/issues/5056)) ([1c985c2](https://github.com/trycua/cua/commit/1c985c2dee92e0f23d4a5f348bdd2ec14ddf30cd))
* **spaces:** show the runtime-inclusive Linux disk footprint ([#5038](https://github.com/trycua/cua/issues/5038)) ([a3f9a25](https://github.com/trycua/cua/commit/a3f9a2595f5358b78d3ba03a7657ac127ef43f2e))
* **spaces:** Teams clients use Keycloak orgs via the Spaces API ([#5157](https://github.com/trycua/cua/issues/5157)) ([49a89ff](https://github.com/trycua/cua/commit/49a89ff38a06e5b17413d52d2cf6534a13cdba7f))
* **spaces:** teleport refusal wording, picker title after Back, Status of an unreachable Space ([#5103](https://github.com/trycua/cua/issues/5103)) ([154f225](https://github.com/trycua/cua/commit/154f225f54670d7e50def027616f324cafa82498))
* **spaces:** Teleport's review says what happens for "Just the app" (CUA-1616) ([#5187](https://github.com/trycua/cua/issues/5187)) ([a8d9f38](https://github.com/trycua/cua/commit/a8d9f38ff49f5f0ed8c5fd9681945f3aa97491ae))
* **spaces:** turn Space sharing on by default ([#5218](https://github.com/trycua/cua/issues/5218)) ([8049050](https://github.com/trycua/cua/commit/8049050559f77647f08c78fc276a70f19a660a7f))
* **spaces:** Upgrade falls back to the account app's billing page (CUA-1515) ([#5128](https://github.com/trycua/cua/issues/5128)) ([4b37441](https://github.com/trycua/cua/commit/4b37441420ca4c5fe09ac4fee575e9db221b410b))
* **spaces:** Windows Space image pull continues after a broken download (CUA-1856) ([#5408](https://github.com/trycua/cua/issues/5408)) ([15ac317](https://github.com/trycua/cua/commit/15ac317bf21dc148488636825f7641eb9ac9f14f))
* stop Cua Cloud (on="cloud") with a clear "Cua Cloud has ended" error (CUA-1854) ([#5415](https://github.com/trycua/cua/issues/5415)) ([5d78ec8](https://github.com/trycua/cua/commit/5d78ec8b7705d942a3d260b276bcce76614a634c))
* **vmm:** install ssh-keygen with cua runtime setup qemu ([#5020](https://github.com/trycua/cua/issues/5020)) ([88aff7e](https://github.com/trycua/cua/commit/88aff7e5424e9ed45b93ded85eb4111472ca5190))
* **vmm:** report QEMU's exit instead of a QMP timeout when it dies during launch ([#5021](https://github.com/trycua/cua/issues/5021)) ([beb2174](https://github.com/trycua/cua/commit/beb217484ab3c5372800d6b8f9a4ecf495bd6735))
* **windows:** uninstall and host remove leave no driver or driver.log behind (CUA-1749) ([#5289](https://github.com/trycua/cua/issues/5289)) ([0b5bf47](https://github.com/trycua/cua/commit/0b5bf4704caf3497d0f8523b08533dc89e593b7d))

## [0.4.1](https://github.com/trycua/cua/compare/cua-sdk-v0.4.0...cua-sdk-v0.4.1) (2026-10-05)


### Bug Fixes

* **auth:** single-flight token refresh across processes and keep sessions alive ([#4633](https://github.com/trycua/cua/issues/4633)) ([bc3a0f0](https://github.com/trycua/cua/commit/bc3a0f074b6f9dcfb5200586224d300fd8a26afa))

## [0.4.0](https://github.com/trycua/cua/compare/cua-sdk-v0.3.1...cua-sdk-v0.4.0) (2026-10-05)


### Features

* **spaces:** expose a Space's authenticated spacesd client ([#4592](https://github.com/trycua/cua/issues/4592)) ([1f9a627](https://github.com/trycua/cua/commit/1f9a627557859a5a9ea417c54340120ce9e8eb36))


### Bug Fixes

* **cua-driver:** refuse set_value on Finder's Get Info Name field ([#4614](https://github.com/trycua/cua/issues/4614)) ([f8c292a](https://github.com/trycua/cua/commit/f8c292a95135d7c87d1f426bad3afa271a598f80)), closes [#4577](https://github.com/trycua/cua/issues/4577)
* **cua-sdk:** identify the serving daemon during overlays ([ecdd366](https://github.com/trycua/cua/commit/ecdd3669e38a5db0b491599609d41f8139a4d19c))
* lock the cua SDK checkout at 0.3.1 ([#4593](https://github.com/trycua/cua/issues/4593)) ([fcb386f](https://github.com/trycua/cua/commit/fcb386f4f958d1357af31ccb0056376f06d9db37))
* preserve borrowed sandboxes and remove speculative cleanup ([a597517](https://github.com/trycua/cua/commit/a597517d8077575050f40eaf31b575b868aed04f))
* **spaces-macos:** list relay machines after an update that misses the daemon handoff ([#4625](https://github.com/trycua/cua/issues/4625)) ([b05ce71](https://github.com/trycua/cua/commit/b05ce7166fb953fe69b157e66ae27e6d637d2e03))
* **spaces:** don't count the image pull against the macOS readiness timeout ([#4622](https://github.com/trycua/cua/issues/4622)) ([033b980](https://github.com/trycua/cua/commit/033b980cd2d1ed744309843cfa8fe3c18ca368e6))

## [0.3.1](https://github.com/trycua/cua/compare/cua-sdk-v0.3.0...cua-sdk-v0.3.1) (2026-10-03)


### Bug Fixes

* **cua-spacesd:** let an image mark features not applicable; bench images skip volume.mount ([#4568](https://github.com/trycua/cua/issues/4568)) ([fe6d89d](https://github.com/trycua/cua/commit/fe6d89d8049d61e4beab66dbeabc176c216e114f))
* **spaces-macos:** pause relay sharing while signed out; allow both settings off ([#4570](https://github.com/trycua/cua/issues/4570)) ([9206f15](https://github.com/trycua/cua/commit/9206f15d4b7c6887271e0219609b1a78bc48b04d))
* **spaces:** classify host access by route; collapse and page the This machine log ([#4540](https://github.com/trycua/cua/issues/4540)) ([ab8239a](https://github.com/trycua/cua/commit/ab8239a076c5681f8e8a51902d2ed2b38b531433))

## [0.3.0](https://github.com/trycua/cua/compare/cua-sdk-v0.2.0...cua-sdk-v0.3.0) (2026-10-03)


### Features

* **cua-driver:** let embedding hosts set the macOS key gap ([#3489](https://github.com/trycua/cua/issues/3489)) ([310cdfd](https://github.com/trycua/cua/commit/310cdfd589631bba98444d1e4e77ed03269e0d80))
* **keyvault:** per-app secret items with unattended locks, search and per-domain review ([#4444](https://github.com/trycua/cua/issues/4444)) ([7f1a03f](https://github.com/trycua/cua/commit/7f1a03fbc3f231b9cbd0ad99863c41bcf3c12bd0))
* **keyvault:** Windows DPAPI, Firefox and Electron secret items ([#4463](https://github.com/trycua/cua/issues/4463)) ([cb685fa](https://github.com/trycua/cua/commit/cb685fad7aef1df6a35ffec653295a0cea4daee6))
* merge updated sdk from cua-staging ([#4397](https://github.com/trycua/cua/issues/4397)) ([9166817](https://github.com/trycua/cua/commit/9166817485ae53f3966935c13878a8196d79a399))
* **spaces-macos:** a built-in gVisor Linux runtime, so Linux Spaces need no Docker on a Mac ([#4493](https://github.com/trycua/cua/issues/4493)) ([7d4fbac](https://github.com/trycua/cua/commit/7d4fbac7f7eaa2d2d9807bd1c320635f21aee2d7))
* **spaces-macos:** host setup that just works, your other Mac in Run on, and a built-in Lume ([#4489](https://github.com/trycua/cua/issues/4489)) ([5748bc5](https://github.com/trycua/cua/commit/5748bc5637b0fb4745f0f2160794b0b24f9c5caa))
* **spaces-macos:** list your machines before this Mac is enrolled, and explain machines that keep their desktop private ([#4511](https://github.com/trycua/cua/issues/4511)) ([379085c](https://github.com/trycua/cua/commit/379085c5e267451db8d52989f47bd9fb85ab38ef))
* **spaces:** Space thumbnails in the daemon and SDK; blurred connecting preview and an auto-connect setting ([#4442](https://github.com/trycua/cua/issues/4442)) ([7b98efd](https://github.com/trycua/cua/commit/7b98efd35b50e1ffaa796385c1d35534f8cb5bb2))
* **telemetry:** record agent runs from every entry point ([#4497](https://github.com/trycua/cua/issues/4497)) ([66e0b66](https://github.com/trycua/cua/commit/66e0b6652fc4a89318e84955e71760646fc52350))


### Bug Fixes

* **cua-driver:** close the menu a failed macOS invoke_menu path opened ([#4484](https://github.com/trycua/cua/issues/4484)) ([154ca56](https://github.com/trycua/cua/commit/154ca5690350217f0824e004d04c031e5c411883))
* **cua-driver:** count an erroring macOS toggle press when its value moved ([#4485](https://github.com/trycua/cua/issues/4485)) ([ca59dc0](https://github.com/trycua/cua/commit/ca59dc0f15ace9c7c643042163bfd9086c88d9e8)), closes [#3835](https://github.com/trycua/cua/issues/3835)
* **cua-driver:** refuse set_value on Finder file name cells instead of confirming a rename that never happened ([#4483](https://github.com/trycua/cua/issues/4483)) ([323af7c](https://github.com/trycua/cua/commit/323af7c39876a4464ad6c4ce2acf1cf17b049921)), closes [#4469](https://github.com/trycua/cua/issues/4469)
* **cua-sdk:** name the cua-spacesd release to update to when a Space's is too old ([#4508](https://github.com/trycua/cua/issues/4508)) ([2bce444](https://github.com/trycua/cua/commit/2bce4442c107fc34c45b374b29a35d09f630fd83)), closes [#4480](https://github.com/trycua/cua/issues/4480)
* **cua-sdk:** remove a deleted Space's stale relay machine record ([#4510](https://github.com/trycua/cua/issues/4510)) ([5526f71](https://github.com/trycua/cua/commit/5526f71b7b70464a748157ef9d293181e2bfbb85))
* **cua-spacesd:** preserve Unicode host caller metadata ([#4501](https://github.com/trycua/cua/issues/4501)) ([a6912c9](https://github.com/trycua/cua/commit/a6912c941aae1324ec7703b4c4282afc43896231))
* never ship a CLI that pins an unpublished cua-spacesd ([#4473](https://github.com/trycua/cua/issues/4473)) ([da46c4b](https://github.com/trycua/cua/commit/da46c4bc85bc43f9641d3ce4b6f319e6d7b6c1a9))
* post-launch CI follow-ups ([#4405](https://github.com/trycua/cua/issues/4405)) ([352507b](https://github.com/trycua/cua/commit/352507b6c03162ab286b21d5ed509125cc3daece))
* **spaces-macos:** access indicators, teleport progress steps, layout nits ([#4424](https://github.com/trycua/cua/issues/4424)) ([ed0a57d](https://github.com/trycua/cua/commit/ed0a57d50e02e68b9563597896ce6600205aafb0))
* **spaces-macos:** make a spare Mac a Spaces host you can use from another Mac ([#4512](https://github.com/trycua/cua/issues/4512)) ([410578a](https://github.com/trycua/cua/commit/410578a4a18e91fbee5d0a169342e3fb669a5bb9))
* **spaces-macos:** notch tiles show the OS logo and where the Space runs ([#4432](https://github.com/trycua/cua/issues/4432)) ([ec8fe1a](https://github.com/trycua/cua/commit/ec8fe1a324168a47c7916124cb663760cdf922c9))
* **spaces-macos:** sign in inline and retry transient failures in host setup ([#4490](https://github.com/trycua/cua/issues/4490)) ([a129ab6](https://github.com/trycua/cua/commit/a129ab6a5a2e10e50271e27a157fd3afcdd424a4))
* **spaces:** reattach Cua Volume after a daemon restart; keep the cua keychain unlocked ([#4458](https://github.com/trycua/cua/issues/4458)) ([9eb7edb](https://github.com/trycua/cua/commit/9eb7edbfc7c70632610491be518fa8580619d141))
* **telemetry:** record signed_in for every sign-in, not only the first run ([#4492](https://github.com/trycua/cua/issues/4492)) ([41c34cb](https://github.com/trycua/cua/commit/41c34cb0d704d816e612dd3f9d0c816cdfacf178))
* **teleport:** install cookies into a Chrome that was never launched ([#4436](https://github.com/trycua/cua/issues/4436)) ([9867f1d](https://github.com/trycua/cua/commit/9867f1d3d1e16f97bfad6b134785c4a3a0e3fa90))
* **teleport:** launch the app after import and trust Chrome on its Safe Storage key ([#4445](https://github.com/trycua/cua/issues/4445)) ([1522b05](https://github.com/trycua/cua/commit/1522b052d51a124ac75e933690a81bd0f2f7dfb1))
* **teleport:** read Chrome cookies WAL-safely and explain v20 ([#4438](https://github.com/trycua/cua/issues/4438)) ([6fbcdf9](https://github.com/trycua/cua/commit/6fbcdf97b6ed953e70ea5efad5a61d3ffb490a2f))

## [0.2.0](https://github.com/trycua/cua/compare/cua-sdk-v0.2.0...cua-sdk-v0.2.0) (2026-10-01)


### Features

* merge updated sdk from cua-staging ([#4397](https://github.com/trycua/cua/issues/4397)) ([9166817](https://github.com/trycua/cua/commit/9166817485ae53f3966935c13878a8196d79a399))

## Changelog

Release notes for the cua SDK (`cua-sdk-v*`: PyPI `cua`, npm `@trycua/cua`, Swift `Cua`, the `cua` CLI).

## Release notes: the unified cua SDK (first cua-sdk release)

Release Please adds the version heading and commit list above this section
when it opens the cua-sdk release PR. These are the curated notes for that
first release (the unified cua SDK, the `cua` CLI and daemon, and Spaces on
the SDK); copy them into the release description when the release is
published.

### Behaviour changes

* **refs:** sandboxes and Spaces share one ref scheme: `local:<name>`, `cloud:<name>`, `direct:<host:port>`, `relay:<machine-id>`. `sb.id` (and `SandboxInfo.id`, the daemon's `Sandbox.id`, Space ids) is the qualified ref; every call that takes a sandbox name accepts a ref, and a bare name must be unique across locations, else the new typed `AmbiguousSandbox` error (`CuaError.AmbiguousSandbox`, cua-sandbox `AmbiguousSandbox` with `.candidates`, daemon reason `AMBIGUOUS_SANDBOX`) lists the qualified candidates. `local=` (CLI `--local` / `--cloud` on every NAME command) narrows a bare name. `parse_sandbox_ref`, `qualify_sandbox_ref` and `ambiguous_sandbox_candidates` are exported in every binding. Legacy spellings still parse (`space://{fleet,local,direct,relay}/...`, `fleet:<ns>:<claim>`, `url:<addr>`, URLs) and stored Spaces registries migrate on read; output always uses the new form. One address is one ref: a new direct connection to an address replaces the earlier one (with its token).
* **refs:** the `location` vocabulary is `local | cloud | direct | relay` everywhere: the Spaces provider (`SpaceInfo.provider` is `cloud`, not `fleet`; `fleet` still parses), the Spaces contract (0.3.0: `providers` use these words, `relay` added) and CLI output (`--on cloud`, `--on direct:<addr>`, with `fleet` and `url:<addr>` as aliases; `cua sb ls` prints an `ID` column of refs).
* **refs:** cloud sandbox names are unique within the account: creating a named cloud sandbox fails with `InvalidArgument` when another pool already has a claim of that name (the same pool still reattaches).
* **image:** the local image prefix naming a cloud pool's template is `pool:<name>`; `fleet:<name>` is a deprecated alias (it logs a warning), so `fleet:` never names an image.
* **fleet:** `cua fleet pool export --terraform` writes every attribute the fleets provider has (`command`, `args`, `env`, `process_mode`, `claim_secrets`, `idle_ttl_seconds`, `ttl_policy`, `ttl_seconds_after_created`) and, for a pool with a private-registry pull secret, a `fleets_registry_secret` resource whose username and password are Terraform variables. `sidecar` blocks (now with `args`, `cpu`, `memory`) stay commented until the provider has them.
* **sdk:** local is the default provider on every surface. `SandboxCreateOptions.provider` is optional: unset means local, unless `url` is set (direct) or cloud options are (`cloud`, or the deprecated flat Fleet fields), which imply Fleet. `provider: Local` with `cloud` is `InvalidArgument`. The daemon applies the same rule, and the `cua mcp` / `cua daemon mcp` `sandbox_create` tool defaults to `local=true` (a `pool` implies the cloud).
* **image:** `Image.fromRegistry` / `from_registry` and `resolve_image` are literal (`ubuntu:24.04` is `docker.io/library/ubuntu:24.04`). Aliases apply only through `Image.linux()/windows()/macos()` and the CLI's bare words (`linux`, `windows`, `macos[:v]`, bare `ubuntu`).
* **sdk:** `sandbox.service(name).public_url(ttl, label)` (TS `publicUrl`).
* **cli:** `cua sb mcp NAME SVC config` masks credential headers; `--show-secrets` prints them.
* **sdk:** listing shows every sandbox by default: `sandboxes().list()` (no provider) returns local, direct and live cloud (Fleet) sandboxes, each with `location`; a provider filters. Without Fleet credentials the cloud part is left out silently; when Fleet fails or takes over 5 s it is left out with a warning (`list_with_warnings`, daemon `ListSandboxesResponse.warnings`; `include_cloud` defaults to true). `list_all()` is a deprecated alias. `cua sb ls` lists everything (`--local`, `--cloud` filter; a Fleet failure is a warning, exit 0); MCP `sandbox_list` takes `location`. `cua do ls` is unchanged. JSON rows carry `location` (`where` is deprecated).
* **auth:** a non-secret session marker, `~/.cua/session.json` (`store`, `account`, `expires_at`; mode 0600), is written when a session is stored and removed at logout, so implicit calls (the default sandbox listing) read the OS keychain only when a session is there. **One-time step for sessions stored before this release:** run `cua auth status` (or any cloud command, such as `cua sb ls --cloud`); its successful read writes the marker, and the default listing includes cloud sandboxes from then on. `may_have_fleet_session()` exposes the check in every binding.
* **sdk:** cloud `suspend` / `restart` are `Unsupported` (Fleet cannot suspend one claim) and no longer release the claim or scale a user pool to zero; `resume` of a running cloud sandbox reattaches.
