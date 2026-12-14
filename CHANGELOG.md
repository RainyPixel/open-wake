# Changelog

## [0.5.1](https://github.com/RainyPixel/open-wake/compare/v0.5.0...v0.5.1) (2026-12-14)


### Bug Fixes

* **doctor:** detect shared home hooks once ([dde9c95](https://github.com/RainyPixel/open-wake/commit/dde9c957b1cba2336cbeed610e4799a2e8c8a047))
* **doctor:** detect shared home hooks once ([828af56](https://github.com/RainyPixel/open-wake/commit/828af56566aa039adb6a79d0020d413173adc9d2))

## [0.5.0](https://github.com/RainyPixel/open-wake/compare/v0.4.2...v0.5.0) (2026-12-14)


### ⚠ BREAKING CHANGES

* **cli:** use job spec v2 and the installer for upgrades.
* **core:** require v4 conditions and v2 leases. Use scope user. An inaccessible configured runtime directory now fails registration.

### Features

* **cli:** recover jobs and collect old logs ([3437b6b](https://github.com/RainyPixel/open-wake/commit/3437b6beeab0653e069f3c1d3f08f6498582b6b6))
* **core:** separate job results from waits ([60ca519](https://github.com/RainyPixel/open-wake/commit/60ca519ad78925aa2aac187f53b5e8d10f3c555e))
* **release:** verify signed archives on install ([5164d97](https://github.com/RainyPixel/open-wake/commit/5164d971d03d2b67169eaf7622edbff8b73598b0))


### Bug Fixes

* **jobs:** preserve supervision across startup ([f76301f](https://github.com/RainyPixel/open-wake/commit/f76301fc829c2c5fe490e963e89477af3aac1e46))
* **setup:** preserve neighboring hook settings ([2a59f61](https://github.com/RainyPixel/open-wake/commit/2a59f6126ddc08e1a5e6f9f0b4a65e4b624994a6))
* **skill:** prefer native waits in sandboxes ([2acb6ff](https://github.com/RainyPixel/open-wake/commit/2acb6ffa793fee2a5b48262fd3ce4e279a5034a9))

## [0.4.2](https://github.com/RainyPixel/open-wake/compare/v0.4.1...v0.4.2) (2026-09-24)


### Bug Fixes

* **doctor:** clarify hook readiness ([949bd63](https://github.com/RainyPixel/open-wake/commit/949bd63e9486d066c55f81e0620e5026f87cf0ee))

## [0.4.1](https://github.com/RainyPixel/open-wake/compare/v0.4.0...v0.4.1) (2026-08-28)


### Bug Fixes

* **lifecycle:** enforce condition deadlines ([26b7c27](https://github.com/RainyPixel/open-wake/commit/26b7c27f398f059023281d68ae0a1121a3c84759))

## [0.4.0](https://github.com/RainyPixel/open-wake/compare/v0.3.0...v0.4.0) (2026-08-27)


### Features

* **lifecycle:** make hook recovery durable ([cbf2a47](https://github.com/RainyPixel/open-wake/commit/cbf2a47858837fcca434e0ab50f270abb1b5f454))


### Bug Fixes

* **lifecycle:** use portable guard signal ([6e9ea8b](https://github.com/RainyPixel/open-wake/commit/6e9ea8bce1a210d811b74cafcff49fb0150694c1))

## [0.3.0](https://github.com/RainyPixel/open-wake/compare/v0.2.4...v0.3.0) (2026-08-20)


### ⚠ BREAKING CHANGES

* **lifecycle:** remove --interval and --check-every. Use --poll-every for external predicates and --checkpoint-every for model-visible progress checkpoints.

### Features

* **lifecycle:** recover interrupted hooks ([5fd4bb8](https://github.com/RainyPixel/open-wake/commit/5fd4bb847e2423e6dc0fca1e8a5afa662cd986e2))


### Bug Fixes

* **release:** keep breaking bumps pre-1.0 ([9277b76](https://github.com/RainyPixel/open-wake/commit/9277b76dddc6d3b4daba4b93cd36d7e85d19fb35))

## [0.2.4](https://github.com/RainyPixel/open-wake/compare/v0.2.3...v0.2.4) (2026-08-16)


### Bug Fixes

* **lifecycle:** make cancellation terminal ([179cc43](https://github.com/RainyPixel/open-wake/commit/179cc43dcda9674a2e0f97a8deb38b0c79fbce72))

## [0.2.3](https://github.com/RainyPixel/open-wake/compare/v0.2.2...v0.2.3) (2026-08-15)


### Bug Fixes

* **setup:** enable installed hooks ([74d6bc5](https://github.com/RainyPixel/open-wake/commit/74d6bc5e0acd839d392ced432a82c9b06cba7bb4))

## [0.2.2](https://github.com/RainyPixel/open-wake/compare/v0.2.1...v0.2.2) (2026-08-15)


### Bug Fixes

* **doctor:** detect missed stop hooks ([dad2582](https://github.com/RainyPixel/open-wake/commit/dad2582a7bc59ef5bb9d00a48f738276ecb16e73))
