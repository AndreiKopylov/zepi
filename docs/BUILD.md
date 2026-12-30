# Building Zepi on Windows

## Prerequisites

- Windows 10/11 x64 and Git with `core.longpaths=true`.
- VS 2022 Build Tools: **MSVC v143 x64/x86**, its **Spectre libraries**, and **Windows SDK 10.0.26100**.
  The full C++ workload is not required. The Windows scripts set `INCLUDE`, `LIB`, and `PATH`
  directly; check their MSVC path if your toolset version differs.
- Rust **1.100.0** (the toolchain pin is read from `native/zed.json`), Node **22.19+**, Python
  **3.10+**, CMake, and NASM. Bun is needed on `PATH` for tests; `build-agent.cmd` uses its own
  pinned Bun from `native/bun.json`.

## First build

From the repository root:

```powershell
npm ci
npm ci --prefix packages/acp --ignore-scripts
npm ci --prefix packages/runtime
python scripts\native.py fetch
```

`fetch` downloads the Zed archive pinned in `native/zed.json`, checks its SHA-256, prepares the
source tree, and fills Cargo's dependency cache. `win-build.cmd` builds offline. Use the direct
`npm ci` commands above if `npm run setup:acp` fails with `spawn npm ENOENT` on Windows.

Before building:

- Extract `webrtc-win-x64-release.zip` from the `webrtc-0001d84-4` release of
  `zed-industries/livekit-rust-sdks` into
  `.local\upstream\zed\.webrtc-sys\webrtc-0001d84-4\win-x64-release` (the directory should contain
  `include` and `lib`). `native/assets.json` describes the macOS asset, not this Windows archive.
- For the C11 header used by `wasmtime-c-api`, create `.local/msvc-shim/stdalign.h`. The Windows
  scripts already include this directory in `INCLUDE`:

  ```c
  #pragma once
  #ifndef __cplusplus
  #define alignas _Alignas
  #define alignof _Alignof
  #define __alignas_is_defined 1
  #define __alignof_is_defined 1
  #endif
  ```

## Build and run

```powershell
python scripts\native.py prepare
.\win-build.cmd
.\scripts\build-agent.cmd
python scripts\win-run.py
```

- Run `prepare` after changing `native/overlay` or `native/removed-paths.json`. Cargo builds from
  `.local\upstream\zed`; `win-build.cmd` and `scripts\win-check.cmd` refuse a stale overlay.
  After a Zed pin change, move that directory aside before running `python scripts\native.py fetch`
  so unmodified sources also come from the new pin. Reuse the old `.webrtc-sys` assets only if
  the WebRTC pin is unchanged.
- `win-build.cmd` builds `zepi.exe` with `release-fast` into `..\zepi-build\release-fast` by
  default. It uses line-tables-only debug info, incremental compilation for workspace crates, and
  sccache when available. `ZEPI_DEBUG=full` restores full debug info at the cost of a full rebuild.
  `ZEPI_JOBS` defaults to 6; lower it if the machine struggles. `scripts\win-build-bg.cmd` is the
  lower-priority background option (log: `.local\zbuild.log`).
- `scripts\build-agent.cmd` builds `agent.exe` beside the default `release-fast` executable.
  Rebuild it when changing ACP or runtime code embedded in the agent; a Rust rebuild is not needed
  for those changes alone. `win-run.py` also builds the JavaScript ACP entry for development and
  starts Zepi with the prepared Zed tree as its working directory (log: `.local\run.log`). If you
  override the Cargo target directory, note that the launcher uses `ZEPI_BUILD_DIR` and the agent
  script accepts the output directory as its first argument.

## Runtime and dev bundles

- The packaged editor launches `agent.exe` (Bun + pi + ACP), not a Node process. `pi/package.json`
  and `photon/photon_rs_bg.wasm` are shipped beside it in their respective directories. System Node
  is still useful for optional features such as language servers and preview helpers.
- The browser is not bundled. Install **browse** from **Settings → AI → Browser use** to connect
  a real Chromium browser through its extension. There is no bundled Chromium to prepare.
