# Changelog

All notable changes to Cua Perception releases are documented here.

## [0.2.5](https://github.com/trycua/cua/compare/cua-perception-v0.2.4...cua-perception-v0.2.5) (2027-01-02)


### Bug Fixes

* **cua-perception:** retry wide text lines that lose characters ([#9660](https://github.com/trycua/cua/issues/9660)) ([ffa67f0](https://github.com/trycua/cua/commit/ffa67f06b4d21582349d0b37552a6a5c9aacfc66))
* **cua-perception:** sign and notarize the macOS release binaries ([5c8cb41](https://github.com/trycua/cua/commit/5c8cb4176900c69938a5d11eabdea1fe2d3e9f52))


### Performance Improvements

* **cua-driver:** start the perception worker 2.6 times faster on arm64 ([#11626](https://github.com/trycua/cua/issues/11626)) ([6ae62ee](https://github.com/trycua/cua/commit/6ae62eebf85384b18da3cda7b9ca31fc9f8bd82c))

## [0.2.4](https://github.com/trycua/cua/compare/cua-perception-v0.2.3...cua-perception-v0.2.4) (2026-12-31)


### Performance Improvements

* **cua-driver:** start the perception worker 2.6 times faster on arm64 ([#11626](https://github.com/trycua/cua/issues/11626)) ([6ae62ee](https://github.com/trycua/cua/commit/6ae62eebf85384b18da3cda7b9ca31fc9f8bd82c))

## [0.2.3](https://github.com/trycua/cua/compare/cua-perception-v0.2.2...cua-perception-v0.2.3) (2026-12-19)


### Bug Fixes

* **cua-perception:** retry wide text lines that lose characters ([#9660](https://github.com/trycua/cua/issues/9660)) ([ffa67f0](https://github.com/trycua/cua/commit/ffa67f06b4d21582349d0b37552a6a5c9aacfc66))

## [0.2.2](https://github.com/trycua/cua/compare/cua-perception-v0.2.1...cua-perception-v0.2.2) (2026-11-06)


### Bug Fixes

* **cua-driver:** add SPDX headers to cua-driver sources (CUA-3388) ([#6516](https://github.com/trycua/cua/issues/6516)) ([09ab2d0](https://github.com/trycua/cua/commit/09ab2d0d5f1f64e2ff1a37192484921505ff7114))

## [0.2.1](https://github.com/trycua/cua/compare/cua-perception-v0.2.0...cua-perception-v0.2.1) (2026-09-25)


### Bug Fixes

* **cua-driver:** rotate the perception extension signing key ([#4072](https://github.com/trycua/cua/issues/4072)) ([cf07615](https://github.com/trycua/cua/commit/cf0761552675c6fb020d5950ca7003c9a7e40997))
* **cua-driver:** ship license texts in cua-perception bundles ([#4074](https://github.com/trycua/cua/issues/4074)) ([d6b1751](https://github.com/trycua/cua/commit/d6b1751f2558e86f91c95ada89d7bee2b7512c95)), closes [#3934](https://github.com/trycua/cua/issues/3934)
* **cua-perception:** drop whitespace-only OCR text instead of failing the parse ([#4183](https://github.com/trycua/cua/issues/4183)) ([fe76ccf](https://github.com/trycua/cua/commit/fe76ccff0417fc258ec1c155e67289ca0647d305)), closes [#4181](https://github.com/trycua/cua/issues/4181)

## [0.2.0](https://github.com/trycua/cua/compare/cua-perception-v0.1.0...cua-perception-v0.2.0) (2026-09-23)


### Features

* **cua-driver:** add optional visual perception extension ([681bc44](https://github.com/trycua/cua/commit/681bc44807d1be81a4357f8e158f1c74a81d5a5b))

## 0.1.0

- Establish the candidate-only packaging and verification contract.
