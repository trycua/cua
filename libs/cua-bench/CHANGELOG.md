# Changelog

## [0.4.89](https://github.com/trycua/cua/compare/bench-v0.4.88...bench-v0.4.89) (2027-01-01)


### Bug Fixes

* **cua-bench:** reject candidates that are not a KiCad netlist or schematic ([#11956](https://github.com/trycua/cua/issues/11956)) ([c6da41a](https://github.com/trycua/cua/commit/c6da41a8cb3ee728d561af85de184da6c9fd7dc7))

## [0.4.88](https://github.com/trycua/cua/compare/bench-v0.4.87...bench-v0.4.88) (2027-01-01)


### Bug Fixes

* **cua-bench:** score a malformed KiCad reference netlist as 0.0 ([#11930](https://github.com/trycua/cua/issues/11930)) ([ea95d24](https://github.com/trycua/cua/commit/ea95d24ea12d9ff5050a6f5351c5344c85364bf3))

## [0.4.87](https://github.com/trycua/cua/compare/bench-v0.4.86...bench-v0.4.87) (2027-01-01)


### Bug Fixes

* **cua-bench:** stop only the run that was named, not a later one in its directory ([#11883](https://github.com/trycua/cua/issues/11883)) ([ddc3812](https://github.com/trycua/cua/commit/ddc3812efb5ef1e5c64be8af87f2522921af7c28))

## [0.4.86](https://github.com/trycua/cua/compare/bench-v0.4.85...bench-v0.4.86) (2027-01-01)


### Bug Fixes

* **cua-bench:** report runs cb prune could not delete ([#11862](https://github.com/trycua/cua/issues/11862)) ([7b3da43](https://github.com/trycua/cua/commit/7b3da43f52dc920bb560d431350ce942da710af2))

## [0.4.85](https://github.com/trycua/cua/compare/bench-v0.4.84...bench-v0.4.85) (2027-01-01)


### Bug Fixes

* **cua-bench:** stop runs with a relative --output-dir from any directory ([#11847](https://github.com/trycua/cua/issues/11847)) ([3b15293](https://github.com/trycua/cua/commit/3b152932dea1d2866330b07586dcaf6a640a821f))

## [0.4.84](https://github.com/trycua/cua/compare/bench-v0.4.83...bench-v0.4.84) (2027-01-01)


### Bug Fixes

* **cua-bench:** press the middle button on computer-server sessions ([#11832](https://github.com/trycua/cua/issues/11832)) ([0b762df](https://github.com/trycua/cua/commit/0b762df3a8229924c685c2eeff1623431e54b7ee))

## [0.4.83](https://github.com/trycua/cua/compare/bench-v0.4.82...bench-v0.4.83) (2027-01-01)


### Bug Fixes

* **cua-bench:** size sandboxes from a task's cpu and memory ([#11814](https://github.com/trycua/cua/issues/11814)) ([9499359](https://github.com/trycua/cua/commit/9499359af22420ff51ddec0ac8f0f7dfca53e14f))

## [0.4.82](https://github.com/trycua/cua/compare/bench-v0.4.81...bench-v0.4.82) (2027-01-01)


### Bug Fixes

* **cua-bench:** score OSWorld refusals given in the agent's answer ([#11807](https://github.com/trycua/cua/issues/11807)) ([5b284d6](https://github.com/trycua/cua/commit/5b284d6a0f5e14d2af889b3c8374b00044660696))

## [0.4.81](https://github.com/trycua/cua/compare/bench-v0.4.80...bench-v0.4.81) (2027-01-01)


### Bug Fixes

* **cua-bench:** count only clicks in DatasetSession.points ([#11770](https://github.com/trycua/cua/issues/11770)) ([5f2901f](https://github.com/trycua/cua/commit/5f2901fefb94b93a0ea10a85473441fa5fc763d5))
* **cua-bench:** export Gemini actions as agent tool calls in trajectory.json ([#11746](https://github.com/trycua/cua/issues/11746)) ([890b709](https://github.com/trycua/cua/commit/890b70977d6da4e197c3bfb6f43d6faad634362b))
* **cua-bench:** expose a task's ports on built-in images ([#11779](https://github.com/trycua/cua/issues/11779)) ([aa11939](https://github.com/trycua/cua/commit/aa1193907c09f400bd334669b5fc2638e290d34b))
* **cua-bench:** open dataset tasks without a sandbox in cb interact ([#11768](https://github.com/trycua/cua/issues/11768)) ([24a5b0b](https://github.com/trycua/cua/commit/24a5b0b430d555d7a756fd4a1e26f0423963dcc6))
* **cua-bench:** open dataset tasks without a sandbox in Environment.reset ([#11753](https://github.com/trycua/cua/issues/11753)) ([6d8f5fc](https://github.com/trycua/cua/commit/6d8f5fcfdc28d29419545dd2566f958322e4122c))
* **cua-bench:** run the agent --agent-import-path names ([#11799](https://github.com/trycua/cua/issues/11799)) ([23fd8b5](https://github.com/trycua/cua/commit/23fd8b5a99a8ebe3eb14de90b0e25dc2120e618e))

## [0.4.80](https://github.com/trycua/cua/compare/bench-v0.4.79...bench-v0.4.80) (2026-12-31)


### Bug Fixes

* **cua-bench:** use retention.format_size in cb prune to avoid rounding to 1024 ([#11710](https://github.com/trycua/cua/issues/11710)) ([d573c58](https://github.com/trycua/cua/commit/d573c583ddd00c167707ea8f7e1d677e9f6a0a92))

## [0.4.79](https://github.com/trycua/cua/compare/bench-v0.4.78...bench-v0.4.79) (2026-12-31)


### Bug Fixes

* **cua-bench:** use time.monotonic for elapsed durations and timeout loops ([#11690](https://github.com/trycua/cua/issues/11690)) ([666a871](https://github.com/trycua/cua/commit/666a87126fd403215de73343c36e34f9cb936794))

## [0.4.78](https://github.com/trycua/cua/compare/bench-v0.4.77...bench-v0.4.78) (2026-12-31)


### Bug Fixes

* **cua-bench:** prevent format_size from rounding to 1024 of a unit ([#11688](https://github.com/trycua/cua/issues/11688)) ([2e737ca](https://github.com/trycua/cua/commit/2e737ca5a3f267d89b02c177e1a32d36d345ef53))


### Performance Improvements

* **cua-bench:** build aguvis datasets 2 to 3 times faster ([#11645](https://github.com/trycua/cua/issues/11645)) ([fc45e37](https://github.com/trycua/cua/commit/fc45e37703dd15d201fed4f97ad29be077d1d11f))
* **cua-bench:** open traces 14 times faster or more in the viewer ([#11659](https://github.com/trycua/cua/issues/11659)) ([8a75845](https://github.com/trycua/cua/commit/8a75845f2a4549457d4ac4bb2e3a03e7204da552))
* **cua-bench:** save trace screenshots 9 times faster by keeping their PNGs ([#11652](https://github.com/trycua/cua/issues/11652)) ([5e5b711](https://github.com/trycua/cua/commit/5e5b711c87da43a77a2b312f5decd8134ac5e05c))

## [0.4.77](https://github.com/trycua/cua/compare/bench-v0.4.76...bench-v0.4.77) (2026-12-31)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.92 ([#11592](https://github.com/trycua/cua/issues/11592)) ([d12ae01](https://github.com/trycua/cua/commit/d12ae01fa0af944227f26e00b574351105250662))

## [0.4.76](https://github.com/trycua/cua/compare/bench-v0.4.75...bench-v0.4.76) (2026-12-30)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.91 ([#11539](https://github.com/trycua/cua/issues/11539)) ([fa660e6](https://github.com/trycua/cua/commit/fa660e6902e69f75851fffaa4eaf892ca261083f))

## [0.4.75](https://github.com/trycua/cua/compare/bench-v0.4.74...bench-v0.4.75) (2026-12-30)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.90 ([#11462](https://github.com/trycua/cua/issues/11462)) ([564702a](https://github.com/trycua/cua/commit/564702a0630be32824c68b8dea4c6c8e7b6df196))

## [0.4.74](https://github.com/trycua/cua/compare/bench-v0.4.73...bench-v0.4.74) (2026-12-30)


### Bug Fixes

* **cua-bench,cua-sandbox:** run commands once, keep keys on one server and find directories ([#11451](https://github.com/trycua/cua/issues/11451)) ([2492289](https://github.com/trycua/cua/commit/2492289c3df31da6c82e25c0b167af60a1b0e0e5))

## [0.4.73](https://github.com/trycua/cua/compare/bench-v0.4.72...bench-v0.4.73) (2026-12-30)


### Bug Fixes

* **cua-bench:** keep registry credentials private and one bad input from ending a run ([#11401](https://github.com/trycua/cua/issues/11401)) ([abd063b](https://github.com/trycua/cua/commit/abd063bfc1bab35bd52d8d76e760bc66746fb4f7))

## [0.4.72](https://github.com/trycua/cua/compare/bench-v0.4.71...bench-v0.4.72) (2026-12-30)


### Bug Fixes

* **cua-bench:** repair WinArena grading, the VM server, app installers and trace overlays ([#11375](https://github.com/trycua/cua/issues/11375)) ([feb03a3](https://github.com/trycua/cua/commit/feb03a361e807883a903ea48e1a5f9a907520ae4))

## [0.4.71](https://github.com/trycua/cua/compare/bench-v0.4.70...bench-v0.4.71) (2026-12-30)


### Bug Fixes

* **cua-bench,cua-bench-s1:** stop endless detached runs, false scores and lost results ([#11364](https://github.com/trycua/cua/issues/11364)) ([44e318e](https://github.com/trycua/cua/commit/44e318e0f5009c9c853479b1e76f2ffdbb8d9ba1))

## [0.4.70](https://github.com/trycua/cua/compare/bench-v0.4.69...bench-v0.4.70) (2026-12-30)


### Bug Fixes

* **python,bench:** repair template copies, upload ownership checks, telemetry, grading and app launches ([#11347](https://github.com/trycua/cua/issues/11347)) ([0c6b7c9](https://github.com/trycua/cua/commit/0c6b7c9527747fda42bbd6f8a96f8726583dc28c))

## [0.4.69](https://github.com/trycua/cua/compare/bench-v0.4.68...bench-v0.4.69) (2026-12-30)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.89 ([#11336](https://github.com/trycua/cua/issues/11336)) ([741c08d](https://github.com/trycua/cua/commit/741c08d1806d6cbbf7a910098f7c8e9954fb281d))

## [0.4.68](https://github.com/trycua/cua/compare/bench-v0.4.67...bench-v0.4.68) (2026-12-30)


### Bug Fixes

* **security:** bump pyarrow to &gt;=26.0.1 for GHSA-9v8h-qqgm-4m35 ([#11328](https://github.com/trycua/cua/issues/11328)) ([4d56e9b](https://github.com/trycua/cua/commit/4d56e9b66aaeb6da40c49728ef0396e742a3cfa6))

## [0.4.67](https://github.com/trycua/cua/compare/bench-v0.4.66...bench-v0.4.67) (2026-12-30)


### Bug Fixes

* **bench,sdk:** correct lost scores, unreachable traces and dropped input ([#11322](https://github.com/trycua/cua/issues/11322)) ([4568edd](https://github.com/trycua/cua/commit/4568edd170f78f87b7f319dc5a6afbbc49063232))

## [0.4.66](https://github.com/trycua/cua/compare/bench-v0.4.65...bench-v0.4.66) (2026-12-29)


### Bug Fixes

* **lume,cua-bench:** never resume a stale VM state, and keep traces of failed runs ([#11302](https://github.com/trycua/cua/issues/11302)) ([9fa3edc](https://github.com/trycua/cua/commit/9fa3edcc472d815fbfc00acf727b5daea369d0f4))

## [0.4.65](https://github.com/trycua/cua/compare/bench-v0.4.64...bench-v0.4.65) (2026-12-29)


### Bug Fixes

* **cua-bench,cua-driver-bench:** grade unusable WinArena answers and keep benchmarks running ([#11263](https://github.com/trycua/cua/issues/11263)) ([25dfca6](https://github.com/trycua/cua/commit/25dfca6710fb7b1d4de7fce21503c5629a8e6a85))

## [0.4.64](https://github.com/trycua/cua/compare/bench-v0.4.63...bench-v0.4.64) (2026-12-29)


### Bug Fixes

* **cua-bench:** score every submission, keep finished results and report failed commands ([#11242](https://github.com/trycua/cua/issues/11242)) ([950eead](https://github.com/trycua/cua/commit/950eead1c3e1f5bd5291c0bce81b703132c7f971))

## [0.4.63](https://github.com/trycua/cua/compare/bench-v0.4.62...bench-v0.4.63) (2026-12-29)


### Bug Fixes

* **cua-bench:** bump cua-bench-workflows registry pin to [#11176](https://github.com/trycua/cua/issues/11176) ([#11190](https://github.com/trycua/cua/issues/11190)) ([7e6c54f](https://github.com/trycua/cua/commit/7e6c54f11caa4654e354add0129d94b2152b0b35))

## [0.4.62](https://github.com/trycua/cua/compare/bench-v0.4.61...bench-v0.4.62) (2026-12-29)


### Bug Fixes

* **cua-bench:** harden Azure Batch runs, agent scrolling, sessions and WinArena grading ([#11180](https://github.com/trycua/cua/issues/11180)) ([5cb87de](https://github.com/trycua/cua/commit/5cb87de82ef20b25152174ccc7bd302603df5468))

## [0.4.61](https://github.com/trycua/cua/compare/bench-v0.4.60...bench-v0.4.61) (2026-12-29)


### Bug Fixes

* **cua-bench:** stop false scores, deleted runs and hung agents ([#11176](https://github.com/trycua/cua/issues/11176)) ([6bce5d5](https://github.com/trycua/cua/commit/6bce5d555d964219e1c74d4f7855a3eb521dfd1f))

## [0.4.60](https://github.com/trycua/cua/compare/bench-v0.4.59...bench-v0.4.60) (2026-12-29)


### Bug Fixes

* **cua-bench,cua-s1,lumier,qemu-docker:** stop false scores, stop VMs cleanly and verify guest downloads ([#11144](https://github.com/trycua/cua/issues/11144)) ([05dc909](https://github.com/trycua/cua/commit/05dc909a9334f0275a643e88b53c4f66e6ad2fb7))

## [0.4.59](https://github.com/trycua/cua/compare/bench-v0.4.58...bench-v0.4.59) (2026-12-29)


### Bug Fixes

* **cua-bench,cua-s1:** harden command quoting, sandbox isolation, and S1 training/eval bounds ([#11094](https://github.com/trycua/cua/issues/11094)) ([7e9ed27](https://github.com/trycua/cua/commit/7e9ed27dde407e99a5e5bf51f47c1b63297d4a78))

## [0.4.58](https://github.com/trycua/cua/compare/bench-v0.4.57...bench-v0.4.58) (2026-12-29)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.88 ([#11067](https://github.com/trycua/cua/issues/11067)) ([62cac05](https://github.com/trycua/cua/commit/62cac05b1a9088d02f3f1c34ecb0776010470274))

## [0.4.57](https://github.com/trycua/cua/compare/bench-v0.4.56...bench-v0.4.57) (2026-12-28)


### Bug Fixes

* **cua-bench:** isolate WinArena runs, grade infeasible tasks and verify downloads ([#10938](https://github.com/trycua/cua/issues/10938)) ([3ffe33b](https://github.com/trycua/cua/commit/3ffe33b70842af1851754f58ef90c4a224393693))

## [0.4.56](https://github.com/trycua/cua/compare/bench-v0.4.55...bench-v0.4.56) (2026-12-28)


### Bug Fixes

* **cua-bench:** verify downloads, keep tokens on their host and protect run state ([#10935](https://github.com/trycua/cua/issues/10935)) ([7f458bc](https://github.com/trycua/cua/commit/7f458bc6b8e678a679dc157c2a207660ab0f504b))

## [0.4.55](https://github.com/trycua/cua/compare/bench-v0.4.54...bench-v0.4.55) (2026-12-28)


### Bug Fixes

* **cua-bench:** make the trace viewer self-contained and escape trace data ([#10919](https://github.com/trycua/cua/issues/10919)) ([938a5e0](https://github.com/trycua/cua/commit/938a5e01c2dd0edf9619607e0fc8459082f70718))

## [0.4.54](https://github.com/trycua/cua/compare/bench-v0.4.53...bench-v0.4.54) (2026-12-28)


### Bug Fixes

* **images:** remove the deprecated XFCE and Kasm images ([#10828](https://github.com/trycua/cua/issues/10828)) ([13837dd](https://github.com/trycua/cua/commit/13837dd7cf86d8e242e9f80d66132dd913effdec))

## [0.4.53](https://github.com/trycua/cua/compare/bench-v0.4.52...bench-v0.4.53) (2026-12-28)


### Bug Fixes

* **cua-bench:** harden KiCad submission packaging, run process cleanup, calibration, and remote sync ([#10811](https://github.com/trycua/cua/issues/10811)) ([3b2f6ae](https://github.com/trycua/cua/commit/3b2f6ae7ea634e25c4d1e204c167407a8581e427))

## [0.4.52](https://github.com/trycua/cua/compare/bench-v0.4.51...bench-v0.4.52) (2026-12-28)


### Bug Fixes

* **cua-bench:** bind WinArena QEMU QMP to private UNIX socket ([#10799](https://github.com/trycua/cua/issues/10799)) ([4c159f5](https://github.com/trycua/cua/commit/4c159f5eee8d955dee128c2bbdea3a2aca2d5350))
* **cua-bench:** harden dataset registry pinning, WinArena container defaults, and trace server access ([#10808](https://github.com/trycua/cua/issues/10808)) ([aa3b268](https://github.com/trycua/cua/commit/aa3b268475c96d1f0ea368e04af81f7d8a3711e1))

## [0.4.51](https://github.com/trycua/cua/compare/bench-v0.4.50...bench-v0.4.51) (2026-12-26)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.87 ([#10568](https://github.com/trycua/cua/issues/10568)) ([0209b7a](https://github.com/trycua/cua/commit/0209b7af8bb8c1fa4f62a39f3369496a82b5fdd3))

## [0.4.50](https://github.com/trycua/cua/compare/bench-v0.4.49...bench-v0.4.50) (2026-12-25)


### Bug Fixes

* **cua-bench:** replace retired o4-mini default judge model with gpt-5.6-terra ([#9211](https://github.com/trycua/cua/issues/9211)) ([014f782](https://github.com/trycua/cua/commit/014f782e613bd2789e9a9aaaaebf23bb5071659d))

## [0.4.49](https://github.com/trycua/cua/compare/bench-v0.4.48...bench-v0.4.49) (2026-12-23)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.86 ([#10282](https://github.com/trycua/cua/issues/10282)) ([5f2d68e](https://github.com/trycua/cua/commit/5f2d68e6e5e39a0d887f0b550f20c2d9dc7fd01c))

## [0.4.48](https://github.com/trycua/cua/compare/bench-v0.4.47...bench-v0.4.48) (2026-12-22)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.85 ([#10108](https://github.com/trycua/cua/issues/10108)) ([ab2b0dc](https://github.com/trycua/cua/commit/ab2b0dc38305686097e67666e617d26c94c569a7))

## [0.4.47](https://github.com/trycua/cua/compare/bench-v0.4.46...bench-v0.4.47) (2026-12-22)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.84 ([#9985](https://github.com/trycua/cua/issues/9985)) ([db1545f](https://github.com/trycua/cua/commit/db1545f31c7345f5a89242a43f379058b6a22781))

## [0.4.46](https://github.com/trycua/cua/compare/bench-v0.4.45...bench-v0.4.46) (2026-12-21)


### Bug Fixes

* **cua:** retire cua-agent package and remove workspace dependencies ([#9806](https://github.com/trycua/cua/issues/9806)) ([8efbf70](https://github.com/trycua/cua/commit/8efbf7065cc2f3a302331cc053cd9aebbef1e4c7))

## [0.4.45](https://github.com/trycua/cua/compare/bench-v0.4.44...bench-v0.4.45) (2026-12-21)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.83 ([#9941](https://github.com/trycua/cua/issues/9941)) ([7ca559e](https://github.com/trycua/cua/commit/7ca559e17d2962ede709a20dc7d77a0d62e78be9))

## [0.4.44](https://github.com/trycua/cua/compare/bench-v0.4.43...bench-v0.4.44) (2026-12-20)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.82 ([#9891](https://github.com/trycua/cua/issues/9891)) ([dfd6490](https://github.com/trycua/cua/commit/dfd64909d38ec2984e4883858842b21dcfc777a2))

## [0.4.43](https://github.com/trycua/cua/compare/bench-v0.4.42...bench-v0.4.43) (2026-12-20)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.81 ([#9878](https://github.com/trycua/cua/issues/9878)) ([d532ee3](https://github.com/trycua/cua/commit/d532ee38d782f100f77bcf49726dd8a2a007e5f0))

## [0.4.42](https://github.com/trycua/cua/compare/bench-v0.4.41...bench-v0.4.42) (2026-12-20)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.80 ([#9860](https://github.com/trycua/cua/issues/9860)) ([2bd06ac](https://github.com/trycua/cua/commit/2bd06ac263b25f83e1973ea874a326a4f8295613))

## [0.4.41](https://github.com/trycua/cua/compare/bench-v0.4.40...bench-v0.4.41) (2026-12-19)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.79 ([#9835](https://github.com/trycua/cua/issues/9835)) ([b32f32d](https://github.com/trycua/cua/commit/b32f32d618b7e617e868b4c175b56a20f8249430))

## [0.4.40](https://github.com/trycua/cua/compare/bench-v0.4.39...bench-v0.4.40) (2026-12-19)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.78 ([#9809](https://github.com/trycua/cua/issues/9809)) ([9d455b1](https://github.com/trycua/cua/commit/9d455b16e6484ed3e9b936db908a7615a004789a))

## [0.4.39](https://github.com/trycua/cua/compare/bench-v0.4.38...bench-v0.4.39) (2026-12-19)


### Bug Fixes

* **deps:** remediate open High/Critical Dependabot alerts (litellm, dhcp) and clear Medium Python lockfile alerts [CUA-5212] ([#9759](https://github.com/trycua/cua/issues/9759)) ([cbc91d3](https://github.com/trycua/cua/commit/cbc91d3ab2a93b615a37df27f266eb955e5ba1df))

## [0.4.38](https://github.com/trycua/cua/compare/bench-v0.4.37...bench-v0.4.38) (2026-12-18)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.77 ([#9749](https://github.com/trycua/cua/issues/9749)) ([0e217ee](https://github.com/trycua/cua/commit/0e217ee0da1d94b3e3a1c0bf41c395cf6c101929))

## [0.4.37](https://github.com/trycua/cua/compare/bench-v0.4.36...bench-v0.4.37) (2026-12-14)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.76 ([#9454](https://github.com/trycua/cua/issues/9454)) ([db39108](https://github.com/trycua/cua/commit/db39108e5e50b6c572d9ce1b34c96d66079391f1))

## [0.4.36](https://github.com/trycua/cua/compare/bench-v0.4.35...bench-v0.4.36) (2026-12-10)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.75 ([#9402](https://github.com/trycua/cua/issues/9402)) ([8a75ec4](https://github.com/trycua/cua/commit/8a75ec446350adf620b0f8300476a89bf287d01c))
* **gemini:** send x-goog-api-client header on direct Gemini requests ([#9310](https://github.com/trycua/cua/issues/9310)) ([a4053c2](https://github.com/trycua/cua/commit/a4053c2d723ea2a212c6c4dcefdbdc305f2bf315))

## [0.4.35](https://github.com/trycua/cua/compare/bench-v0.4.34...bench-v0.4.35) (2026-12-08)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.74 ([#9295](https://github.com/trycua/cua/issues/9295)) ([3c3bae5](https://github.com/trycua/cua/commit/3c3bae5dfe3314f2dbf19ae8adfb63f538248718))

## [0.4.34](https://github.com/trycua/cua/compare/bench-v0.4.33...bench-v0.4.34) (2026-12-02)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.73 ([#9114](https://github.com/trycua/cua/issues/9114)) ([57f6d8b](https://github.com/trycua/cua/commit/57f6d8b56a92043a2f2c4721692e6d68ad9f12d8))

## [0.4.33](https://github.com/trycua/cua/compare/bench-v0.4.32...bench-v0.4.33) (2026-12-02)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.72 ([#9068](https://github.com/trycua/cua/issues/9068)) ([fcd8999](https://github.com/trycua/cua/commit/fcd899933de7ab679bd39ac312ec99feff937b16))

## [0.4.32](https://github.com/trycua/cua/compare/bench-v0.4.31...bench-v0.4.32) (2026-12-01)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.71 ([#9042](https://github.com/trycua/cua/issues/9042)) ([d672da5](https://github.com/trycua/cua/commit/d672da5b549843c54102325c162ec9d599566fd3))

## [0.4.31](https://github.com/trycua/cua/compare/bench-v0.4.30...bench-v0.4.31) (2026-11-30)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.70 ([#8939](https://github.com/trycua/cua/issues/8939)) ([b549615](https://github.com/trycua/cua/commit/b549615f70c13b501227d6befef3ed0e577a7dd9))

## [0.4.30](https://github.com/trycua/cua/compare/bench-v0.4.29...bench-v0.4.30) (2026-11-29)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.69 ([#8868](https://github.com/trycua/cua/issues/8868)) ([55543f3](https://github.com/trycua/cua/commit/55543f3b670f19debfb9b78aa123c62bbd93e43e))

## [0.4.29](https://github.com/trycua/cua/compare/bench-v0.4.28...bench-v0.4.29) (2026-11-28)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.68 ([#8847](https://github.com/trycua/cua/issues/8847)) ([d448582](https://github.com/trycua/cua/commit/d4485821966149ce0caadcd59fd3b1a161094557))

## [0.4.28](https://github.com/trycua/cua/compare/bench-v0.4.27...bench-v0.4.28) (2026-11-28)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.67 ([#8841](https://github.com/trycua/cua/issues/8841)) ([1b14778](https://github.com/trycua/cua/commit/1b14778d3a2dcb94f40294ae6c6f947b4c6187e1))

## [0.4.27](https://github.com/trycua/cua/compare/bench-v0.4.26...bench-v0.4.27) (2026-11-28)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.66 ([#8835](https://github.com/trycua/cua/issues/8835)) ([c8bbac2](https://github.com/trycua/cua/commit/c8bbac2ede7bc01f29c4833b5e69fea2c79fdb0c))

## [0.4.26](https://github.com/trycua/cua/compare/bench-v0.4.25...bench-v0.4.26) (2026-11-28)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.65 ([#8823](https://github.com/trycua/cua/issues/8823)) ([a46bee8](https://github.com/trycua/cua/commit/a46bee83a1cbfdd0cfbe8cdaa487fc9e826ee3e1))

## [0.4.25](https://github.com/trycua/cua/compare/bench-v0.4.24...bench-v0.4.25) (2026-11-27)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.64 ([#8761](https://github.com/trycua/cua/issues/8761)) ([0df567e](https://github.com/trycua/cua/commit/0df567ee4abdcac8b979d80cd92b436b5885d9f9))

## [0.4.24](https://github.com/trycua/cua/compare/bench-v0.4.23...bench-v0.4.24) (2026-11-26)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.63 ([#8734](https://github.com/trycua/cua/issues/8734)) ([b333980](https://github.com/trycua/cua/commit/b333980b64003fd81d3a19e3606eb4abbdf3d17c))

## [0.4.23](https://github.com/trycua/cua/compare/bench-v0.4.22...bench-v0.4.23) (2026-11-24)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.62 ([#8679](https://github.com/trycua/cua/issues/8679)) ([6feb735](https://github.com/trycua/cua/commit/6feb735385f8d9ef5e347129ce9f2d0256caedce))

## [0.4.22](https://github.com/trycua/cua/compare/bench-v0.4.21...bench-v0.4.22) (2026-11-23)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.61 ([#8617](https://github.com/trycua/cua/issues/8617)) ([d475fb1](https://github.com/trycua/cua/commit/d475fb11673750f5a85d5dc5aaa4e089525fdc6d))

## [0.4.21](https://github.com/trycua/cua/compare/bench-v0.4.20...bench-v0.4.21) (2026-11-23)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.60 ([#8601](https://github.com/trycua/cua/issues/8601)) ([6e4dfc0](https://github.com/trycua/cua/commit/6e4dfc0a7089eade7fe92eec8e2f495b5825c960))

## [0.4.20](https://github.com/trycua/cua/compare/bench-v0.4.19...bench-v0.4.20) (2026-11-22)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.59 ([#8531](https://github.com/trycua/cua/issues/8531)) ([fc65652](https://github.com/trycua/cua/commit/fc6565225647eee294e38f40191454f39d7c81aa))

## [0.4.19](https://github.com/trycua/cua/compare/bench-v0.4.18...bench-v0.4.19) (2026-11-22)


### Bug Fixes

* **cua-bench:** correct "successfully" spelling in file-removal log ([#8201](https://github.com/trycua/cua/issues/8201)) ([0887c9b](https://github.com/trycua/cua/commit/0887c9b9fad653f3a026708c035932ef7e142e93))

## [0.4.18](https://github.com/trycua/cua/compare/bench-v0.4.17...bench-v0.4.18) (2026-11-22)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.58 ([#8502](https://github.com/trycua/cua/issues/8502)) ([2a15e14](https://github.com/trycua/cua/commit/2a15e141e23d72eb3c73df9a289d2cf079033516))

## [0.4.17](https://github.com/trycua/cua/compare/bench-v0.4.16...bench-v0.4.17) (2026-11-21)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.57 ([#8496](https://github.com/trycua/cua/issues/8496)) ([559d62c](https://github.com/trycua/cua/commit/559d62cff589da10caef3f7e868fc6bd8e621212))

## [0.4.16](https://github.com/trycua/cua/compare/bench-v0.4.15...bench-v0.4.16) (2026-11-20)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.56 ([#8376](https://github.com/trycua/cua/issues/8376)) ([d8b1a15](https://github.com/trycua/cua/commit/d8b1a151b997e78cbcf85d478baf2c40a28b14da))

## [0.4.15](https://github.com/trycua/cua/compare/bench-v0.4.14...bench-v0.4.15) (2026-11-20)


### Bug Fixes

* **deps:** python security bumps (Twisted, pypdf, filelock, virtualenv, litellm, transformers, pyasn1, GitPython, fsspec, joserfc, black, langgraph-sdk) ([#8312](https://github.com/trycua/cua/issues/8312)) ([ee59258](https://github.com/trycua/cua/commit/ee592588b4a6ff6fc8ea929a4354dcb62c64076f))

## [0.4.14](https://github.com/trycua/cua/compare/bench-v0.4.13...bench-v0.4.14) (2026-11-20)


### Bug Fixes

* **deps:** bump mcp to 1.30.0+ (GHSA-qx49-fqc8-xw99) ([#8300](https://github.com/trycua/cua/issues/8300)) ([3d9c32f](https://github.com/trycua/cua/commit/3d9c32fc21e9e9326b330da26e230f8f56c69c0b))

## [0.4.13](https://github.com/trycua/cua/compare/bench-v0.4.12...bench-v0.4.13) (2026-11-20)


### Bug Fixes

* **deps:** bump aiohttp to 3.14.5 (44 Dependabot alerts) ([#8309](https://github.com/trycua/cua/issues/8309)) ([006c897](https://github.com/trycua/cua/commit/006c897412aef0820e43a67beab8fe262a4a9886))

## [0.4.12](https://github.com/trycua/cua/compare/bench-v0.4.11...bench-v0.4.12) (2026-11-19)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.55 ([#8210](https://github.com/trycua/cua/issues/8210)) ([53df2e4](https://github.com/trycua/cua/commit/53df2e420a143ab4eb56e433c923c02e00c652e5))

## [0.4.11](https://github.com/trycua/cua/compare/bench-v0.4.10...bench-v0.4.11) (2026-11-18)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.54 ([#8162](https://github.com/trycua/cua/issues/8162)) ([d4de173](https://github.com/trycua/cua/commit/d4de1736c29f754ae5b0cf607f8fc227118a0698))

## [0.4.10](https://github.com/trycua/cua/compare/bench-v0.4.9...bench-v0.4.10) (2026-11-17)


### Bug Fixes

* **cua-sandbox:** accept cua-driver 0.53 ([#8042](https://github.com/trycua/cua/issues/8042)) ([fcc16eb](https://github.com/trycua/cua/commit/fcc16ebb629eb20a9f1279421185620ca14aa0e5))

## [0.4.9](https://github.com/trycua/cua/compare/bench-v0.4.8...bench-v0.4.9) (2026-11-15)


### Bug Fixes

* **cua-bench:** four cua-bench fixes re-landed from [#4561](https://github.com/trycua/cua/issues/4561) to [#4564](https://github.com/trycua/cua/issues/4564) ([#7849](https://github.com/trycua/cua/issues/7849)) ([6d66549](https://github.com/trycua/cua/commit/6d665496c9209dbbfd2dd472ccc3f36e9a23ff01))

## [0.4.8](https://github.com/trycua/cua/compare/bench-v0.4.7...bench-v0.4.8) (2026-11-15)


### Bug Fixes

* **cua-sandbox:** allow cua-driver 0.52 in the driver extra ([#7840](https://github.com/trycua/cua/issues/7840)) ([a7d3173](https://github.com/trycua/cua/commit/a7d317373f80372c0bc93a130c0e22f5383ba61d))

## [0.4.7](https://github.com/trycua/cua/compare/bench-v0.4.6...bench-v0.4.7) (2026-11-15)


### Bug Fixes

* **cua-sandbox:** allow cua-driver 0.51 ([#7781](https://github.com/trycua/cua/issues/7781)) ([1569bea](https://github.com/trycua/cua/commit/1569bea5977d61d38b5f341bb7632cc809e2f464))

## [0.4.6](https://github.com/trycua/cua/compare/bench-v0.4.5...bench-v0.4.6) (2026-11-14)


### Bug Fixes

* **cua-sandbox:** allow cua-driver 0.50 ([#7767](https://github.com/trycua/cua/issues/7767)) ([e31ab77](https://github.com/trycua/cua/commit/e31ab7705de2806bd22492b70867cb5fb767f224))

## [0.4.5](https://github.com/trycua/cua/compare/bench-v0.4.4...bench-v0.4.5) (2026-11-14)


### Bug Fixes

* **core:** upgrade dnspython and the OpenTelemetry stack (CVE-2026-128089, CVE-2026-126360) ([#7699](https://github.com/trycua/cua/issues/7699)) ([79c4a8d](https://github.com/trycua/cua/commit/79c4a8dd7e0de599cd29739f6c04523aca54835c))

## [0.4.4](https://github.com/trycua/cua/compare/bench-v0.4.3...bench-v0.4.4) (2026-11-13)


### Bug Fixes

* **deps:** upgrade pillow to 13.0.0 and soupsieve to 4.1 (CVE-2026-128066, CVE-2026-128067, CVE-2026-126190) ([#7598](https://github.com/trycua/cua/issues/7598)) ([4d14f88](https://github.com/trycua/cua/commit/4d14f88d9482528ea0e9bdf2c7020d002bcd488d))

## [0.4.3](https://github.com/trycua/cua/compare/bench-v0.4.2...bench-v0.4.3) (2026-11-13)


### Bug Fixes

* **cua-sandbox:** let the driver extra install Cua Driver 0.48 and 0.49 ([#7588](https://github.com/trycua/cua/issues/7588)) ([db29132](https://github.com/trycua/cua/commit/db29132bcf91da170cd7fd98fe7129db08d80c91))

## [0.4.2](https://github.com/trycua/cua/compare/bench-v0.4.1...bench-v0.4.2) (2026-11-12)


### Bug Fixes

* **sandbox:** unpin cua-driver in the driver extra so installs resolve ([#7464](https://github.com/trycua/cua/issues/7464)) ([934d527](https://github.com/trycua/cua/commit/934d527c41320cd17461367f6fe171175eb2b978))

## [0.4.1](https://github.com/trycua/cua/compare/bench-v0.4.0...bench-v0.4.1) (2026-11-10)


### Bug Fixes

* **bench,agent:** allow cua-sandbox 0.10 and widen the cap automatically on sandbox releases ([#7282](https://github.com/trycua/cua/issues/7282)) ([8b4987f](https://github.com/trycua/cua/commit/8b4987f85923d11343727893cacc0ad0a62ae1cb))

## [0.4.0](https://github.com/trycua/cua/compare/bench-v0.3.1...bench-v0.4.0) (2026-11-10)


### Features

* compat gateways for E2B and Daytona, Hetzner as your own cloud, the elastic pool, cua share and the public relay ([#5778](https://github.com/trycua/cua/issues/5778)) ([d4f3f80](https://github.com/trycua/cua/commit/d4f3f8063d7b30a3b3bda2b4c05c565a9dfcb460))


### Bug Fixes

* **sandbox:** the [driver] extra installs the current cua-driver (0.37.0) (CUA-1902) ([#5533](https://github.com/trycua/cua/issues/5533)) ([34f3279](https://github.com/trycua/cua/commit/34f3279247e0e910e4896ee33c499beafdb7ab9a))
* **sdk:** delete the Fleet SDK, pools and claims from the Rust SDK, cua-sandbox, Cua Bench and the apps (CUA-1836) ([#5488](https://github.com/trycua/cua/issues/5488)) ([348c47c](https://github.com/trycua/cua/commit/348c47cc30b1d222844480838ccc4acf53f7a511))
* **security:** distrust the compromised eMudhra intermediates in every Cua client (CUA-1948) ([#5622](https://github.com/trycua/cua/issues/5622)) ([149ea51](https://github.com/trycua/cua/commit/149ea51c613cc840c3760dec822c57b7e65df05a))

## [0.3.1](https://github.com/trycua/cua/compare/bench-v0.3.0...bench-v0.3.1) (2026-10-19)


### Bug Fixes

* **cua-bench:** fail fast on unsupported Windows Arena hosts ([#5356](https://github.com/trycua/cua/issues/5356)) ([2236b53](https://github.com/trycua/cua/commit/2236b5372a372067239a4b5f44efc595e0f8aca1))
* **cua-bench:** pin bench-osworld to verified-20261003-fe6d89d ([#4580](https://github.com/trycua/cua/issues/4580)) ([94e7e9f](https://github.com/trycua/cua/commit/94e7e9fbc1b1bf467ff93f272dccc527f5d61dc6)), closes [#4519](https://github.com/trycua/cua/issues/4519)
* **cua-bench:** raise when the sandbox does not answer in file_exists/directory_exists ([#5194](https://github.com/trycua/cua/issues/5194)) ([1ff5710](https://github.com/trycua/cua/commit/1ff57101e705d5964ca344e26207366a94467dee))
* **cua-bench:** reject missing, nonfinite and nonnumeric evaluator rewards ([#5163](https://github.com/trycua/cua/issues/5163)) ([341d1e1](https://github.com/trycua/cua/commit/341d1e17237815340991376828992115a64ee15c))
* lock the cua SDK checkout at 0.3.1 ([#4593](https://github.com/trycua/cua/issues/4593)) ([fcb386f](https://github.com/trycua/cua/commit/fcb386f4f958d1357af31ccb0056376f06d9db37))
* **python:** cua-sandbox, cua-bench and the playground no longer depend on Fleet; remove cua-train (CUA-1834) ([#5445](https://github.com/trycua/cua/issues/5445)) ([7733289](https://github.com/trycua/cua/commit/773328941ead1b83a616e8b6c5a5ac4851af7114))
* stop Cua Cloud (on="cloud") with a clear "Cua Cloud has ended" error (CUA-1854) ([#5415](https://github.com/trycua/cua/issues/5415)) ([5d78ec8](https://github.com/trycua/cua/commit/5d78ec8b7705d942a3d260b276bcce76614a634c))