- Native Office viewers don't need Python. For Office agent skills, run
  `powershell -File scripts\prepare-python.ps1 -Deps .\deps` in the checkout to populate
  `deps\python` for development. Without `-Deps`, the script builds `.local\payload\python` for
  packaging instead.
- A dev build with `zepi-root.txt` beside the executable keeps `.zed` and `.pi\agent` there.
  Without that marker, the installed, portable, and dev bundle layouts use `%LOCALAPPDATA%\Zepi`.

If you use the local, untracked `scripts\deploy-bundle.ps1`, pass a dedicated dev bundle directory
with its runtime assets in place. Save and close Zepi first. The script refreshes the executables,
ACP/runtime sources and their `node_modules`; it refuses a directory with an Inno uninstaller.
Packaged copies intentionally omit `node_modules` and ACP tests; pi settings and extensions run as
`agent.exe` subcommands.

## Checks

```powershell
npm run check
npm run test:acp        # Bun; unset OPENCODE_API_KEY first for a clean test environment
npm run test:acp:node   # Windows; also covered by CI
npm run test:runtime
.\scripts\win-check.cmd # link-free Rust check; optionally pass a crate name
cargo test --workspace --locked --manifest-path native/overlay/vendor/gridcraft/Cargo.toml
.\scripts\win-test-zepiui.cmd # full native UI unit suite; run native.py prepare first
```

The runtime tests look for Zepi in the Windows installer registry and then Program Files.
For `agent.exe` they prefer the sibling `zepi-build/release-fast` build before the installed copy.
Override these paths with `ZEPI_TEST_EXE` and `ZEPI_AGENT_EXE`. Close Zepi first. Missing binaries
are skipped in the regular suite unless overridden. `npm run test:lifecycle` and `npm run test:codemode`
require the respective executable. Set `ZEPI_BROWSE_CLI` for `npm run doctor` if the browse checkout
is not next to this repository.

The `tests` workflow runs gridcraft in a separate job on pushes to `main`/`develop` and on pull
requests. For the slower `zepi_ui` suite, run **Zepi UI tests** manually from `main` or `develop` in
GitHub Actions. It requires a dedicated, isolated self-hosted Windows x64 runner labeled
`zepi-native`, with the Windows build prerequisites above and the MSVC path expected by
`win-test-zepiui.cmd`. The workflow installs the pinned Rust toolchain, prepares the overlay, and
stages WebRTC and the MSVC shim. Do not expose this runner to untrusted pull request workflows.

`npm run test:acp` discovers ACP tests except `ecosystem.test.ts` (run `npm run test:ecosystem`
with the external plugins installed). On Windows `npm run test:acp:node` runs only the three
Node-specific network and extension cases skipped by Bun. Do not run it alongside a build.

After building, run `npm run smoke` from the repository or add `-- --root <dev-bundle>` for a dev deploy.
Browse checks cover relay configuration and download verification, not a live Chromium session.
`npm run smoke -- --full` also covers settings, extensions, session ownership, codemode, errors, MCP
and editor files. An installed copy or a portable ZIP lacks the dev modules and tests needed for smoke.
Run `prepare` before checking or testing modified Rust overlay code.

If linking fails with `os error 5`, close the running `zepi.exe`. For `LNK1318 PDB LIMIT`, check
free space in the target directory. `powershell -File scripts\prune-deps.ps1 -DryRun` estimates how
much space stale build artifacts occupy before you decide whether to remove them.

## Packaging

`scripts\build-installer.ps1` prepares the native overlay, builds the stable `release-installer`
editor and agent from the same checkout, and stages them with `.local\payload\python`. It reads
`PRODUCT_VERSION` from the checkout and does not reuse development binaries or saved staging.
Run it without editing the checkout during the build. By default it produces both
`dist\zepi-<version>-setup.exe` (Inno Setup) and `dist\zepi-<version>-portable.zip` from the same
staging tree. Use `-Zip` for just the portable archive or `-KeepStaging` to inspect the bundle.
