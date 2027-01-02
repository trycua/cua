# Changelog

## [0.29.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.29.3...cua-spacesd-v0.29.4) (2027-01-02)


### Bug Fixes

* **cua-relay:** make account erasure durable before erasing its stores ([#12024](https://github.com/trycua/cua/issues/12024)) ([ef82ad1](https://github.com/trycua/cua/commit/ef82ad169857576552076c8144566e51ef141e58))

## [0.29.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.29.2...cua-spacesd-v0.29.3) (2027-01-02)


### Bug Fixes

* **cua-relay:** bound audit and session log disk and memory use ([#12017](https://github.com/trycua/cua/issues/12017)) ([01f5e5b](https://github.com/trycua/cua/commit/01f5e5bacfbf395301295ba5aab32dc16b7e475d))

## [0.29.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.29.1...cua-spacesd-v0.29.2) (2027-01-01)


### Reverts

* **cua-driver:** revert the 2-layer permissioning change ([#11928](https://github.com/trycua/cua/issues/11928)) ([#11996](https://github.com/trycua/cua/issues/11996)) ([cee408b](https://github.com/trycua/cua/commit/cee408ba6de55ea7a330f8a38b4bb33f1732656b))

## [0.29.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.29.0...cua-spacesd-v0.29.1) (2027-01-01)


### Bug Fixes

* **cua-relay:** bound memory held for stalled and vanished clients ([#11992](https://github.com/trycua/cua/issues/11992)) ([ea6ce36](https://github.com/trycua/cua/commit/ea6ce363c067dc1ebb0af981e00571dbf09ed2d8))

## [0.29.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.21...cua-spacesd-v0.29.0) (2027-01-01)


### Features

* **cua-driver:** flatten permissioning into 2-layer daemon and optional UI SDK ([#11928](https://github.com/trycua/cua/issues/11928)) ([0e5ca9c](https://github.com/trycua/cua/commit/0e5ca9c1ffd2bc61f451a33e93d7eb32f0c2553f))
* **cua-relay:** cap all relayed traffic per month ([#11989](https://github.com/trycua/cua/issues/11989)) ([24fe780](https://github.com/trycua/cua/commit/24fe7809bad7f7a7e1d4556218803d79977852c2))

## [0.28.21](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.20...cua-spacesd-v0.28.21) (2027-01-01)


### Bug Fixes

* **cua-relay:** add Retry-After on 429 and sanitize 401/500 error responses ([#11857](https://github.com/trycua/cua/issues/11857)) ([48079fc](https://github.com/trycua/cua/commit/48079fcf5a2048b1eb57430081a7d067ed6741de))
* **cua-spacesd:** apply a new directory's mode to that directory only ([#11844](https://github.com/trycua/cua/issues/11844)) ([4c717cb](https://github.com/trycua/cua/commit/4c717cb31a9d24ee1f15dbd3ebdc3257f4496566))

## [0.28.20](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.19...cua-spacesd-v0.28.20) (2027-01-01)


### Bug Fixes

* **cua-spacesd:** create new files where there are no hard links ([#11829](https://github.com/trycua/cua/issues/11829)) ([e40c9eb](https://github.com/trycua/cua/commit/e40c9ebb232c8811aeba9683c5b5702e261aba5d))

## [0.28.19](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.18...cua-spacesd-v0.28.19) (2027-01-01)


### Bug Fixes

* **cua-spacesd-server:** find volume mounts whose path the kernel escapes ([#11760](https://github.com/trycua/cua/issues/11760)) ([dce86ec](https://github.com/trycua/cua/commit/dce86ec31c882e0e4b6ab5d9d7cf62bed225a56d))
* **cua-spacesd:** do not panic when started within a minute of boot ([#11781](https://github.com/trycua/cua/issues/11781)) ([a19dd0a](https://github.com/trycua/cua/commit/a19dd0a3032caafc422ff37df2bf529369843426))

## [0.28.18](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.17...cua-spacesd-v0.28.18) (2026-12-31)


### Bug Fixes

* **cua-relay:** use JSON-aware assertion in forget_account test ([#11719](https://github.com/trycua/cua/issues/11719)) ([7b15444](https://github.com/trycua/cua/commit/7b154442c6de0010f0cec01abd57b87276d2a4f5))
* **cua-spacesd-server:** preserve sub-second precision for pre-epoch timestamps ([#11711](https://github.com/trycua/cua/issues/11711)) ([9e8e2be](https://github.com/trycua/cua/commit/9e8e2be4868ec1015f921d9471f18d5dea18d94a))
* **cua-spacesd-session:** saturate frame_samples instead of silently truncating to u16 ([#11717](https://github.com/trycua/cua/issues/11717)) ([6b38294](https://github.com/trycua/cua/commit/6b3829429f0b0b2bfb9987a338418e3d7a87b46c))

## [0.28.17](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.16...cua-spacesd-v0.28.17) (2026-12-31)


### Bug Fixes

* **cua-spacesd-session:** prevent integer overflow in rate controller arithmetic ([#11703](https://github.com/trycua/cua/issues/11703)) ([54e2972](https://github.com/trycua/cua/commit/54e29726f2885d3e84c1f43aa0bdb994699305c4))
* **cua-spacesd-supervise:** prevent poll timeout overflow on large durations ([#11695](https://github.com/trycua/cua/issues/11695)) ([ffa4a5c](https://github.com/trycua/cua/commit/ffa4a5cc3de66b2756dd8604f49e382ae0e69d84))

## [0.28.16](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.15...cua-spacesd-v0.28.16) (2026-12-31)


### Bug Fixes

* **cua:** bound the queues of viewer input, media control and replica links ([#11655](https://github.com/trycua/cua/issues/11655)) ([2f7ef8e](https://github.com/trycua/cua/commit/2f7ef8e493abb6dac966bde9787057f8db03cc6e))


### Performance Improvements

* **cua-relay:** use VecDeque for the meter event buffer ([#11675](https://github.com/trycua/cua/issues/11675)) ([05627fb](https://github.com/trycua/cua/commit/05627fb9d3601415a41c216873cba01e323c9d92))
* **cua-spacesd:** list folders of over 1,000 entries 2 to 6 times faster ([#11646](https://github.com/trycua/cua/issues/11646)) ([daf1736](https://github.com/trycua/cua/commit/daf1736c4cf1e34935b1e5dc2a4970881250105a))

## [0.28.15](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.14...cua-spacesd-v0.28.15) (2026-12-31)


### Performance Improvements

* **cua-spacesd,cua-compat:** find form upload boundaries 20 times faster ([#11624](https://github.com/trycua/cua/issues/11624)) ([ac45880](https://github.com/trycua/cua/commit/ac4588081a39e3f166f68bd22f3b6980181c40a7))

## [0.28.14](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.13...cua-spacesd-v0.28.14) (2026-12-31)


### Performance Improvements

* **cua-spacesd:** encode Space screenshots 3 to 7 times faster ([#11621](https://github.com/trycua/cua/issues/11621)) ([68437ab](https://github.com/trycua/cua/commit/68437ab543327afe1d1b53ca4ef67c7d8cf3d9ed))

## [0.28.13](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.12...cua-spacesd-v0.28.13) (2026-12-31)


### Bug Fixes

* **cua:** keep quotes and words with spaces in commands for Windows guests ([#11604](https://github.com/trycua/cua/issues/11604)) ([9d0cf69](https://github.com/trycua/cua/commit/9d0cf6987d98ddb5c54bfba37e906d2df6ecb5e9)), closes [#11557](https://github.com/trycua/cua/issues/11557) [#11560](https://github.com/trycua/cua/issues/11560)

## [0.28.12](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.11...cua-spacesd-v0.28.12) (2026-12-31)


### Performance Improvements

* **cua-driver:** encode large PNG screenshots on several threads ([#11583](https://github.com/trycua/cua/issues/11583)) ([f5b8920](https://github.com/trycua/cua/commit/f5b8920de3e35b7ab8b2842cece3d00bad3eb410))

## [0.28.11](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.10...cua-spacesd-v0.28.11) (2026-12-31)


### Bug Fixes

* **cua-relay:** do not refuse a new share from a cached refusal ([#11551](https://github.com/trycua/cua/issues/11551)) ([836cd8f](https://github.com/trycua/cua/commit/836cd8f20c05a50e6d7445f3458d37a57e6405cb))

## [0.28.10](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.9...cua-spacesd-v0.28.10) (2026-12-30)


### Bug Fixes

* **spacesd-session:** keep the running capture live until its replacement starts ([#11532](https://github.com/trycua/cua/issues/11532)) ([cc1ffca](https://github.com/trycua/cua/commit/cc1ffca18555673beadd363b0fbb454544c68a6a))

## [0.28.9](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.8...cua-spacesd-v0.28.9) (2026-12-30)


### Bug Fixes

* **spacesd:** keep the daemon's secrets out of the programs it starts ([#11520](https://github.com/trycua/cua/issues/11520)) ([9cd018c](https://github.com/trycua/cua/commit/9cd018cdfa5ded4d08bbed37b67cf568b77a46fc))

## [0.28.8](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.7...cua-spacesd-v0.28.8) (2026-12-30)


### Bug Fixes

* **relay:** bound idle connections, pool reads and team machine metadata ([#11508](https://github.com/trycua/cua/issues/11508)) ([7a78d58](https://github.com/trycua/cua/commit/7a78d58ccbb74d025cca17c41434cdb598eb5104))

## [0.28.7](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.6...cua-spacesd-v0.28.7) (2026-12-30)


### Bug Fixes

* **spacesd-session:** end revoked control at once and keep video decodable ([#11498](https://github.com/trycua/cua/issues/11498)) ([478fe6b](https://github.com/trycua/cua/commit/478fe6bd117db61cb93f7c108315c2920345e67f))

## [0.28.6](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.5...cua-spacesd-v0.28.6) (2026-12-30)


### Bug Fixes

* **spacesd:** bound process scrollback and the phone log, keep state out of shared temp ([#11494](https://github.com/trycua/cua/issues/11494)) ([9f80b56](https://github.com/trycua/cua/commit/9f80b56b04994518299b38dd099fcb8e011dcd07))

## [0.28.5](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.4...cua-spacesd-v0.28.5) (2026-12-30)


### Bug Fixes

* **cua-relay:** close gaps in team removal, device approval and account erasure ([#11481](https://github.com/trycua/cua/issues/11481)) ([8dc122e](https://github.com/trycua/cua/commit/8dc122e73a71c7b52159ffa723b763f74443aa78))
* **spacesd-server:** keep process starts off the workers and close three access gaps ([#11491](https://github.com/trycua/cua/issues/11491)) ([df7e742](https://github.com/trycua/cua/commit/df7e742ad1e9110cfe0e176da13aa8c9af76c724))
* **spacesd:** harden keychain, browser and file teleport imports ([#11489](https://github.com/trycua/cua/issues/11489)) ([a8ef0ba](https://github.com/trycua/cua/commit/a8ef0baa04fd7514306323fb70ef22111d426c7d))

## [0.28.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.3...cua-spacesd-v0.28.4) (2026-12-30)


### Bug Fixes

* **cua-relay:** hold tickets to their account's access next to a sign-in ([#11474](https://github.com/trycua/cua/issues/11474)) ([860fce9](https://github.com/trycua/cua/commit/860fce94c40a18c0ed62771fa627201426be6718))

## [0.28.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.2...cua-spacesd-v0.28.3) (2026-12-30)


### Bug Fixes

* **cua-spacesd-server:** web pages no longer act as a tailnet host's visitor ([#11431](https://github.com/trycua/cua/issues/11431)) ([728becb](https://github.com/trycua/cua/commit/728becbae8d947f174b67b9055ab0b7ecee9581c))
* **cua-spacesd:** close SOCKS address, relay host and pool snapshot gaps ([#11425](https://github.com/trycua/cua/issues/11425)) ([b75ec97](https://github.com/trycua/cua/commit/b75ec97ad3b9eb52a1a79de30d1c9762ab1d8745))
* **teleport:** only let a bundle write its own app's session files ([#11418](https://github.com/trycua/cua/issues/11418)) ([a91c8e4](https://github.com/trycua/cua/commit/a91c8e41929af303ab6006a82df51f70a5f3ea31))

## [0.28.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.1...cua-spacesd-v0.28.2) (2026-12-30)


### Bug Fixes

* **spacesd:** release ended terminals and fix file, log and token edge cases ([#11384](https://github.com/trycua/cua/issues/11384)) ([00f0900](https://github.com/trycua/cua/commit/00f0900b1f31d4b13b740e489f3cda348630d8d7))

## [0.28.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.28.0...cua-spacesd-v0.28.1) (2026-12-30)


### Bug Fixes

* **spacesd:** end relay access with its tenant, and repair service, transfer and app import state ([#11350](https://github.com/trycua/cua/issues/11350)) ([65dd6a8](https://github.com/trycua/cua/commit/65dd6a8d2cc2bd6853362ac2e071e81294e2307f))

## [0.28.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.15...cua-spacesd-v0.28.0) (2026-12-30)


### Features

* **cua-relay:** let a connected chat make its one call to Cua Live, off by default (CUA-5418) ([#11340](https://github.com/trycua/cua/issues/11340)) ([58a1c4e](https://github.com/trycua/cua/commit/58a1c4ead94e2b5840f44142a684974e14de7ef4))

## [0.27.15](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.14...cua-spacesd-v0.27.15) (2026-12-29)


### Bug Fixes

* **cua-spacesd:** close sharing, keychain, power-off and tunnel gaps ([#11316](https://github.com/trycua/cua/issues/11316)) ([77ed532](https://github.com/trycua/cua/commit/77ed5326589946199a04ea00a957b3a870adc35e))

## [0.27.14](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.13...cua-spacesd-v0.27.14) (2026-12-29)


### Bug Fixes

* **cua-spacesd:** keep files, sessions and tokens safe in the daemon and installer ([#11308](https://github.com/trycua/cua/issues/11308)) ([e4b17a8](https://github.com/trycua/cua/commit/e4b17a82b20b3af78311332d5c1750f0f057243e))

## [0.27.13](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.12...cua-spacesd-v0.27.13) (2026-12-29)


### Performance Improvements

* **cua-driver:** share native window frames with live views ([#11266](https://github.com/trycua/cua/issues/11266)) ([13bd121](https://github.com/trycua/cua/commit/13bd121a9379515bb2ca2e008b790fd4de179988))

## [0.27.12](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.11...cua-spacesd-v0.27.12) (2026-12-29)


### Bug Fixes

* **cua:** keep Keyvault history readable, shred leftovers and carry browser data exactly ([#11212](https://github.com/trycua/cua/issues/11212)) ([f5bca91](https://github.com/trycua/cua/commit/f5bca911f02a7846f2afe103dddb57ea948f5949))

## [0.27.11](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.10...cua-spacesd-v0.27.11) (2026-12-29)


### Bug Fixes

* **cua-spacesd:** stop desktop streams from leaking, freezing or spinning ([#11186](https://github.com/trycua/cua/issues/11186)) ([e0ba582](https://github.com/trycua/cua/commit/e0ba582942e1cce5fced628b0995ee0286125fa9))
* **volume, cli, spacesd:** keep files, output and the access log whole when something fails ([#11183](https://github.com/trycua/cua/issues/11183)) ([24bdae3](https://github.com/trycua/cua/commit/24bdae381197a146e6e3c655aecd24c2c8e5d82a))

## [0.27.10](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.9...cua-spacesd-v0.27.10) (2026-12-29)


### Bug Fixes

* **cua-spacesd:** end whole process groups and keep file work off the worker ([#11166](https://github.com/trycua/cua/issues/11166)) ([539913b](https://github.com/trycua/cua/commit/539913b1dcdb8558fbb2501a3843fea94bef7b20))

## [0.27.9](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.8...cua-spacesd-v0.27.9) (2026-12-29)


### Bug Fixes

* **cua-spacesd:** keep pool data, process ends and uploads safe under faults ([#11100](https://github.com/trycua/cua/issues/11100)) ([24bcc91](https://github.com/trycua/cua/commit/24bcc91a84cc2ee123a5997499f22f1cc6c96821))
* **spacesd:** harden session teleport recovery, microphone and rate control ([#11109](https://github.com/trycua/cua/issues/11109)) ([b8484ec](https://github.com/trycua/cua/commit/b8484ecc6cf70c07a5ff49ccebf1c35bf4fa465d))

## [0.27.8](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.7...cua-spacesd-v0.27.8) (2026-12-29)


### Bug Fixes

* **cua-relay:** close gaps in team access, account deletion and device approval ([#11059](https://github.com/trycua/cua/issues/11059)) ([48362bd](https://github.com/trycua/cua/commit/48362bde847cbda60e2dec28379a1ad0ff0344e7))
* **cua-spacesd:** keep shared files, held input and doctor cleanup safe ([#11065](https://github.com/trycua/cua/issues/11065)) ([42eea96](https://github.com/trycua/cua/commit/42eea96cfaa08e95b9cfe5dec32c65cbb6685e36))
* **cua-spacesd:** save teleported logins in Firefox profiles with two keys ([#11064](https://github.com/trycua/cua/issues/11064)) ([7965dbc](https://github.com/trycua/cua/commit/7965dbc6a38017851ab5cc7d3a8825206322adb1))

## [0.27.7](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.6...cua-spacesd-v0.27.7) (2026-12-29)


### Bug Fixes

* **cua-spacesd-server,cua-spaces:** free ended teleport uploads at once and never hold up the Space list for team names ([#11045](https://github.com/trycua/cua/issues/11045)) ([33b721e](https://github.com/trycua/cua/commit/33b721e14291e00ce4483a14787371b797219205))
* **cua-spacesd:** keep tunnels up when full, stop input after close, bound retries and queues ([#11047](https://github.com/trycua/cua/issues/11047)) ([de01f8b](https://github.com/trycua/cua/commit/de01f8bc25985be7a0f796931e421d4b3f0bbc42))

## [0.27.6](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.5...cua-spacesd-v0.27.6) (2026-12-29)


### Bug Fixes

* **cua-spacesd, cua-spaces:** free stopped ports for real and change the account in one paint ([#11034](https://github.com/trycua/cua/issues/11034)) ([4e9a2ce](https://github.com/trycua/cua/commit/4e9a2ce47d97bf7dfb8f42644040e54b7cfb6cc8))
* **cua-spacesd:** close leaks, hangs and an origin gap in the daemon and desktop ([#11017](https://github.com/trycua/cua/issues/11017)) ([5fe8bbb](https://github.com/trycua/cua/commit/5fe8bbbbd7a4635dc29094b64e90cb34d4b5c319))
* harden the microVM init, transcript renderer and spacesd doctor ([#11025](https://github.com/trycua/cua/issues/11025)) ([87e6cbc](https://github.com/trycua/cua/commit/87e6cbc5bcbc9409e2e623dca223a4473426facf))

## [0.27.5](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.4...cua-spacesd-v0.27.5) (2026-12-28)


### Bug Fixes

* **cua-vmm, cua-sandbox-core:** bound guest and network input, close proxies fully, keep tokens local ([#11005](https://github.com/trycua/cua/issues/11005)) ([40cd540](https://github.com/trycua/cua/commit/40cd540eb7e0c819f50c9bb862fb93f66795204b))

## [0.27.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.3...cua-spacesd-v0.27.4) (2026-12-28)


### Bug Fixes

* **cua-spacesd:** keep files, processes and media sessions intact when requests are cut off ([#11003](https://github.com/trycua/cua/issues/11003)) ([cf152d8](https://github.com/trycua/cua/commit/cf152d833f7e2f6d4bfa71c260dea7572c5750ea))
* **cua-volume,cua-share:** harden share lifetimes, key compare, sync and replication ([#10996](https://github.com/trycua/cua/issues/10996)) ([4b25e9d](https://github.com/trycua/cua/commit/4b25e9dc123ecf122762ffe450d678a230b3627f))

## [0.27.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.2...cua-spacesd-v0.27.3) (2026-12-28)


### Bug Fixes

* **cua-spaces:** bound and check what a Space or a browser profile hands us ([#10992](https://github.com/trycua/cua/issues/10992)) ([f98ce18](https://github.com/trycua/cua/commit/f98ce18a83386a8db97f551eca821c504f2b7fc5))

## [0.27.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.1...cua-spacesd-v0.27.2) (2026-12-28)


### Bug Fixes

* **cua-spacesd:** harden teleport imports and the PID 1 supervisor ([#10983](https://github.com/trycua/cua/issues/10983)) ([2744761](https://github.com/trycua/cua/commit/274476101b6142e1f8bffb68f3a88933affda7d1))

## [0.27.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.27.0...cua-spacesd-v0.27.1) (2026-12-28)


### Bug Fixes

* **cua-relay:** bound TCP share connections, viewer limits and pairing codes ([#10977](https://github.com/trycua/cua/issues/10977)) ([936e278](https://github.com/trycua/cua/commit/936e278a50d82fa28acfae32ae62296db1aa268b))
* **cua-spacesd:** keep SOCKS and forward listeners up and bound connections ([#10980](https://github.com/trycua/cua/issues/10980)) ([8a07e2e](https://github.com/trycua/cua/commit/8a07e2e7562321a3ba7147321db23ee3397acf89))

## [0.27.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.26.0...cua-spacesd-v0.27.0) (2026-12-28)


### Features

* **cua-relay:** look up and decide device pairing requests from any enrolled device ([#10968](https://github.com/trycua/cua/issues/10968)) ([c709fe5](https://github.com/trycua/cua/commit/c709fe57012d38b47740629ebbcebb65be70dd5f))


### Bug Fixes

* **cua-relay:** bound the pool mailbox in bytes and free abandoned requests ([#10960](https://github.com/trycua/cua/issues/10960)) ([1c189b5](https://github.com/trycua/cua/commit/1c189b53ba127216c94c17758f97f7c4ee7acfe8))
* **cua-relay:** enforce the relay's response policy and give each account its own join share ([#10963](https://github.com/trycua/cua/issues/10963)) ([548ae59](https://github.com/trycua/cua/commit/548ae592a8299690ee748f9daaaa0dcac043a54f))
* **cua-relay:** keep share link sign-in on the relay's origin and in one browser ([#10964](https://github.com/trycua/cua/issues/10964)) ([34c0f11](https://github.com/trycua/cua/commit/34c0f116154596b34d6f2e2291fa81c2a65a3cd8))
* **cua-spacesd:** keep in-flight uploads private and lock the volume bind registry ([#10962](https://github.com/trycua/cua/issues/10962)) ([a9ac971](https://github.com/trycua/cua/commit/a9ac9712419fbd01be673f77c68b23b0e8b54811))
* **cua-spacesd:** keep service files private, serialize service changes and check https health ([#10967](https://github.com/trycua/cua/issues/10967)) ([558781d](https://github.com/trycua/cua/commit/558781d78065f5ea71a0929ced7985558ef4c85f))
* **cua-spacesd:** open private and team shares for people with non-ASCII names ([#10965](https://github.com/trycua/cua/issues/10965)) ([9180791](https://github.com/trycua/cua/commit/918079137b49707727cb9dd8cc19f2084c8426e0))

## [0.26.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.25.9...cua-spacesd-v0.26.0) (2026-12-28)


### Features

* **cua-driver:** add session pointer holds, native crops and Chrome snapshots ([#10931](https://github.com/trycua/cua/issues/10931)) ([86e3173](https://github.com/trycua/cua/commit/86e317382b552350f8fb035cb63a5ba7cd05243e))


### Bug Fixes

* **cua-teleport:** bound bundles and uploads, and clean up staged sessions ([#10915](https://github.com/trycua/cua/issues/10915)) ([518091e](https://github.com/trycua/cua/commit/518091ec2c45e8c48a0dad23ec66fe3e53d2d568))
* **cua-vmm:** keep container egress rules, files and secrets apart and safe ([#10927](https://github.com/trycua/cua/issues/10927)) ([9874a1e](https://github.com/trycua/cua/commit/9874a1ee78fb01db26fd6e3f29c28ba499493c8b))
* **daemon:** scope env credentials, keep encoded paths and bound MCP sessions ([#10891](https://github.com/trycua/cua/issues/10891)) ([7f9460a](https://github.com/trycua/cua/commit/7f9460ae85f4dcef3ddd26571105baed6193a807))

## [0.25.9](https://github.com/trycua/cua/compare/cua-spacesd-v0.25.8...cua-spacesd-v0.25.9) (2026-12-28)


### Bug Fixes

* **cua-relay:** hold agent tickets to their account's revocations ([#10892](https://github.com/trycua/cua/issues/10892)) ([217481b](https://github.com/trycua/cua/commit/217481baa1ec910e93a2db9f18382ef3aa790848))

## [0.25.8](https://github.com/trycua/cua/compare/cua-spacesd-v0.25.7...cua-spacesd-v0.25.8) (2026-12-28)


### Bug Fixes

* **cua-repo-cache:** keep the repo cache read-only and apart from job caches ([#10882](https://github.com/trycua/cua/issues/10882)) ([f606d05](https://github.com/trycua/cua/commit/f606d053e96049c3f6bd264fbe8cbf04d5d677c1))

## [0.25.7](https://github.com/trycua/cua/compare/cua-spacesd-v0.25.6...cua-spacesd-v0.25.7) (2026-12-28)


### Bug Fixes

* **cua-relay:** assign a unique share label per machine ([#10878](https://github.com/trycua/cua/issues/10878)) ([a32bfc5](https://github.com/trycua/cua/commit/a32bfc59ad5c289903f75b4383a10843d11989d4))
* **cua-spacesd:** require the root token for Init and bind signed file links to their account ([#10874](https://github.com/trycua/cua/issues/10874)) ([3cbac5f](https://github.com/trycua/cua/commit/3cbac5fcb6c986f68aa968b72f2f189423858898))

## [0.25.6](https://github.com/trycua/cua/compare/cua-spacesd-v0.25.5...cua-spacesd-v0.25.6) (2026-12-28)


### Bug Fixes

* **cua:** enforce sealed delivery for request_site_login and harden TOFU pin validation ([#10819](https://github.com/trycua/cua/issues/10819)) ([4730a08](https://github.com/trycua/cua/commit/4730a08ecfe8fdae618d2f5be54a40e96930942c))

## [0.25.5](https://github.com/trycua/cua/compare/cua-spacesd-v0.25.4...cua-spacesd-v0.25.5) (2026-12-28)


### Bug Fixes

* **ci:** verify static Linux cua-spacesd binaries against pinned Sigstore bundles ([#10817](https://github.com/trycua/cua/issues/10817)) ([34fcfb0](https://github.com/trycua/cua/commit/34fcfb03fa1e21244b0217b042aee2f6bdaef797))
* **cua-volume:** authenticate local mounts and enforce atomic rename flags ([#10801](https://github.com/trycua/cua/issues/10801)) ([d67ef0c](https://github.com/trycua/cua/commit/d67ef0c1422c4cff7fb1daedf6f8f6430f95313a))
* **sandbox:** preserve machine identity across Space restarts ([#10820](https://github.com/trycua/cua/issues/10820)) ([689fe07](https://github.com/trycua/cua/commit/689fe077a480c9a7d40cf1ec96670d0329a05015)), closes [#10781](https://github.com/trycua/cua/issues/10781)

## [0.25.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.25.3...cua-spacesd-v0.25.4) (2026-12-28)


### Bug Fixes

* **cua-daemon,cua-share:** require OS user presence for team/public shares and harden file serving against symlink swaps ([#10786](https://github.com/trycua/cua/issues/10786)) ([0932a43](https://github.com/trycua/cua/commit/0932a43ea1166b5c3ef337bdcf6f050bfc0e2c39))
* **cua-spacesd-teleport:** back up and restore pre-existing files on wipe, expiry, or failed import ([#10766](https://github.com/trycua/cua/issues/10766)) ([41032eb](https://github.com/trycua/cua/commit/41032eb9e18c1db43624743d656f4048f2f5f0b0))
* **cua-spacesd:** length-prefix signed file links and harden volume mountpoint resolution ([#10768](https://github.com/trycua/cua/issues/10768)) ([974f309](https://github.com/trycua/cua/commit/974f3093ee459fcf6bba8e5da343809e1d3c1f04))

## [0.25.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.25.2...cua-spacesd-v0.25.3) (2026-12-27)


### Bug Fixes

* **cua-spacesd-server:** reject revoked stops and unpublishes after turn ([#10739](https://github.com/trycua/cua/issues/10739)) ([be2acfd](https://github.com/trycua/cua/commit/be2acfd52b8b2482f57e3a40210ed7a51d11a346))
* **cua-spacesd-teleport:** track Firefox login and localStorage items per delivery for lossless wipe ([#10729](https://github.com/trycua/cua/issues/10729)) ([3dfdfdb](https://github.com/trycua/cua/commit/3dfdfdba6a798c637dc8b1d3bbd2d10784a7dd7d))
* **cua-spaces:** enforce live fail-closed Space network rules on manual hotspots ([#10737](https://github.com/trycua/cua/issues/10737)) ([95e8b6c](https://github.com/trycua/cua/commit/95e8b6c0a5ae9fb9f2ec7913a27208615521715d))

## [0.25.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.25.1...cua-spacesd-v0.25.2) (2026-12-27)


### Bug Fixes

* **cua-relay:** block post-erasure and mid-erasure HTTP/WS access and state resurrection ([#10703](https://github.com/trycua/cua/issues/10703)) ([718176c](https://github.com/trycua/cua/commit/718176c9a1db94417dd53b164aed631c2048a51b))
* **cua-relay:** use causal sequence stamps for revocation ordering and add auth_time and structured device error codes ([#10723](https://github.com/trycua/cua/issues/10723)) ([708e58a](https://github.com/trycua/cua/commit/708e58af96572795f7f7c6cf935f978593f48bab))
* **cua-spacesd:** close share slots on session revocation and serialize async tunnel listener teardown ([#10714](https://github.com/trycua/cua/issues/10714)) ([75b9b8c](https://github.com/trycua/cua/commit/75b9b8ce8235233accb3d6faaa17f30af757607b))
* **cua-spacesd:** prevent Move overwrite data loss with atomic swap and safe cross-device relocation ([#10711](https://github.com/trycua/cua/issues/10711)) ([6da94fa](https://github.com/trycua/cua/commit/6da94fa0398e814132a2eadbdb5943f855389fba))

## [0.25.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.25.0...cua-spacesd-v0.25.1) (2026-12-27)


### Bug Fixes

* **cua-relay:** settle mesh joins and revocations under one lock order ([#10675](https://github.com/trycua/cua/issues/10675)) ([05f2442](https://github.com/trycua/cua/commit/05f24421a12a26740a33c149d9f28dfd07eb7e9d))

## [0.25.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.24.8...cua-spacesd-v0.25.0) (2026-12-27)


### ⚠ BREAKING CHANGES

* **cua-driver:** reduce the binary to a clap CLI and daemon shell ([#10628](https://github.com/trycua/cua/issues/10628))

### Features

* **cua-driver:** reduce the binary to a clap CLI and daemon shell ([#10628](https://github.com/trycua/cua/issues/10628)) ([116adc6](https://github.com/trycua/cua/commit/116adc68e7d2311299e45740f2650f03cc4b0697))


### Bug Fixes

* **cua-vmm:** trust the host's proxy CA in the built-in Linux runtime ([#10643](https://github.com/trycua/cua/issues/10643)) ([d948d03](https://github.com/trycua/cua/commit/d948d03a665329ce911ead95da6e54da49d037de)), closes [#7964](https://github.com/trycua/cua/issues/7964)

## [0.24.8](https://github.com/trycua/cua/compare/cua-spacesd-v0.24.7...cua-spacesd-v0.24.8) (2026-12-27)


### Bug Fixes

* **cua-relay:** settle machine joins under the machines lock ([#10647](https://github.com/trycua/cua/issues/10647)) ([54f8370](https://github.com/trycua/cua/commit/54f83700fc0e8e8c7310160ea0585b3c6cd81239))

## [0.24.7](https://github.com/trycua/cua/compare/cua-spacesd-v0.24.6...cua-spacesd-v0.24.7) (2026-12-27)


### Bug Fixes

* **cua-relay:** bind TCP share listeners before returning 201 and use OS ports in tests ([#10640](https://github.com/trycua/cua/issues/10640)) ([e6116e5](https://github.com/trycua/cua/commit/e6116e5853dc3bb9bc670c06e80856a8519e301f)), closes [#6564](https://github.com/trycua/cua/issues/6564)

## [0.24.6](https://github.com/trycua/cua/compare/cua-spacesd-v0.24.5...cua-spacesd-v0.24.6) (2026-12-27)


### Bug Fixes

* **cua-spaces:** list agent runs without starting a process ([#10605](https://github.com/trycua/cua/issues/10605)) ([ce8d0dc](https://github.com/trycua/cua/commit/ce8d0dc4dcf1454bd52b59fdef205e8c38a8a8e2)), closes [#10341](https://github.com/trycua/cua/issues/10341)

## [0.24.5](https://github.com/trycua/cua/compare/cua-spacesd-v0.24.4...cua-spacesd-v0.24.5) (2026-12-27)


### Bug Fixes

* **cua-relay:** add HTTP security headers and normalize error responses ([#10596](https://github.com/trycua/cua/issues/10596)) ([cfa03dd](https://github.com/trycua/cua/commit/cfa03dd5cf8412959e5b01daa043a5f49e8c1474))

## [0.24.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.24.3...cua-spacesd-v0.24.4) (2026-12-27)


### Bug Fixes

* **cua-relay:** authenticate requests before parsing body or query ([#10583](https://github.com/trycua/cua/issues/10583)) ([d863cd5](https://github.com/trycua/cua/commit/d863cd5aa7bc1c3adce43c5743654741872a5792))

## [0.24.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.24.2...cua-spacesd-v0.24.3) (2026-12-26)


### Bug Fixes

* **agents:** stop overwriting saved Hermes configuration ([#10566](https://github.com/trycua/cua/issues/10566)) ([2ba6c31](https://github.com/trycua/cua/commit/2ba6c31596599a2939dbc3c17992d4786b900ad3))

## [0.24.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.24.1...cua-spacesd-v0.24.2) (2026-12-26)


### Bug Fixes

* **cua-spacesd:** verify upload durability and rewind failed writes ([#10538](https://github.com/trycua/cua/issues/10538)) ([84684de](https://github.com/trycua/cua/commit/84684de59b68d8257313d1728a6ddb15a7b089d6))

## [0.24.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.24.0...cua-spacesd-v0.24.1) (2026-12-26)


### Bug Fixes

* **cua-relay:** return structured computer_offline JSON on HTTP 502 and log rejections ([#10518](https://github.com/trycua/cua/issues/10518)) ([897e9be](https://github.com/trycua/cua/commit/897e9bedae1a77be69298498ee94fdb77825a27a))

## [0.24.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.23.4...cua-spacesd-v0.24.0) (2026-12-25)


### ⚠ BREAKING CHANGES

* **cua-driver:** `cua-driver kwin-capture` is removed. Exact window capture needs a compositor that can copy one window. GNOME and KDE refuse bring_to_front and foreground input at a window. Hyprland and Niri lose isolated background input and window positions. Window-scoped input from cua-spacesd on Hyprland is refused.

### Features

* **cua-driver:** standardize Linux Wayland on Portals, ext/wlr protocols and cua-compositor ([#10421](https://github.com/trycua/cua/issues/10421)) ([4cf1f15](https://github.com/trycua/cua/commit/4cf1f1561a70f597a9ff99cf72e4d984d6485d42))

## [0.23.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.23.3...cua-spacesd-v0.23.4) (2026-12-25)


### Performance Improvements

* **cua-driver:** replace heavy browser attach stack with lean CDP codemode wrapper ([#10380](https://github.com/trycua/cua/issues/10380)) ([25cbc01](https://github.com/trycua/cua/commit/25cbc01ce530c2db116b43c0e73c93691599c1cf))

## [0.23.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.23.2...cua-spacesd-v0.23.3) (2026-12-25)


### Bug Fixes

* **cua-driver:** say when parse_visual_regions cannot work, and stop one session's captures evicting another's ([#9677](https://github.com/trycua/cua/issues/9677)) ([39aa832](https://github.com/trycua/cua/commit/39aa83294a0879c36b7f27555d896678b892f04a))

## [0.23.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.23.1...cua-spacesd-v0.23.2) (2026-12-25)


### Bug Fixes

* **cua-spacesd:** stream niri desktops through the Wayland backend ([#9001](https://github.com/trycua/cua/issues/9001)) ([9cbe421](https://github.com/trycua/cua/commit/9cbe42171e92076ccdda1a5854a547ff3b07a7c9)), closes [#6111](https://github.com/trycua/cua/issues/6111)

## [0.23.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.23.0...cua-spacesd-v0.23.1) (2026-12-25)


### Bug Fixes

* **cua-driver:** close seven desktop bugs and type the platform interface ([#10340](https://github.com/trycua/cua/issues/10340)) ([2849801](https://github.com/trycua/cua/commit/28498017157daed6ef583f8e654138edead1d93e))

## [0.23.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.22.6...cua-spacesd-v0.23.0) (2026-12-24)


### ⚠ BREAKING CHANGES

* **cua-driver:** Use browser CDP for pages, click and press_key for gestures, get_desktop_state for display and pointer metadata, and set_agent_cursor for live cursor updates. Migrate Spaces, generated SDK bindings, CLI documentation, and test clients together.

### Features

* **cua-driver:** retire the page stack and consolidate desktop tools ([#10280](https://github.com/trycua/cua/issues/10280)) ([d283957](https://github.com/trycua/cua/commit/d2839575820c9eb8339412f42b1a704d81ee2919))

## [0.22.6](https://github.com/trycua/cua/compare/cua-spacesd-v0.22.5...cua-spacesd-v0.22.6) (2026-12-23)


### Bug Fixes

* **relay,mesh:** eliminate mesh netmap recomputation stalls and delivery gaps ([#10240](https://github.com/trycua/cua/issues/10240)) ([af4ccfb](https://github.com/trycua/cua/commit/af4ccfb9309918c896e761d7e67f69b453fcda02)), closes [#6041](https://github.com/trycua/cua/issues/6041)

## [0.22.5](https://github.com/trycua/cua/compare/cua-spacesd-v0.22.4...cua-spacesd-v0.22.5) (2026-12-23)


### Bug Fixes

* **cua-driver:** export Linux AT-SPI checked and expanded element states ([#10164](https://github.com/trycua/cua/issues/10164)) ([177cff4](https://github.com/trycua/cua/commit/177cff466d74a7f033b28fa9c7e940d345204671))

## [0.22.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.22.3...cua-spacesd-v0.22.4) (2026-12-23)


### Bug Fixes

* **cua-spacesd:** fall back when VideoToolbox rejects ConstrainedBaseline ([#10166](https://github.com/trycua/cua/issues/10166)) ([dd61822](https://github.com/trycua/cua/commit/dd6182287e479b068cb7f3ddb37cbd551db9a2d1)), closes [#7087](https://github.com/trycua/cua/issues/7087)

## [0.22.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.22.2...cua-spacesd-v0.22.3) (2026-12-22)


### Bug Fixes

* **cua-spacesd:** declare no frame reordering in the macOS H.264 SPS ([#10128](https://github.com/trycua/cua/issues/10128)) ([d4daf0c](https://github.com/trycua/cua/commit/d4daf0c8abc7c9ca33d7666fd35b908a1b8af703))

## [0.22.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.22.1...cua-spacesd-v0.22.2) (2026-12-22)


### Bug Fixes

* **cua-spacesd:** track clipboard writes in generation state ([#10087](https://github.com/trycua/cua/issues/10087)) ([2943182](https://github.com/trycua/cua/commit/29431825aa9b199f55a30d0d40b9af0f012b236d))

## [0.22.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.22.0...cua-spacesd-v0.22.1) (2026-12-22)


### Bug Fixes

* **deps:** bump rustls, cookie, and patchable Rust security deps ([#10042](https://github.com/trycua/cua/issues/10042)) ([adae146](https://github.com/trycua/cua/commit/adae146406f66b59243fe5e0803ceddd49150b6c))

## [0.22.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.21.0...cua-spacesd-v0.22.0) (2026-12-22)


### Features

* **cua-relay:** add pinned CORS and Cua Live companion phone routes ([#9987](https://github.com/trycua/cua/issues/9987)) ([053a8be](https://github.com/trycua/cua/commit/053a8be47daa2f89797cba39cd8fc9274dbd6b32))

## [0.21.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.20.0...cua-spacesd-v0.21.0) (2026-12-21)


### ⚠ BREAKING CHANGES

* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903))

### Features

* **cua-driver:** remove deprecated tools, Computer History, and obsolete options ([#9903](https://github.com/trycua/cua/issues/9903)) ([cac33bb](https://github.com/trycua/cua/commit/cac33bb5539dcc09d25b077e517ff92372b89ab2))

## [0.20.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.19.5...cua-spacesd-v0.20.0) (2026-12-19)


### Features

* **cua-driver:** unify local daemon transport with two-lane control stream and shared-memory frame ring ([#9829](https://github.com/trycua/cua/issues/9829)) ([00a34d0](https://github.com/trycua/cua/commit/00a34d0baf6a56c460b29d846f3fdcb7a6a5f2c5))

## [0.19.5](https://github.com/trycua/cua/compare/cua-spacesd-v0.19.4...cua-spacesd-v0.19.5) (2026-12-12)


### Bug Fixes

* **cua-driver:** restore parked macOS windows when agent displays close ([#9515](https://github.com/trycua/cua/issues/9515)) ([d653ece](https://github.com/trycua/cua/commit/d653ece4b4c7183967b751119abfd923858b3b19))

## [0.19.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.19.3...cua-spacesd-v0.19.4) (2026-12-12)


### Bug Fixes

* **cua-spacesd:** detect abstract-only X11 displays on Linux ([#9478](https://github.com/trycua/cua/issues/9478)) ([cabaaf9](https://github.com/trycua/cua/commit/cabaaf9ad8ee8592a8694e90db23cdb38c16bccd))

## [0.19.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.19.2...cua-spacesd-v0.19.3) (2026-12-12)


### Bug Fixes

* **cua-spacesd:** use the published x64 executable on Windows ARM64 ([#9477](https://github.com/trycua/cua/issues/9477)) ([6889bcf](https://github.com/trycua/cua/commit/6889bcf91d38a4307ae05a933d000069175e7347))

## [0.19.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.19.1...cua-spacesd-v0.19.2) (2026-12-12)


### Bug Fixes

* **cua-spacesd:** resolve the focused macOS window for GetTree and Find ([#9455](https://github.com/trycua/cua/issues/9455)) ([762689d](https://github.com/trycua/cua/commit/762689d73b27db15b52cac27539360b03b45a687))

## [0.19.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.19.0...cua-spacesd-v0.19.1) (2026-12-09)


### Bug Fixes

* **cua-auth:** fall back to Windows DPAPI when Credential Manager refuses writes ([#9312](https://github.com/trycua/cua/issues/9312)) ([651eb0a](https://github.com/trycua/cua/commit/651eb0adfe3591d39092d8d32ace8aac2dfe90a3))

## [0.19.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.18.2...cua-spacesd-v0.19.0) (2026-12-02)


### ⚠ BREAKING CHANGES

* **cua-driver:** removed the `escalate_session` and `get_session_state` MCP tools and SDK methods, the `EscalateSessionInput`, `GetSessionStateInput` and `EscalationReason` types, the `escalation_reason` and `escalation_detail` fields of the `start_session` result, the `experimental_pip` and `experimental_pip_geometry` config keys, and the picture-in-picture preview window.

### Features

* **connections:** one Connections list driven by a provider registry ([#6134](https://github.com/trycua/cua/issues/6134)) ([74ff486](https://github.com/trycua/cua/commit/74ff486506e5e203b3a6fd371931ed717a405dba))
* **cua-driver:** add a niri compositor adapter for Linux Wayland ([#6209](https://github.com/trycua/cua/issues/6209)) ([33a57bb](https://github.com/trycua/cua/commit/33a57bb0a82dd31dfab0cbbb43da06d60e242ee7))
* **cua-driver:** hide a cursor's session label with set_agent_cursor_badge ([#8680](https://github.com/trycua/cua/issues/8680)) ([e71e5c3](https://github.com/trycua/cua/commit/e71e5c39847bc23a2c92fddb3f4bb8ae997007d0))
* **cua-driver:** remove picture-in-picture preview and deprecated session tools ([#7481](https://github.com/trycua/cua/issues/7481)) ([d2fb9e2](https://github.com/trycua/cua/commit/d2fb9e24f0fdf2673aa89911b859bd2661311c14))
* **cua-relay:** drain connections on SIGTERM before closing tunnels ([#8310](https://github.com/trycua/cua/issues/8310)) ([64886ef](https://github.com/trycua/cua/commit/64886ef8b44eece42e4a77f406d8c04186d31fb2))
* **cua-relay:** expose boot id and start time on /healthz ([#8308](https://github.com/trycua/cua/issues/8308)) ([c9472c2](https://github.com/trycua/cua/commit/c9472c2d2294ade654380af45a7b013a01fd97be))
* **relay,spacesd:** a removed computer deletes its Spaces when it next comes online (CUA-3479) ([#6532](https://github.com/trycua/cua/issues/6532)) ([e7e78c8](https://github.com/trycua/cua/commit/e7e78c8217b126e4bd02ff67ef7d733d11ec243f))
* **relay:** default Space settings and detach-not-delete for removed computers (CUA-3413) ([#6504](https://github.com/trycua/cua/issues/6504)) ([7e86b3e](https://github.com/trycua/cua/commit/7e86b3ea54412dace87954a67312dc3f0dcd399b))
* **relay:** keep path mode beside a host domain, send old share links to their origin ([#6061](https://github.com/trycua/cua/issues/6061)) ([8ed5bd3](https://github.com/trycua/cua/commit/8ed5bd3c5d041cb24428e57bceef7f5224b11374))
* **relay:** strict device approval for phones only (CUA_RELAY_DEVICE_REQUIRE_APPROVAL=phones) ([#6452](https://github.com/trycua/cua/issues/6452)) ([3271e51](https://github.com/trycua/cua/commit/3271e514e91daa58847297d9d7f25e4138e5e4eb))
* **spaces-macos:** Cua Driver built into Cua Spaces (CUA-2771, CUA-2775) ([#6505](https://github.com/trycua/cua/issues/6505)) ([b5125d2](https://github.com/trycua/cua/commit/b5125d2eaf2463b7bbac219b19fd281420213e1a))
* **spaces-macos:** install-local.sh --development for fast dev-loop builds ([#7019](https://github.com/trycua/cua/issues/7019)) ([7f9f5c2](https://github.com/trycua/cua/commit/7f9f5c20440510a999851010c00034d2afd433d1))
* **spaces:** ask first, CI runners, TCP shares, secure networks and the phone app, behind experiments ([#6355](https://github.com/trycua/cua/issues/6355)) ([8cfff8e](https://github.com/trycua/cua/commit/8cfff8ef0e4a904c1534eac44cea3d65e741e6fd))
* **spaces:** Child Spaces and Warm start are always on, their Labs switches are gone (CUA-3751) ([#6873](https://github.com/trycua/cua/issues/6873)) ([57942a0](https://github.com/trycua/cua/commit/57942a0e67625dffe0f79f9ea146395ff1cdac53))
* **spaces:** keep the Volume on all your machines, started by the daemon ([#6286](https://github.com/trycua/cua/issues/6286)) ([e6a88bf](https://github.com/trycua/cua/commit/e6a88bf12766b6ab85e4ab51aac6e5007588e747))
* **spaces:** pick up where you left off in the first run (CUA-3319) ([#6463](https://github.com/trycua/cua/issues/6463)) ([a79ecf8](https://github.com/trycua/cua/commit/a79ecf8dddf225d11367360cc2dfcf6a9c135340))
* **spaces:** Secure Spaces, child Spaces, conformance, space jobs and the macOS developer-tools image, behind experiments ([#6306](https://github.com/trycua/cua/issues/6306)) ([4715a72](https://github.com/trycua/cua/commit/4715a723a450610cdf77f688776c1fdd40660149))
* **spaces:** show a child Space's window in the parent's Stream section and stream it directly from the child ([#6819](https://github.com/trycua/cua/issues/6819)) ([5f09d89](https://github.com/trycua/cua/commit/5f09d890ad10a68c02de0cfd4e3fe24096537059))
* **spaces:** the new setup prepares the first Space while you set up, behind Labs (CUA-2851) ([#6360](https://github.com/trycua/cua/issues/6360)) ([2829e00](https://github.com/trycua/cua/commit/2829e00b180dfb08ca5ff4cbd7c95e0a14ad3409))
* **spaces:** warm pools, a prepared Linux Space and agent harnesses ready in about one second (behind the warm-pools experiment) ([#6472](https://github.com/trycua/cua/issues/6472)) ([d592250](https://github.com/trycua/cua/commit/d592250ea79f607f948b13de8fa557f8299d673b))
* **spaces:** Windows Spaces on nested AWS KVM hosts (windows-kvm experiment, off by default) ([#6358](https://github.com/trycua/cua/issues/6358)) ([6bdfdc5](https://github.com/trycua/cua/commit/6bdfdc53972063fa1def9cc8886d627404c53ffe))


### Bug Fixes

* **ci:** quarantine the linux-kvm concurrent flake, fix the TCC seed lock and the Windows portmap pick ([#6365](https://github.com/trycua/cua/issues/6365)) ([16d5681](https://github.com/trycua/cua/commit/16d568184853eea3ea717f67a035b43527c1315b))
* **cluster:** GPU jobs are admitted by free video memory and run on Windows hosts ([#6943](https://github.com/trycua/cua/issues/6943)) ([c62abf3](https://github.com/trycua/cua/commit/c62abf39ba407f385701b0a82a5a4d8b8eacc426))
* **cua-driver:** admit any native Wayland app to Hyprland background input ([#6706](https://github.com/trycua/cua/issues/6706)) ([895aec7](https://github.com/trycua/cua/commit/895aec7e51b0409b2b22c958920d52c22b0d2b03))
* **cua-driver:** build every Windows crate against windows 0.61 ([#8444](https://github.com/trycua/cua/issues/8444)) ([d0e4f4d](https://github.com/trycua/cua/commit/d0e4f4dc4e734affa6a1aca1464deddf55a71763))
* **cua-driver:** declare libxkbcommon ourselves so no linker adds a 1.0 requirement ([#9139](https://github.com/trycua/cua/issues/9139)) ([ec1f848](https://github.com/trycua/cua/commit/ec1f848c85207e44ccca271a2d4394b29e54a7be))
* **cua-driver:** find a macOS app by any name it ships, without guessing ([#6657](https://github.com/trycua/cua/issues/6657)) ([22d8c1b](https://github.com/trycua/cua/commit/22d8c1b9867fa2cf1dff32e28d577f953144266f))
* **cua-driver:** give KWin windows exact bounds, stacking, capture and bring_to_front ([#6820](https://github.com/trycua/cua/issues/6820)) ([5ee57ab](https://github.com/trycua/cua/commit/5ee57ab5bba333f33e48df787b77d997cc1e8019))
* **cua-driver:** initialize recording hooks for embedded platform registries ([#5785](https://github.com/trycua/cua/issues/5785)) ([0a05cd4](https://github.com/trycua/cua/commit/0a05cd40069594f02738bc2f4ac6f6bc0dc6390d))
* **cua-driver:** keep a session's last use on its lifecycle record ([#6773](https://github.com/trycua/cua/issues/6773)) ([94e3d18](https://github.com/trycua/cua/commit/94e3d186262431c30cdf0891231eeee55909398e))
* **cua-driver:** list bound tabs in the order the browser reports them ([#5527](https://github.com/trycua/cua/issues/5527)) ([59eace1](https://github.com/trycua/cua/commit/59eace173488fca6e871b5226d3d6f17120d93a8))
* **cua-driver:** load libxkbcommon's 1.0 text functions at run time so the driver starts on Ubuntu 20.04 ([#6498](https://github.com/trycua/cua/issues/6498)) ([b9e38d1](https://github.com/trycua/cua/commit/b9e38d1ac1eb9e5683e0b7394ecf50b360da2881))
* **cua-driver:** rank macOS list_windows z_index by live stacking ([#8158](https://github.com/trycua/cua/issues/8158)) ([9d8bb07](https://github.com/trycua/cua/commit/9d8bb07cef136d8d0add2f6282b05d76a7fbd9b1))
* **cua-driver:** report why a Windows key press stalled, and what the doctor's form read ([#8627](https://github.com/trycua/cua/issues/8627)) ([3151ed0](https://github.com/trycua/cua/commit/3151ed03b798aa88bf22cf5b8e578be6a6352f69))
* **cua-driver:** share the keyring history key provider in cua-driver-core ([#5895](https://github.com/trycua/cua/issues/5895)) ([e9c8478](https://github.com/trycua/cua/commit/e9c847820bcafe7559742bd32f68162754efd506))
* **cua-mesh:** a failed dial no longer answers for a peer that came online since ([#6479](https://github.com/trycua/cua/issues/6479)) ([ebf96e5](https://github.com/trycua/cua/commit/ebf96e5ff17a12d92f67f7d32a740662a1bc435c))
* **cua-relay:** mint a new service token on a 401 and refresh at half-life (CUA-2959) ([#6348](https://github.com/trycua/cua/issues/6348)) ([eed1e78](https://github.com/trycua/cua/commit/eed1e7830867fbb3f11f209979897a0ac76fa9fb))
* **cua-relay:** Spaces API errors never repeat the request URL (it can carry an account id) (CUA-2339) ([#5997](https://github.com/trycua/cua/issues/5997)) ([243fae0](https://github.com/trycua/cua/commit/243fae03ec542f25b5b2f7e9bbcc4ba0aec26937))
* **cua-relay:** the per-token computer limit holds when joins race ([#6391](https://github.com/trycua/cua/issues/6391)) ([83b9449](https://github.com/trycua/cua/commit/83b94491d637cbb416844e18ee713f8e9959a3cd))
* **cua-spacesd-doctor:** retry input.type once when nothing reached the entry ([#7290](https://github.com/trycua/cua/issues/7290)) ([6e7a5a4](https://github.com/trycua/cua/commit/6e7a5a4e0c3717eb2d12e2e81ae4dde9c6ba3126))
* **cua-spacesd-doctor:** type into the form only after its entry holds keyboard focus ([#7322](https://github.com/trycua/cua/issues/7322)) ([0470fc6](https://github.com/trycua/cua/commit/0470fc64e2ad0486b655182a5cc6321711378223))
* **cua-spacesd:** a file write on the Cua Volume mount no longer fails after the file is in place ([#6322](https://github.com/trycua/cua/issues/6322)) ([8c55aa4](https://github.com/trycua/cua/commit/8c55aa4ca8b998c0198625b4df517c5987ecfb0e))
* **cua-spacesd:** drain refused /files upload bodies so the reply is not reset ([#6464](https://github.com/trycua/cua/issues/6464)) ([5e3c961](https://github.com/trycua/cua/commit/5e3c9612a1c462684cf79b88a428bb2bcddc3376))
* **cua-spacesd:** enable the windows KeyboardAndMouse feature the desktop crate uses ([#8483](https://github.com/trycua/cua/issues/8483)) ([85064e1](https://github.com/trycua/cua/commit/85064e1f98d35bc5ec75d301d2b920ab36e21df7))
* **cua-spacesd:** end driver sessions idle past their five-minute TTL ([#6284](https://github.com/trycua/cua/issues/6284)) ([f118bca](https://github.com/trycua/cua/commit/f118bca8aa80b9628344e56dbbec4dd4fd0358ab))
* **cua-spacesd:** keep the doctor's token out of the probes it spawns ([#6488](https://github.com/trycua/cua/issues/6488)) ([effe7a5](https://github.com/trycua/cua/commit/effe7a5ab279cc6d02404cebd42806a7bc81c699))
* **cua-spacesd:** note that the release build installs cross targets for the pinned toolchain ([#7578](https://github.com/trycua/cua/issues/7578)) ([fccd2eb](https://github.com/trycua/cua/commit/fccd2eb27faab70b3a6b7b3cc7a4d840b4f914fd))
* **cua-spacesd:** probe hardware encoders off the GetCapabilities path ([#8161](https://github.com/trycua/cua/issues/8161)) ([9346cab](https://github.com/trycua/cua/commit/9346cabc2e0614a2ec9d9b629ab0db39b44db4bb))
* **cua-spacesd:** refuse a rootless Xwayland desktop instead of streaming black ([#8137](https://github.com/trycua/cua/issues/8137)) ([7ef9b7a](https://github.com/trycua/cua/commit/7ef9b7ac17247c4f47c21bad47c9f1e448c8bc15)), closes [#5236](https://github.com/trycua/cua/issues/5236)
* **cua-spacesd:** remove the agent sandbox even when its setup fails ([#7232](https://github.com/trycua/cua/issues/7232)) ([7b8de09](https://github.com/trycua/cua/commit/7b8de092587a04926919b52e2dcb472a4e9e947a))
* **cua-spacesd:** request a keyframe while a viewer waits for one ([#7415](https://github.com/trycua/cua/issues/7415)) ([a8fa23c](https://github.com/trycua/cua/commit/a8fa23c124923a8889dd3cb3d35eb8aa0235ff0d))
* **cua-spacesd:** send desktop Super chords through the desktop scope ([#8143](https://github.com/trycua/cua/issues/8143)) ([d9dcb1e](https://github.com/trycua/cua/commit/d9dcb1ee770fce99b531a85d4989d81ade098639)), closes [#5344](https://github.com/trycua/cua/issues/5344)
* **cua-spacesd:** stop capture leases outside the locks their callbacks take ([#8086](https://github.com/trycua/cua/issues/8086)) ([eca3156](https://github.com/trycua/cua/commit/eca3156e213d2ba6ede7b21ff63974c6a6dd3412))
* **cua-spacesd:** stream the picture when the desktop audio cannot start ([#6400](https://github.com/trycua/cua/issues/6400)) ([0571c14](https://github.com/trycua/cua/commit/0571c14d9cb4c84886b3994392683de579502340))
* **cua-spacesd:** wait for each VideoToolbox frame on macOS so encoder surfaces do not pile up ([#6621](https://github.com/trycua/cua/issues/6621)) ([d81ab3e](https://github.com/trycua/cua/commit/d81ab3e3b291029100f83b9273f49ca03c6dad25))
* **cua-vmm:** run the engine helper's chroot from PATH and build sandbox overlays on 24.04 ([#7409](https://github.com/trycua/cua/issues/7409)) ([10cd739](https://github.com/trycua/cua/commit/10cd739d46db34a0373245531c8219babf606c1f))
* **mesh:** honour 429 Retry-After, send a client version, retire a taken-over identity; relay holds refused connects (CUA-2362) ([#6016](https://github.com/trycua/cua/issues/6016)) ([87650e1](https://github.com/trycua/cua/commit/87650e144354783f0d9cee17f48e4f91bd2fdd41))
* **relay:** an expired sign-in proof names the clock ([#6248](https://github.com/trycua/cua/issues/6248)) ([189df9d](https://github.com/trycua/cua/commit/189df9d24f963d210812e473f1186d9bfd857329))
* **relay:** cut per-connection memory and give freed memory back ([#8314](https://github.com/trycua/cua/issues/8314)) ([4fd73dd](https://github.com/trycua/cua/commit/4fd73ddca26415f67a5daed89e71530775c12633))
* **relay:** map recomputation and device sessions no longer stall the async runtime (CUA-2323) ([#6004](https://github.com/trycua/cua/issues/6004)) ([95bff39](https://github.com/trycua/cua/commit/95bff3975a7d417b6e06b3d4c30f63c2280bb76d))
* **relay:** move state persistence off the request path (CUA-4413) ([#8608](https://github.com/trycua/cua/issues/8608)) ([6f47336](https://github.com/trycua/cua/commit/6f4733653c70e54d1e31b7dc5217c7578dcd4dc8))
* **relay:** refresh the service token in the background; no lock across network calls (CUA-4415) ([#8614](https://github.com/trycua/cua/issues/8614)) ([5f2a04f](https://github.com/trycua/cua/commit/5f2a04f66a60fe5c7021afc555d138619fabd584))
* **relay:** retry Spaces API connect errors, keep warm connections (CUA-4952) ([#9050](https://github.com/trycua/cua/issues/9050)) ([0775213](https://github.com/trycua/cua/commit/0775213ef22aa0d6bed3d01e5bbaeaa814cf1239))
* **relay:** signing keys refresh in the background, never on the request path (CUA-2323) ([#5993](https://github.com/trycua/cua/issues/5993)) ([83601bc](https://github.com/trycua/cua/commit/83601bca086cdf41aad251913b9135d3c65e9ed4))
* **relay:** size the client stream budget to the memory limit, add memory and stream gauges (CUA-3138) ([#6379](https://github.com/trycua/cua/issues/6379)) ([4e5a10e](https://github.com/trycua/cua/commit/4e5a10e78e8fe4040dc9d4ef1d16a84544c27ae6))
* **relay:** stop machines retrying a refused token every few seconds ([#8302](https://github.com/trycua/cua/issues/8302)) ([83d9eab](https://github.com/trycua/cua/commit/83d9eab3bb81ac26bc6c993e7911f70da43f932a))
* **spaces:** Cua Driver runs after the new first run, whatever the Mac shares (CUA-3485) ([#6534](https://github.com/trycua/cua/issues/6534)) ([97eabde](https://github.com/trycua/cua/commit/97eabde88dd1fdf4548dbe2d12af8396211ff4ff))
* **spacesd:** keep jemalloc out of the cua-spacesd build ([#8349](https://github.com/trycua/cua/issues/8349)) ([2b73a16](https://github.com/trycua/cua/commit/2b73a16dfe703e78ec823e71d9120f1785d4c835))
* **spacesd:** let a shared Space's editors act as agents (CUA-1750) ([#5291](https://github.com/trycua/cua/issues/5291)) ([403d762](https://github.com/trycua/cua/commit/403d762ac4e712281c0a7101f20d1866a9df9ae9))
* **spacesd:** teleport lands a Chrome session in one profile and launches the guest's Chromium (CUA-2853) ([#6180](https://github.com/trycua/cua/issues/6180)) ([dbf08f7](https://github.com/trycua/cua/commit/dbf08f753422fad92a6eef0093dfe5a5dd95f1f7))
* **spacesd:** volume attach no longer deadlocks a 1 vCPU Space ([#6565](https://github.com/trycua/cua/issues/6565)) ([8a708ab](https://github.com/trycua/cua/commit/8a708abf6a60b76894df8d95ff94450436a3032f))
* **spaces:** every agent message is appended to the thread, child Spaces work from inside a Space, and child agents show in the chat ([#6733](https://github.com/trycua/cua/issues/6733)) ([515371a](https://github.com/trycua/cua/commit/515371a48a616aea3bba5f0ea13e0863c8a26041))
* **spaces:** explain a refused new computer and offer a code from another computer ([#6710](https://github.com/trycua/cua/issues/6710)) ([327f41c](https://github.com/trycua/cua/commit/327f41c89be3e8209a4bfc3b5785cb423f97de9c))
* **spaces:** honest numbers in a Space's resources dialog ([#6058](https://github.com/trycua/cua/issues/6058)) ([9c7d8b5](https://github.com/trycua/cua/commit/9c7d8b5c4a4e945f0c2c740166a02787b13ba03f))
* **spaces:** never show an empty Spaces page while computers are still answering ([#5905](https://github.com/trycua/cua/issues/5905)) ([a0f98b1](https://github.com/trycua/cua/commit/a0f98b1a35dcce9aac11653efab82a9972484aad))
* **spaces:** reach macOS VMs over vsock, not Local Network or VPN routes (CUA-3139) ([#6380](https://github.com/trycua/cua/issues/6380)) ([37af9df](https://github.com/trycua/cua/commit/37af9dffdd0a79d9bcbcee0667832272b556435a))
* **spaces:** retry 'too many requests' and say so in plain words (CUA-2275) ([#5929](https://github.com/trycua/cua/issues/5929)) ([c421b1c](https://github.com/trycua/cua/commit/c421b1caa948c3f54f72425d70c0891ac08074d0))
* **spaces:** say computers in use at once for the plan limit (CUA-3690) ([#6790](https://github.com/trycua/cua/issues/6790)) ([891ccb7](https://github.com/trycua/cua/commit/891ccb7153dde86f6219da719c583d2de0b88b14))
* **teams:** say a device waits for approval instead of "still starting" (CUA-2835) ([#6168](https://github.com/trycua/cua/issues/6168)) ([8e314e4](https://github.com/trycua/cua/commit/8e314e40971804663868359c89cda7f7cfc80b65))
* **volume:** a stalled sync never hangs an agent start or the mount (CUA-4002) ([#7237](https://github.com/trycua/cua/issues/7237)) ([7f4a358](https://github.com/trycua/cua/commit/7f4a35873a00a101563394f54f8497d1288a3c8b))
* **windows:** no firewall prompt for cua and cua-spacesd, and a real publisher name ([#6558](https://github.com/trycua/cua/issues/6558)) ([0d196ad](https://github.com/trycua/cua/commit/0d196ad7669848951b7f5fa336af01e3f571d1f8))


### Performance Improvements

* **cua-ci:** build cua-ci beside cua-sdk, not after it (CUA-3971) ([#7240](https://github.com/trycua/cua/issues/7240)) ([1d23545](https://github.com/trycua/cua/commit/1d23545a03689800046f5fd7ecf78c3d128dec61))
* **cua:** split cua-daemon into cua-daemon-core and the server (CUA-3971) ([#7214](https://github.com/trycua/cua/issues/7214)) ([9058fbe](https://github.com/trycua/cua/commit/9058fbe9f873c5ccc038a8350472045869275895))

## [0.18.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.18.1...cua-spacesd-v0.18.2) (2026-12-02)


### Bug Fixes

* **cua-driver:** declare libxkbcommon ourselves so no linker adds a 1.0 requirement ([#9139](https://github.com/trycua/cua/issues/9139)) ([ec1f848](https://github.com/trycua/cua/commit/ec1f848c85207e44ccca271a2d4394b29e54a7be))

## [0.18.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.18.0...cua-spacesd-v0.18.1) (2026-12-02)


### Bug Fixes

* **relay:** retry Spaces API connect errors, keep warm connections (CUA-4952) ([#9050](https://github.com/trycua/cua/issues/9050)) ([0775213](https://github.com/trycua/cua/commit/0775213ef22aa0d6bed3d01e5bbaeaa814cf1239))

## [0.18.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.17.7...cua-spacesd-v0.18.0) (2026-11-26)


### Features

* **cua-driver:** hide a cursor's session label with set_agent_cursor_badge ([#8680](https://github.com/trycua/cua/issues/8680)) ([e71e5c3](https://github.com/trycua/cua/commit/e71e5c39847bc23a2c92fddb3f4bb8ae997007d0))

## [0.17.7](https://github.com/trycua/cua/compare/cua-spacesd-v0.17.6...cua-spacesd-v0.17.7) (2026-11-24)


### Bug Fixes

* **cua-driver:** report why a Windows key press stalled, and what the doctor's form read ([#8627](https://github.com/trycua/cua/issues/8627)) ([3151ed0](https://github.com/trycua/cua/commit/3151ed03b798aa88bf22cf5b8e578be6a6352f69))

## [0.17.6](https://github.com/trycua/cua/compare/cua-spacesd-v0.17.5...cua-spacesd-v0.17.6) (2026-11-23)


### Bug Fixes

* **relay:** refresh the service token in the background; no lock across network calls (CUA-4415) ([#8614](https://github.com/trycua/cua/issues/8614)) ([5f2a04f](https://github.com/trycua/cua/commit/5f2a04f66a60fe5c7021afc555d138619fabd584))

## [0.17.5](https://github.com/trycua/cua/compare/cua-spacesd-v0.17.4...cua-spacesd-v0.17.5) (2026-11-23)


### Bug Fixes

* **relay:** move state persistence off the request path (CUA-4413) ([#8608](https://github.com/trycua/cua/issues/8608)) ([6f47336](https://github.com/trycua/cua/commit/6f4733653c70e54d1e31b7dc5217c7578dcd4dc8))

## [0.17.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.17.3...cua-spacesd-v0.17.4) (2026-11-21)


### Bug Fixes

* **cua-spacesd:** enable the windows KeyboardAndMouse feature the desktop crate uses ([#8483](https://github.com/trycua/cua/issues/8483)) ([85064e1](https://github.com/trycua/cua/commit/85064e1f98d35bc5ec75d301d2b920ab36e21df7))

## [0.17.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.17.2...cua-spacesd-v0.17.3) (2026-11-21)


### Bug Fixes

* **cua-driver:** build every Windows crate against windows 0.61 ([#8444](https://github.com/trycua/cua/issues/8444)) ([d0e4f4d](https://github.com/trycua/cua/commit/d0e4f4dc4e734affa6a1aca1464deddf55a71763))

## [0.17.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.17.1...cua-spacesd-v0.17.2) (2026-11-20)


### Bug Fixes

* **spacesd:** keep jemalloc out of the cua-spacesd build ([#8349](https://github.com/trycua/cua/issues/8349)) ([2b73a16](https://github.com/trycua/cua/commit/2b73a16dfe703e78ec823e71d9120f1785d4c835))

## [0.17.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.17.0...cua-spacesd-v0.17.1) (2026-11-20)


### Bug Fixes

* **relay:** cut per-connection memory and give freed memory back ([#8314](https://github.com/trycua/cua/issues/8314)) ([4fd73dd](https://github.com/trycua/cua/commit/4fd73ddca26415f67a5daed89e71530775c12633))
* **relay:** stop machines retrying a refused token every few seconds ([#8302](https://github.com/trycua/cua/issues/8302)) ([83d9eab](https://github.com/trycua/cua/commit/83d9eab3bb81ac26bc6c993e7911f70da43f932a))

## [0.17.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.16.6...cua-spacesd-v0.17.0) (2026-11-20)


### Features

* **cua-relay:** drain connections on SIGTERM before closing tunnels ([#8310](https://github.com/trycua/cua/issues/8310)) ([64886ef](https://github.com/trycua/cua/commit/64886ef8b44eece42e4a77f406d8c04186d31fb2))
* **cua-relay:** expose boot id and start time on /healthz ([#8308](https://github.com/trycua/cua/issues/8308)) ([c9472c2](https://github.com/trycua/cua/commit/c9472c2d2294ade654380af45a7b013a01fd97be))

## [0.16.6](https://github.com/trycua/cua/compare/cua-spacesd-v0.16.5...cua-spacesd-v0.16.6) (2026-11-20)


### Bug Fixes

* **cua-spacesd:** stop capture leases outside the locks their callbacks take ([#8086](https://github.com/trycua/cua/issues/8086)) ([eca3156](https://github.com/trycua/cua/commit/eca3156e213d2ba6ede7b21ff63974c6a6dd3412))

## [0.16.5](https://github.com/trycua/cua/compare/cua-spacesd-v0.16.4...cua-spacesd-v0.16.5) (2026-11-19)


### Bug Fixes

* **cua-driver:** rank macOS list_windows z_index by live stacking ([#8158](https://github.com/trycua/cua/issues/8158)) ([9d8bb07](https://github.com/trycua/cua/commit/9d8bb07cef136d8d0add2f6282b05d76a7fbd9b1))

## [0.16.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.16.3...cua-spacesd-v0.16.4) (2026-11-19)


### Bug Fixes

* **relay:** size the client stream budget to the memory limit, add memory and stream gauges (CUA-3138) ([#6379](https://github.com/trycua/cua/issues/6379)) ([4e5a10e](https://github.com/trycua/cua/commit/4e5a10e78e8fe4040dc9d4ef1d16a84544c27ae6))

## [0.16.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.16.2...cua-spacesd-v0.16.3) (2026-11-18)


### Bug Fixes

* **cua-spacesd:** probe hardware encoders off the GetCapabilities path ([#8161](https://github.com/trycua/cua/issues/8161)) ([9346cab](https://github.com/trycua/cua/commit/9346cabc2e0614a2ec9d9b629ab0db39b44db4bb))

## [0.16.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.16.1...cua-spacesd-v0.16.2) (2026-11-18)


### Bug Fixes

* **cua-spacesd:** send desktop Super chords through the desktop scope ([#8143](https://github.com/trycua/cua/issues/8143)) ([d9dcb1e](https://github.com/trycua/cua/commit/d9dcb1ee770fce99b531a85d4989d81ade098639)), closes [#5344](https://github.com/trycua/cua/issues/5344)

## [0.16.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.16.0...cua-spacesd-v0.16.1) (2026-11-13)


### Bug Fixes

* **cua-spacesd:** note that the release build installs cross targets for the pinned toolchain ([#7578](https://github.com/trycua/cua/issues/7578)) ([fccd2eb](https://github.com/trycua/cua/commit/fccd2eb27faab70b3a6b7b3cc7a4d840b4f914fd))

## [0.16.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.15.5...cua-spacesd-v0.16.0) (2026-11-13)


### ⚠ BREAKING CHANGES

* **cua-driver:** removed the `escalate_session` and `get_session_state` MCP tools and SDK methods, the `EscalateSessionInput`, `GetSessionStateInput` and `EscalationReason` types, the `escalation_reason` and `escalation_detail` fields of the `start_session` result, the `experimental_pip` and `experimental_pip_geometry` config keys, and the picture-in-picture preview window.

### Features

* **cua-driver:** remove picture-in-picture preview and deprecated session tools ([#7481](https://github.com/trycua/cua/issues/7481)) ([d2fb9e2](https://github.com/trycua/cua/commit/d2fb9e24f0fdf2673aa89911b859bd2661311c14))

## [0.15.5](https://github.com/trycua/cua/compare/cua-spacesd-v0.15.4...cua-spacesd-v0.15.5) (2026-11-12)


### Bug Fixes

* **cua-driver:** load libxkbcommon's 1.0 text functions at run time so the driver starts on Ubuntu 20.04 ([#6498](https://github.com/trycua/cua/issues/6498)) ([b9e38d1](https://github.com/trycua/cua/commit/b9e38d1ac1eb9e5683e0b7394ecf50b360da2881))

## [0.15.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.15.3...cua-spacesd-v0.15.4) (2026-11-12)


### Bug Fixes

* **cua-spacesd:** request a keyframe while a viewer waits for one ([#7415](https://github.com/trycua/cua/issues/7415)) ([a8fa23c](https://github.com/trycua/cua/commit/a8fa23c124923a8889dd3cb3d35eb8aa0235ff0d))

## [0.15.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.15.2...cua-spacesd-v0.15.3) (2026-11-12)


### Bug Fixes

* **cua-vmm:** run the engine helper's chroot from PATH and build sandbox overlays on 24.04 ([#7409](https://github.com/trycua/cua/issues/7409)) ([10cd739](https://github.com/trycua/cua/commit/10cd739d46db34a0373245531c8219babf606c1f))

## [0.15.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.15.1...cua-spacesd-v0.15.2) (2026-11-11)


### Bug Fixes

* **cua-spacesd-doctor:** type into the form only after its entry holds keyboard focus ([#7322](https://github.com/trycua/cua/issues/7322)) ([0470fc6](https://github.com/trycua/cua/commit/0470fc64e2ad0486b655182a5cc6321711378223))

## [0.15.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.15.0...cua-spacesd-v0.15.1) (2026-11-10)


### Bug Fixes

* **cua-spacesd-doctor:** retry input.type once when nothing reached the entry ([#7290](https://github.com/trycua/cua/issues/7290)) ([6e7a5a4](https://github.com/trycua/cua/commit/6e7a5a4e0c3717eb2d12e2e81ae4dde9c6ba3126))


### Performance Improvements

* **cua-ci:** build cua-ci beside cua-sdk, not after it (CUA-3971) ([#7240](https://github.com/trycua/cua/issues/7240)) ([1d23545](https://github.com/trycua/cua/commit/1d23545a03689800046f5fd7ecf78c3d128dec61))

## [0.15.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.14.0...cua-spacesd-v0.15.0) (2026-11-10)


### Features

* **spaces:** show a child Space's window in the parent's Stream section and stream it directly from the child ([#6819](https://github.com/trycua/cua/issues/6819)) ([5f09d89](https://github.com/trycua/cua/commit/5f09d890ad10a68c02de0cfd4e3fe24096537059))


### Bug Fixes

* **cua-spacesd:** remove the agent sandbox even when its setup fails ([#7232](https://github.com/trycua/cua/issues/7232)) ([7b8de09](https://github.com/trycua/cua/commit/7b8de092587a04926919b52e2dcb472a4e9e947a))
* **volume:** a stalled sync never hangs an agent start or the mount (CUA-4002) ([#7237](https://github.com/trycua/cua/issues/7237)) ([7f4a358](https://github.com/trycua/cua/commit/7f4a35873a00a101563394f54f8497d1288a3c8b))


### Performance Improvements

* **cua:** split cua-daemon into cua-daemon-core and the server (CUA-3971) ([#7214](https://github.com/trycua/cua/issues/7214)) ([9058fbe](https://github.com/trycua/cua/commit/9058fbe9f873c5ccc038a8350472045869275895))

## [0.14.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.13.0...cua-spacesd-v0.14.0) (2026-11-10)


### Features

* **spaces:** Child Spaces and Warm start are always on, their Labs switches are gone (CUA-3751) ([#6873](https://github.com/trycua/cua/issues/6873)) ([57942a0](https://github.com/trycua/cua/commit/57942a0e67625dffe0f79f9ea146395ff1cdac53))

## [0.13.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.12.8...cua-spacesd-v0.13.0) (2026-11-09)


### Features

* **spaces-macos:** install-local.sh --development for fast dev-loop builds ([#7019](https://github.com/trycua/cua/issues/7019)) ([7f9f5c2](https://github.com/trycua/cua/commit/7f9f5c20440510a999851010c00034d2afd433d1))

## [0.12.8](https://github.com/trycua/cua/compare/cua-spacesd-v0.12.7...cua-spacesd-v0.12.8) (2026-11-09)


### Bug Fixes

* **cluster:** GPU jobs are admitted by free video memory and run on Windows hosts ([#6943](https://github.com/trycua/cua/issues/6943)) ([c62abf3](https://github.com/trycua/cua/commit/c62abf39ba407f385701b0a82a5a4d8b8eacc426))

## [0.12.7](https://github.com/trycua/cua/compare/cua-spacesd-v0.12.6...cua-spacesd-v0.12.7) (2026-11-07)


### Bug Fixes

* **cua-driver:** give KWin windows exact bounds, stacking, capture and bring_to_front ([#6820](https://github.com/trycua/cua/issues/6820)) ([5ee57ab](https://github.com/trycua/cua/commit/5ee57ab5bba333f33e48df787b77d997cc1e8019))

## [0.12.6](https://github.com/trycua/cua/compare/cua-spacesd-v0.12.5...cua-spacesd-v0.12.6) (2026-11-07)


### Bug Fixes

* **spaces:** every agent message is appended to the thread, child Spaces work from inside a Space, and child agents show in the chat ([#6733](https://github.com/trycua/cua/issues/6733)) ([515371a](https://github.com/trycua/cua/commit/515371a48a616aea3bba5f0ea13e0863c8a26041))

## [0.12.5](https://github.com/trycua/cua/compare/cua-spacesd-v0.12.4...cua-spacesd-v0.12.5) (2026-11-07)


### Bug Fixes

* **spaces:** say computers in use at once for the plan limit (CUA-3690) ([#6790](https://github.com/trycua/cua/issues/6790)) ([891ccb7](https://github.com/trycua/cua/commit/891ccb7153dde86f6219da719c583d2de0b88b14))

## [0.12.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.12.3...cua-spacesd-v0.12.4) (2026-11-07)


### Bug Fixes

* **cua-driver:** keep a session's last use on its lifecycle record ([#6773](https://github.com/trycua/cua/issues/6773)) ([94e3d18](https://github.com/trycua/cua/commit/94e3d186262431c30cdf0891231eeee55909398e))

## [0.12.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.12.2...cua-spacesd-v0.12.3) (2026-11-06)


### Bug Fixes

* **cua-driver:** admit any native Wayland app to Hyprland background input ([#6706](https://github.com/trycua/cua/issues/6706)) ([895aec7](https://github.com/trycua/cua/commit/895aec7e51b0409b2b22c958920d52c22b0d2b03))
* **spaces:** explain a refused new computer and offer a code from another computer ([#6710](https://github.com/trycua/cua/issues/6710)) ([327f41c](https://github.com/trycua/cua/commit/327f41c89be3e8209a4bfc3b5785cb423f97de9c))

## [0.12.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.12.1...cua-spacesd-v0.12.2) (2026-11-06)


### Bug Fixes

* **cua-driver:** find a macOS app by any name it ships, without guessing ([#6657](https://github.com/trycua/cua/issues/6657)) ([22d8c1b](https://github.com/trycua/cua/commit/22d8c1b9867fa2cf1dff32e28d577f953144266f))
* **cua-spacesd:** wait for each VideoToolbox frame on macOS so encoder surfaces do not pile up ([#6621](https://github.com/trycua/cua/issues/6621)) ([d81ab3e](https://github.com/trycua/cua/commit/d81ab3e3b291029100f83b9273f49ca03c6dad25))

## [0.12.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.12.0...cua-spacesd-v0.12.1) (2026-11-05)


### Bug Fixes

* **spacesd:** volume attach no longer deadlocks a 1 vCPU Space ([#6565](https://github.com/trycua/cua/issues/6565)) ([8a708ab](https://github.com/trycua/cua/commit/8a708abf6a60b76894df8d95ff94450436a3032f))
* **windows:** no firewall prompt for cua and cua-spacesd, and a real publisher name ([#6558](https://github.com/trycua/cua/issues/6558)) ([0d196ad](https://github.com/trycua/cua/commit/0d196ad7669848951b7f5fa336af01e3f571d1f8))

## [0.12.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.11.0...cua-spacesd-v0.12.0) (2026-11-05)


### Features

* **relay,spacesd:** a removed computer deletes its Spaces when it next comes online (CUA-3479) ([#6532](https://github.com/trycua/cua/issues/6532)) ([e7e78c8](https://github.com/trycua/cua/commit/e7e78c8217b126e4bd02ff67ef7d733d11ec243f))


### Bug Fixes

* **cua-driver:** initialize recording hooks for embedded platform registries ([#5785](https://github.com/trycua/cua/issues/5785)) ([0a05cd4](https://github.com/trycua/cua/commit/0a05cd40069594f02738bc2f4ac6f6bc0dc6390d))
* **cua-mesh:** a failed dial no longer answers for a peer that came online since ([#6479](https://github.com/trycua/cua/issues/6479)) ([ebf96e5](https://github.com/trycua/cua/commit/ebf96e5ff17a12d92f67f7d32a740662a1bc435c))
* **spaces:** Cua Driver runs after the new first run, whatever the Mac shares (CUA-3485) ([#6534](https://github.com/trycua/cua/issues/6534)) ([97eabde](https://github.com/trycua/cua/commit/97eabde88dd1fdf4548dbe2d12af8396211ff4ff))

## [0.11.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.10.1...cua-spacesd-v0.11.0) (2026-11-05)


### Features

* **relay:** default Space settings and detach-not-delete for removed computers (CUA-3413) ([#6504](https://github.com/trycua/cua/issues/6504)) ([7e86b3e](https://github.com/trycua/cua/commit/7e86b3ea54412dace87954a67312dc3f0dcd399b))
* **relay:** strict device approval for phones only (CUA_RELAY_DEVICE_REQUIRE_APPROVAL=phones) ([#6452](https://github.com/trycua/cua/issues/6452)) ([3271e51](https://github.com/trycua/cua/commit/3271e514e91daa58847297d9d7f25e4138e5e4eb))
* **spaces-macos:** Cua Driver built into Cua Spaces (CUA-2771, CUA-2775) ([#6505](https://github.com/trycua/cua/issues/6505)) ([b5125d2](https://github.com/trycua/cua/commit/b5125d2eaf2463b7bbac219b19fd281420213e1a))
* **spaces:** ask first, CI runners, TCP shares, secure networks and the phone app, behind experiments ([#6355](https://github.com/trycua/cua/issues/6355)) ([8cfff8e](https://github.com/trycua/cua/commit/8cfff8ef0e4a904c1534eac44cea3d65e741e6fd))
* **spaces:** pick up where you left off in the first run (CUA-3319) ([#6463](https://github.com/trycua/cua/issues/6463)) ([a79ecf8](https://github.com/trycua/cua/commit/a79ecf8dddf225d11367360cc2dfcf6a9c135340))
* **spaces:** Secure Spaces, child Spaces, conformance, space jobs and the macOS developer-tools image, behind experiments ([#6306](https://github.com/trycua/cua/issues/6306)) ([4715a72](https://github.com/trycua/cua/commit/4715a723a450610cdf77f688776c1fdd40660149))
* **spaces:** the new setup prepares the first Space while you set up, behind Labs (CUA-2851) ([#6360](https://github.com/trycua/cua/issues/6360)) ([2829e00](https://github.com/trycua/cua/commit/2829e00b180dfb08ca5ff4cbd7c95e0a14ad3409))
* **spaces:** warm pools, a prepared Linux Space and agent harnesses ready in about one second (behind the warm-pools experiment) ([#6472](https://github.com/trycua/cua/issues/6472)) ([d592250](https://github.com/trycua/cua/commit/d592250ea79f607f948b13de8fa557f8299d673b))
* **spaces:** Windows Spaces on nested AWS KVM hosts (windows-kvm experiment, off by default) ([#6358](https://github.com/trycua/cua/issues/6358)) ([6bdfdc5](https://github.com/trycua/cua/commit/6bdfdc53972063fa1def9cc8886d627404c53ffe))


### Bug Fixes

* **ci:** quarantine the linux-kvm concurrent flake, fix the TCC seed lock and the Windows portmap pick ([#6365](https://github.com/trycua/cua/issues/6365)) ([16d5681](https://github.com/trycua/cua/commit/16d568184853eea3ea717f67a035b43527c1315b))
* **cua-driver:** list bound tabs in the order the browser reports them ([#5527](https://github.com/trycua/cua/issues/5527)) ([59eace1](https://github.com/trycua/cua/commit/59eace173488fca6e871b5226d3d6f17120d93a8))
* **cua-relay:** mint a new service token on a 401 and refresh at half-life (CUA-2959) ([#6348](https://github.com/trycua/cua/issues/6348)) ([eed1e78](https://github.com/trycua/cua/commit/eed1e7830867fbb3f11f209979897a0ac76fa9fb))
* **cua-relay:** the per-token computer limit holds when joins race ([#6391](https://github.com/trycua/cua/issues/6391)) ([83b9449](https://github.com/trycua/cua/commit/83b94491d637cbb416844e18ee713f8e9959a3cd))
* **cua-spacesd:** drain refused /files upload bodies so the reply is not reset ([#6464](https://github.com/trycua/cua/issues/6464)) ([5e3c961](https://github.com/trycua/cua/commit/5e3c9612a1c462684cf79b88a428bb2bcddc3376))
* **cua-spacesd:** keep the doctor's token out of the probes it spawns ([#6488](https://github.com/trycua/cua/issues/6488)) ([effe7a5](https://github.com/trycua/cua/commit/effe7a5ab279cc6d02404cebd42806a7bc81c699))
* **cua-spacesd:** stream the picture when the desktop audio cannot start ([#6400](https://github.com/trycua/cua/issues/6400)) ([0571c14](https://github.com/trycua/cua/commit/0571c14d9cb4c84886b3994392683de579502340))
* **spaces:** reach macOS VMs over vsock, not Local Network or VPN routes (CUA-3139) ([#6380](https://github.com/trycua/cua/issues/6380)) ([37af9df](https://github.com/trycua/cua/commit/37af9dffdd0a79d9bcbcee0667832272b556435a))

## [0.10.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.10.0...cua-spacesd-v0.10.1) (2026-11-02)


### Bug Fixes

* **cua-spacesd:** a file write on the Cua Volume mount no longer fails after the file is in place ([#6322](https://github.com/trycua/cua/issues/6322)) ([8c55aa4](https://github.com/trycua/cua/commit/8c55aa4ca8b998c0198625b4df517c5987ecfb0e))

## [0.10.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.9.0...cua-spacesd-v0.10.0) (2026-11-02)


### Features

* **spaces:** keep the Volume on all your machines, started by the daemon ([#6286](https://github.com/trycua/cua/issues/6286)) ([e6a88bf](https://github.com/trycua/cua/commit/e6a88bf12766b6ab85e4ab51aac6e5007588e747))


### Bug Fixes

* **cua-spacesd:** end driver sessions idle past their five-minute TTL ([#6284](https://github.com/trycua/cua/issues/6284)) ([f118bca](https://github.com/trycua/cua/commit/f118bca8aa80b9628344e56dbbec4dd4fd0358ab))

## [0.9.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.8.0...cua-spacesd-v0.9.0) (2026-11-01)


### Features

* **connections:** one Connections list driven by a provider registry ([#6134](https://github.com/trycua/cua/issues/6134)) ([74ff486](https://github.com/trycua/cua/commit/74ff486506e5e203b3a6fd371931ed717a405dba))
* **cua-driver:** add a niri compositor adapter for Linux Wayland ([#6209](https://github.com/trycua/cua/issues/6209)) ([33a57bb](https://github.com/trycua/cua/commit/33a57bb0a82dd31dfab0cbbb43da06d60e242ee7))
* **cua-home:** CuaChannel, the names that keep Cua Spaces Local apart from stable (CUA-1776) ([#5800](https://github.com/trycua/cua/issues/5800)) ([e896967](https://github.com/trycua/cua/commit/e896967501382d6dc26ef6d96282c0f8af882648))
* **relay:** keep path mode beside a host domain, send old share links to their origin ([#6061](https://github.com/trycua/cua/issues/6061)) ([8ed5bd3](https://github.com/trycua/cua/commit/8ed5bd3c5d041cb24428e57bceef7f5224b11374))
* **spaces:** relay counts connection outcomes (CUA-2231) ([#5900](https://github.com/trycua/cua/issues/5900)) ([1ef93e7](https://github.com/trycua/cua/commit/1ef93e74cf6b5b76c1ac0c9a6ef30fabf8997e85))


### Bug Fixes

* **cua-driver:** share the keyring history key provider in cua-driver-core ([#5895](https://github.com/trycua/cua/issues/5895)) ([e9c8478](https://github.com/trycua/cua/commit/e9c847820bcafe7559742bd32f68162754efd506))
* **cua-relay:** Spaces API errors never repeat the request URL (it can carry an account id) (CUA-2339) ([#5997](https://github.com/trycua/cua/issues/5997)) ([243fae0](https://github.com/trycua/cua/commit/243fae03ec542f25b5b2f7e9bbcc4ba0aec26937))
* **images:** claim the features cua-spacesd 0.8.0 reports on every image ([#5823](https://github.com/trycua/cua/issues/5823)) ([9fd979a](https://github.com/trycua/cua/commit/9fd979a24a6e6103b201eaf3d646d2f5c23d14ad))
* **mesh:** honour 429 Retry-After, send a client version, retire a taken-over identity; relay holds refused connects (CUA-2362) ([#6016](https://github.com/trycua/cua/issues/6016)) ([87650e1](https://github.com/trycua/cua/commit/87650e144354783f0d9cee17f48e4f91bd2fdd41))
* **relay:** a temp file pending delete on Windows counts as gone in the sweep ([#5867](https://github.com/trycua/cua/issues/5867)) ([4c9a7bb](https://github.com/trycua/cua/commit/4c9a7bb8c1b76fba5ffbbdeca5326e3e257cd2f4))
* **relay:** an expired sign-in proof names the clock ([#6248](https://github.com/trycua/cua/issues/6248)) ([189df9d](https://github.com/trycua/cua/commit/189df9d24f963d210812e473f1186d9bfd857329))
* **relay:** map recomputation and device sessions no longer stall the async runtime (CUA-2323) ([#6004](https://github.com/trycua/cua/issues/6004)) ([95bff39](https://github.com/trycua/cua/commit/95bff3975a7d417b6e06b3d4c30f63c2280bb76d))
* **relay:** signing keys refresh in the background, never on the request path (CUA-2323) ([#5993](https://github.com/trycua/cua/issues/5993)) ([83601bc](https://github.com/trycua/cua/commit/83601bca086cdf41aad251913b9135d3c65e9ed4))
* **spacesd:** let a shared Space's editors act as agents (CUA-1750) ([#5291](https://github.com/trycua/cua/issues/5291)) ([403d762](https://github.com/trycua/cua/commit/403d762ac4e712281c0a7101f20d1866a9df9ae9))
* **spaces:** dogfooding polish (welcome copy first) ([#5893](https://github.com/trycua/cua/issues/5893)) ([928fe85](https://github.com/trycua/cua/commit/928fe850d48b3a9d591ba7b18e93fd4f8db239a1))
* **spacesd:** teleport lands a Chrome session in one profile and launches the guest's Chromium (CUA-2853) ([#6180](https://github.com/trycua/cua/issues/6180)) ([dbf08f7](https://github.com/trycua/cua/commit/dbf08f753422fad92a6eef0093dfe5a5dd95f1f7))
* **spaces:** honest numbers in a Space's resources dialog ([#6058](https://github.com/trycua/cua/issues/6058)) ([9c7d8b5](https://github.com/trycua/cua/commit/9c7d8b5c4a4e945f0c2c740166a02787b13ba03f))
* **spaces:** mesh reconnects back off with jitter instead of looping (CUA-2276) ([#5932](https://github.com/trycua/cua/issues/5932)) ([b126954](https://github.com/trycua/cua/commit/b12695426c82738c227a6f1d7116617c17dcad14))
* **spaces:** never show an empty Spaces page while computers are still answering ([#5905](https://github.com/trycua/cua/issues/5905)) ([a0f98b1](https://github.com/trycua/cua/commit/a0f98b1a35dcce9aac11653efab82a9972484aad))
* **spaces:** retry 'too many requests' and say so in plain words (CUA-2275) ([#5929](https://github.com/trycua/cua/issues/5929)) ([c421b1c](https://github.com/trycua/cua/commit/c421b1caa948c3f54f72425d70c0891ac08074d0))
* **teams:** say a device waits for approval instead of "still starting" (CUA-2835) ([#6168](https://github.com/trycua/cua/issues/6168)) ([8e314e4](https://github.com/trycua/cua/commit/8e314e40971804663868359c89cda7f7cfc80b65))

## [0.8.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.7.0...cua-spacesd-v0.8.0) (2026-10-24)


### Features

* compat gateways for E2B and Daytona, Hetzner as your own cloud, the elastic pool, cua share and the public relay ([#5778](https://github.com/trycua/cua/issues/5778)) ([d4f3f80](https://github.com/trycua/cua/commit/d4f3f8063d7b30a3b3bda2b4c05c565a9dfcb460))

## [0.7.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.6.0...cua-spacesd-v0.7.0) (2026-10-21)


### Features

* **mesh:** the mesh is on by default for every client (CUA-1947) ([#5630](https://github.com/trycua/cua/issues/5630)) ([e5d09e4](https://github.com/trycua/cua/commit/e5d09e40291a080124da6469b3c7023e02e229fd))

### Bug Fixes

* **cua-driver:** the macOS WindowServer health check treats any app-bundle host as bundled, so `cua-spacesd doctor --strict` passes in the macOS Space image ([#5680](https://github.com/trycua/cua/issues/5680)) ([88b4b63](https://github.com/trycua/cua/commit/88b4b63fdf36b611bbc00c287840e821b649c193))
* **security:** distrust the compromised eMudhra intermediate CAs: rustls-webpki 0.103.16, webpki-roots 1.0.10 and the Dockerfile CA changes (CUA-1948) ([#5622](https://github.com/trycua/cua/issues/5622)) ([149ea51](https://github.com/trycua/cua/commit/149ea51c613cc840c3760dec822c57b7e65df05a))

## [0.6.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.5.3...cua-spacesd-v0.6.0) (2026-10-20)


### Features

* **cua-driver:** plan cursor motion with the new cua-cursor-motion crate ([#4758](https://github.com/trycua/cua/issues/4758)) ([558cb53](https://github.com/trycua/cua/commit/558cb534d26ad51680ffd0f85b249bdebe64989a))
* **cua-driver:** plan cursor motions from the SDKs through UniFFI ([#4767](https://github.com/trycua/cua/issues/4767)) ([365f5e3](https://github.com/trycua/cua/commit/365f5e3c5b92f9457dbd560ddea8ec0268565724))
* **cua-driver:** run_script tool: sandboxed JavaScript (QuickJS) that drives the driver's own tools in one call, with wall-time, driver-call, heap and stack limits (on by default since [#4936](https://github.com/trycua/cua/issues/4936)) (CUA-1214) ([#4822](https://github.com/trycua/cua/issues/4822)) ([45469a5](https://github.com/trycua/cua/commit/45469a59c931ddccd78f9c18f1bbba4cb4cdd7be))
* **sdk:** publish cua-sdk and the proto contract so you can build your own harness (CUA-1902) ([#5532](https://github.com/trycua/cua/issues/5532)) ([78175bd](https://github.com/trycua/cua/commit/78175bd5d425c4945df8887aa308bfafd682cd2b))
* **spaces:** each computer's issues on the Machines page from its own health checks, cua doctor --machine (CUA-1820) ([#5379](https://github.com/trycua/cua/issues/5379)) ([904436a](https://github.com/trycua/cua/commit/904436adc45435959566f911290d9e56dd79c516))
* **spaces:** end-to-end encrypted connections between your machines, an opt-in beta (CUA-1505) ([#5094](https://github.com/trycua/cua/issues/5094)) ([ae2c117](https://github.com/trycua/cua/commit/ae2c117cd96673bb2dc0c2b3bff023ad70586b92))
* **spaces:** new shared UI — React web UI in the Mac app and an Electron app (preview) ([#4893](https://github.com/trycua/cua/issues/4893)) ([7cc4bd0](https://github.com/trycua/cua/commit/7cc4bd0bfc3ce1a3246ae47fe02948dc9f64f010))
* **spaces:** preflight checks before creating a local Space (CUA-1916) ([#5553](https://github.com/trycua/cua/issues/5553)) ([7bfb8e1](https://github.com/trycua/cua/commit/7bfb8e17e5a1baecf43a5682835821f7dbc1cd47))
* **spaces:** resources view, daemon resource sampler, relay summaries, CLI columns and SDK resources API (CUA-1880) ([#5469](https://github.com/trycua/cua/issues/5469)) ([5380f80](https://github.com/trycua/cua/commit/5380f800502440243ec6db76e99f731b0e853b29))
* **spaces:** second-agent and risky-action prompts for This Mac ([#5459](https://github.com/trycua/cua/issues/5459)) ([41648bc](https://github.com/trycua/cua/commit/41648bc84e65d21223db86e01075740e74480f06))


### Bug Fixes

* **spaces:** report directory refresh failures ([#4716](https://github.com/trycua/cua/issues/4716)) ([1f96a4b](https://github.com/trycua/cua/commit/1f96a4bf0e3f02dcf79ab83d78a4fc9c017d24ff))
* **sdk:** honor HTTP proxies for controller RPC ([#4795](https://github.com/trycua/cua/issues/4795)) ([23e23d4](https://github.com/trycua/cua/commit/23e23d4cc321b1e64f5832d44a150667ff0d5c04))
* **cua-driver, spacesd:** say why a Windows desktop can't be captured (locked, RDP disconnected) (CUA-1727) ([#5266](https://github.com/trycua/cua/issues/5266)) ([a0c06f2](https://github.com/trycua/cua/commit/a0c06f20239424b8a9be19468dd3b902944f8ac5))
* **cua-driver:** prevent Linux accessibility-bus deadlocks ([#4903](https://github.com/trycua/cua/issues/4903)) ([e3ad831](https://github.com/trycua/cua/commit/e3ad8319a7742f8e346d52f492b4ba1278e9c2d1))
* **cua-driver:** route browser pages to browser_prepare and refuse desktop pointer over background apps ([#5066](https://github.com/trycua/cua/issues/5066)) ([18da1bc](https://github.com/trycua/cua/commit/18da1bcbfe98e0837c130fa46b24d5473c7725e4))
* **cua-driver:** track cursor placement explicitly ([88e6d9f](https://github.com/trycua/cua/commit/88e6d9facd33e2c258e0f9a0ba4d9b2bac51cd97))
* **cua-host:** Windows unattended access without admin rights (CUA-1702) ([#5262](https://github.com/trycua/cua/issues/5262)) ([7f7114c](https://github.com/trycua/cua/commit/7f7114caa84003d0392fc5a19012d3496783e91c))
* **cua-spacesd:** connect hosted machines through HTTP proxies ([#4778](https://github.com/trycua/cua/issues/4778)) ([853e2c5](https://github.com/trycua/cua/commit/853e2c57aedb9f5573d802a8326f966985e28ef7))
* **cua-spacesd:** declare DPI awareness for Windows Host ([#4805](https://github.com/trycua/cua/issues/4805)) ([34d69bf](https://github.com/trycua/cua/commit/34d69bf2c7d9470e9f8e18d5e5f225123afcaafb))
* **cua-spacesd:** restore Windows viewer input through driver tools ([#4528](https://github.com/trycua/cua/issues/4528)) ([6b95048](https://github.com/trycua/cua/commit/6b95048b048d79ad3ce4745abe58d8e9e522144c))
* **cua-spacesd:** stream 6K displays and carry tool results over 4 MiB ([#4850](https://github.com/trycua/cua/issues/4850)) ([a88f100](https://github.com/trycua/cua/commit/a88f100b428a3eb9a73bd60757540d6ecd1fd00f)), closes [#4623](https://github.com/trycua/cua/issues/4623)
* **cua-spaces:** keep a create on another machine alive while it downloads (CUA-1760) ([#5295](https://github.com/trycua/cua/issues/5295)) ([4fe8c46](https://github.com/trycua/cua/commit/4fe8c461f600e827b9e4418a1332e7536a083ca1))
* **cua:** end an old cua daemon that never exits after an app update ([#5191](https://github.com/trycua/cua/issues/5191)) ([7bdb2a2](https://github.com/trycua/cua/commit/7bdb2a2fed02c77f50fc01942249ee3002af84a5))
* **relay:** audit log in its own file, stale temp cleanup, sessions survive restarts ([#4939](https://github.com/trycua/cua/issues/4939)) ([cfc95fd](https://github.com/trycua/cua/commit/cfc95fd70369461339e1a7af97b15b1814211c06))
* **relay:** hand over to the next relay without downtime ([#5320](https://github.com/trycua/cua/issues/5320)) ([3c8ab18](https://github.com/trycua/cua/commit/3c8ab1808bfa4b794440f22e351598e678ad58f5))
* **sdk:** delete the Fleet SDK, pools and claims from the Rust SDK, cua-sandbox, Cua Bench and the apps (CUA-1836) ([#5488](https://github.com/trycua/cua/issues/5488)) ([348c47c](https://github.com/trycua/cua/commit/348c47cc30b1d222844480838ccc4acf53f7a511))
* **security:** distrust the compromised eMudhra intermediates in every Cua client (CUA-1948) ([#5622](https://github.com/trycua/cua/issues/5622)) ([149ea51](https://github.com/trycua/cua/commit/149ea51c613cc840c3760dec822c57b7e65df05a))
* **spacesd:** ask get_window_state for structured elements in the tool backend ([#4908](https://github.com/trycua/cua/issues/4908)) ([ba4c636](https://github.com/trycua/cua/commit/ba4c6369660ab4a9c4d3d8af942bc53ad376615f))
* **spacesd:** tickets record the relay assertion time; guests' media tickets last 60 s (CUA-1416) ([#5018](https://github.com/trycua/cua/issues/5018)) ([c1b584d](https://github.com/trycua/cua/commit/c1b584d6b5319d5f4d2a3de6c4ab761f23d67af9))
* **spaces:** name the app blocked from the Local Network in cua doctor, the daemon log and Turn on (CUA-1819) ([#5378](https://github.com/trycua/cua/issues/5378)) ([075add5](https://github.com/trycua/cua/commit/075add55cf938f4e351b74539efa18d4976696ae))
* **spaces:** say computer instead of machine (CUA-1863) ([#5508](https://github.com/trycua/cua/issues/5508)) ([5cbe31c](https://github.com/trycua/cua/commit/5cbe31c7109fa70eb596b6bde3b5964449e8676e))
* stop Cua Cloud (on="cloud") with a clear "Cua Cloud has ended" error (CUA-1854) ([#5415](https://github.com/trycua/cua/issues/5415)) ([5d78ec8](https://github.com/trycua/cua/commit/5d78ec8b7705d942a3d260b276bcce76614a634c))
* Track placement explicitly in shared render state and use it across macOS, Windows, X11, and Wayland. Position getters return None for absent/unplaced cursors. Preserve existing seeding clamps and main-screen clipping. ([88e6d9f](https://github.com/trycua/cua/commit/88e6d9facd33e2c258e0f9a0ba4d9b2bac51cd97))

## [0.5.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.5.2...cua-spacesd-v0.5.3) (2026-10-03)


### Bug Fixes

* **cua-spacesd:** let an image mark features not applicable; bench images skip volume.mount ([#4568](https://github.com/trycua/cua/issues/4568)) ([fe6d89d](https://github.com/trycua/cua/commit/fe6d89d8049d61e4beab66dbeabc176c216e114f))

## [0.5.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.5.1...cua-spacesd-v0.5.2) (2026-10-03)


### Bug Fixes

* **relay:** let the owner re-register a machine whose host is gone ([#4553](https://github.com/trycua/cua/issues/4553)) ([21b7bd6](https://github.com/trycua/cua/commit/21b7bd6e0c58b16b35494f6a0e4327f892c007da))

## [0.5.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.5.0...cua-spacesd-v0.5.1) (2026-10-03)


### Bug Fixes

* **spaces:** classify host access by route; collapse and page the This machine log ([#4540](https://github.com/trycua/cua/issues/4540)) ([ab8239a](https://github.com/trycua/cua/commit/ab8239a076c5681f8e8a51902d2ed2b38b531433))

## [0.5.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.4.1...cua-spacesd-v0.5.0) (2026-10-03)


### Features

* **spaces-macos:** list your machines before this Mac is enrolled, and explain machines that keep their desktop private ([#4511](https://github.com/trycua/cua/issues/4511)) ([379085c](https://github.com/trycua/cua/commit/379085c5e267451db8d52989f47bd9fb85ab38ef))


### Bug Fixes

* **cua-sdk:** remove a deleted Space's stale relay machine record ([#4510](https://github.com/trycua/cua/issues/4510)) ([5526f71](https://github.com/trycua/cua/commit/5526f71b7b70464a748157ef9d293181e2bfbb85))
* **spacesd:** honor desktop sharing setting for view-only shares ([#4532](https://github.com/trycua/cua/issues/4532)) ([32c5813](https://github.com/trycua/cua/commit/32c58137936b4d2ba052ab76fffbe1a0cfeaf509))

## [0.4.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.4.0...cua-spacesd-v0.4.1) (2026-10-03)


### Bug Fixes

* **cua-spacesd:** preserve Unicode host caller metadata ([#4501](https://github.com/trycua/cua/issues/4501)) ([a6912c9](https://github.com/trycua/cua/commit/a6912c941aae1324ec7703b4c4282afc43896231))

## [0.4.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.3.0...cua-spacesd-v0.4.0) (2026-10-03)


### Features

* **keyvault:** Windows DPAPI, Firefox and Electron secret items ([#4463](https://github.com/trycua/cua/issues/4463)) ([cb685fa](https://github.com/trycua/cua/commit/cb685fad7aef1df6a35ffec653295a0cea4daee6))


### Bug Fixes

* **spaces-macos:** make a spare Mac a Spaces host you can use from another Mac ([#4512](https://github.com/trycua/cua/issues/4512)) ([410578a](https://github.com/trycua/cua/commit/410578a4a18e91fbee5d0a169342e3fb669a5bb9))

## [0.3.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.2.2...cua-spacesd-v0.3.0) (2026-10-03)


### Features

* **relay:** log why each 401 is refused ([#4503](https://github.com/trycua/cua/issues/4503)) ([7da7429](https://github.com/trycua/cua/commit/7da7429f302825d3fecb021cd34af8d132c79728))
* **spaces-macos:** host setup that just works, your other Mac in Run on, and a built-in Lume ([#4489](https://github.com/trycua/cua/issues/4489)) ([5748bc5](https://github.com/trycua/cua/commit/5748bc5637b0fb4745f0f2160794b0b24f9c5caa))


### Bug Fixes

* never ship a CLI that pins an unpublished cua-spacesd ([#4473](https://github.com/trycua/cua/issues/4473)) ([da46c4b](https://github.com/trycua/cua/commit/da46c4bc85bc43f9641d3ce4b6f319e6d7b6c1a9))

## [0.2.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.2.1...cua-spacesd-v0.2.2) (2026-10-02)


### Bug Fixes

* **teleport:** Chrome Safe Storage without keychain prompts ([#4470](https://github.com/trycua/cua/issues/4470)) ([5e4738b](https://github.com/trycua/cua/commit/5e4738bff8909e3e2c3f9f2422dd53a109a6b56a))

## [0.2.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.2.0...cua-spacesd-v0.2.1) (2026-10-02)


### Bug Fixes

* **cua-spacesd:** build on Windows again (geteuid is Unix-only) ([#4462](https://github.com/trycua/cua/issues/4462)) ([27e2261](https://github.com/trycua/cua/commit/27e226144cb204392ec8406bf449cf75d1f07ff8))

## [0.2.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.1.4...cua-spacesd-v0.2.0) (2026-10-02)


### Features

* **keyvault:** per-app secret items with unattended locks, search and per-domain review ([#4444](https://github.com/trycua/cua/issues/4444)) ([7f1a03f](https://github.com/trycua/cua/commit/7f1a03fbc3f231b9cbd0ad99863c41bcf3c12bd0))

## [0.1.4](https://github.com/trycua/cua/compare/cua-spacesd-v0.1.3...cua-spacesd-v0.1.4) (2026-10-02)


### Bug Fixes

* **doctor:** scale the services probe waits with CUA_DOCTOR_TIMEOUT_SCALE ([#4456](https://github.com/trycua/cua/issues/4456)) ([01636cb](https://github.com/trycua/cua/commit/01636cb41d5a776abb7e3d78be70e29d9711f902))
* **spaces:** reattach Cua Volume after a daemon restart; keep the cua keychain unlocked ([#4458](https://github.com/trycua/cua/issues/4458)) ([9eb7edb](https://github.com/trycua/cua/commit/9eb7edbfc7c70632610491be518fa8580619d141))

## [0.1.3](https://github.com/trycua/cua/compare/cua-spacesd-v0.1.2...cua-spacesd-v0.1.3) (2026-10-02)


### Bug Fixes

* post-launch CI follow-ups ([#4405](https://github.com/trycua/cua/issues/4405)) ([352507b](https://github.com/trycua/cua/commit/352507b6c03162ab286b21d5ed509125cc3daece))
* **teleport:** launch the app after import and trust Chrome on its Safe Storage key ([#4445](https://github.com/trycua/cua/issues/4445)) ([1522b05](https://github.com/trycua/cua/commit/1522b052d51a124ac75e933690a81bd0f2f7dfb1))

## [0.1.2](https://github.com/trycua/cua/compare/cua-spacesd-v0.1.1...cua-spacesd-v0.1.2) (2026-10-01)


### Bug Fixes

* **teleport:** install cookies into a Chrome that was never launched ([#4436](https://github.com/trycua/cua/issues/4436)) ([9867f1d](https://github.com/trycua/cua/commit/9867f1d3d1e16f97bfad6b134785c4a3a0e3fa90))

## [0.1.1](https://github.com/trycua/cua/compare/cua-spacesd-v0.1.0...cua-spacesd-v0.1.1) (2026-10-01)


### Bug Fixes

* **cua-spacesd:** refresh Cargo lockfiles after the 0.1.0 release ([#4427](https://github.com/trycua/cua/issues/4427)) ([aa9d4af](https://github.com/trycua/cua/commit/aa9d4af79d4c7099441813035ff042ec867f56a3))
* **spaces-macos:** access indicators, teleport progress steps, layout nits ([#4424](https://github.com/trycua/cua/issues/4424)) ([ed0a57d](https://github.com/trycua/cua/commit/ed0a57d50e02e68b9563597896ce6600205aafb0))

## [0.1.0](https://github.com/trycua/cua/compare/cua-spacesd-v0.1.0...cua-spacesd-v0.1.0) (2026-10-01)


### Features

* merge updated sdk from cua-staging ([#4397](https://github.com/trycua/cua/issues/4397)) ([9166817](https://github.com/trycua/cua/commit/9166817485ae53f3966935c13878a8196d79a399))

## Changelog

Release notes for cua-spacesd (`cua-spacesd-v*`: the in-sandbox daemon's
Linux, macOS and Windows release assets, built by
`.github/workflows/cd-cua-spacesd.yml`). It was called cua-env-driver and then
cua-guestd before; no `cua-env-driver-v*` or `cua-guestd-v*` release was
published.
