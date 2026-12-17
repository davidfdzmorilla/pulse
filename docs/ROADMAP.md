# Roadmap

> **Draft for the maintainer to confirm.** This lists known gaps and open
> directions taken from the repository's own status documents. It's a picture
> of where Pulse stands, not a list of promises or dates. What gets built is
> decided in issues and pull requests.

What Pulse does today: [README](../README.md#what-you-can-do). What changed in
each version: [CHANGELOG](../CHANGELOG.md).

## Towards 1.0

Pulse is in `0.x`: any release may change things (how versions are numbered:
[PUBLICAR.md](PUBLICAR.md#qué-número-toca)). 1.0.0 is a promise, not a date:
projects saved with it open and sound the same in every 1.x, and work is not
lost. It is released when all of this holds:

| Criterion | State (2026-12-16) |
|---|---|
| Stable project format: a project saved in 1.0 opens the same in any 1.x, with tests that hold it | Saved projects already keep their sound when a fix changes it; the format is not frozen |
| Every area audited, each finding fixed with a test | Done on 2026-12-16 for every area: saving and recovery, MIDI, automation, audio and recording, export, VST3 plugins, Session and Arrangement. The audits drive the model and the engine, not the window: dragging with the mouse and the menus are not covered |
| No known crash or loss of work, over some weeks of real use | Not yet: the audits found a crash (fixed in #312), takes that were lost (#317 to #322) and plugin settings lost on undo (#325), all fixed in December 2026. The weeks of real use without one start from there |
| Windows published, or 1.0 said plainly to be macOS only | Windows packages are not attached to releases (see Platforms) |
| The updater checked end to end on every platform published | Not checked for 1.0 |

The way there: 0.2.0 with the next release that brings features, a minor
version for each block of features and patches for fixes; then a release candidate (`1.0.0-rc.1`) with features
frozen, and 1.0.0 after a couple of weeks without serious faults.

## Platforms

| Item | State | Source |
|---|---|---|
| Windows test suite green on CI | ✅ Green on `main` since 2026-11-05 (red from 2026-10-29). The engine's stress tests take about 5 minutes there since 2026-11-16 (they took 27) | [PLATFORM_SUPPORT.md](PLATFORM_SUPPORT.md#pruebas-de-windows-en-la-ci), [FIRST_CONTRIBUTIONS.md #3](FIRST_CONTRIBUTIONS.md#3-windows-ci-make-the-engine-stress-tests-fast-again) |
| Scripted window start on Windows CI | ✅ Passes since 2026-11-05 (it overflowed the 1 MB main-thread stack; Pulse now links with 8 MB) | [PLATFORM_SUPPORT.md](PLATFORM_SUPPORT.md#pruebas-de-windows-en-la-ci) |
| Windows tested on real hardware (audio, MIDI, plugins, display scaling) | Not done | [WINDOWS_SUPPORT.md](WINDOWS_SUPPORT.md#pendiente-de-verificar-en-windows) |
| Windows packages attached to releases | Not yet | [BUILD_WINDOWS.md](BUILD_WINDOWS.md) |
| Windows code signing (Authenticode) | No certificate | [WINDOWS_SUPPORT.md](WINDOWS_SUPPORT.md#limitaciones-conocidas) |
| ASIO on Windows | Not enabled (needs Steinberg's SDK and license) | [WINDOWS_SUPPORT.md](WINDOWS_SUPPORT.md#limitaciones-conocidas) |
| macOS notarization (Apple Developer ID) | Not done: self-signed certificate | [INSTALL_MACOS.md](INSTALL_MACOS.md) |
| Intel Macs | Not built | `rust-toolchain.toml` targets `aarch64-apple-darwin` only |
| Linux | Not supported. First step: make it compile | [FIRST_CONTRIBUTIONS.md #4](FIRST_CONTRIBUTIONS.md#4-cargo-check-on-linux) |

## Reach

| Item | State |
|---|---|
| English (and other languages) in the interface | Done (English): **Ajustes › Idioma · Language** (Spanish or English, the system's by default), the whole interface translated. Texts live in `crates/app/src/en.rs`; other languages would add a table like it |
| English user guide | Done: `docs/guide.md`, shown in the app when the interface is in English |
| Demo video | Not recorded yet: [DEMO_VIDEO_PLAN.md](DEMO_VIDEO_PLAN.md) |

## Music features

New music features are chosen as the project goes, favouring tools that work
from analysis of your own audio (the direction behind audio to MIDI, the
chord track and the mixing assistant). No list is committed yet.

<!-- MAINTAINER: add the next planned features here when decided. -->

Ideas are welcome as [feature requests](https://github.com/davidfdzmorilla/pulse/issues/new?template=02-feature-request.yml).
