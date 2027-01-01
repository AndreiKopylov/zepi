# AGENTS.md — zepi

Windows port of zepi: an AI workspace on top of Zed (pin in `native/zed.json`) with the
pi 1.11.0 agent (ACP) and office document viewers (xlsx with editing, docx, pptx) on vendored
crafts. Rust (gpui) + TypeScript (pi layer). See README.md for the human-readable intro.

## Repository layout

```
zepi/
├── native/
│   ├── zed.json               # Zed pin: tag, commit, tarball sha256, Rust version
│   ├── appearance.json        # appearance defaults (dark theme, docks)
│   ├── pi-defaults/           # pi seeds: models.json, settings.json, skills (no secrets)
│   └── overlay/               # overlay applied on top of Zed sources (as in upstream zepi)
│       ├── crates/            # modified/new Zed crates (zepi_ui, agent_ui, workspace, zed, ...)
│       │   └── zepi_ui/src/   # sheet_viewer (xlsx), word_viewer (docx), slides_viewer (pptx)
│       ├── vendor/            # gridcraft (xlsx), deckcraft (pptx), wordcraft (docx)
│       └── assets/keymaps/    # default-windows.json (JSONC!) with office viewer bindings
├── packages/
│   ├── acp/                   # ACP adapter: pi as the editor agent (TypeScript)
│   ├── runtime/               # pi runtime: settings, extensions, browser config
│   └── tools/                 # doctor/probe utilities
├── utils/sheetprobe/      # dev-only xlsx->PNG renderer to calibrate Excel view vs Excel (no Zed rebuild)
├── scripts/
│   ├── native.py              # prepare: Zed tarball per pin + overlay + removals
│   ├── win-run.py             # run: seeds configs, launches the release-fast exe
│   ├── build-agent.cmd        # bun build --compile cli.ts -> agent.exe (pinned bun 1.5.0)
│   ├── build-installer.ps1    # staging + Inno Setup; version read from PRODUCT_VERSION
│   ├── zed-update.py          # price a new Zed version in a scratch tree, overlay untouched
│   ├── zed-port-matrix.py     # port cost per overlay file: PORT/KEEP/NEW/DROP
│   └── zed-port-merge.py      # 3-way merge of an overlay file (ours/base/theirs)
├── installer/zepi.iss         # Inno Setup script (per-machine, AppMutex, /DAppVersion)
├── win-build.cmd              # cargo build -p zed --bin zepi --profile release-fast
│                                (`installer` arg switches to the compact release-installer profile)
├── win-run.sh                 # launcher: win-build.cmd outside MSYS path conversion
└── .local/                    # ignored: tarballs, upstream zed tree, build logs
```

## Stack

- Native: Rust 1.100.0, Zed (tarball by pin, sha256 verified), gpui; `release-fast` cargo
  profile (debug is unusable: laggy UI); `release-installer` (strip, thin-LTO) for the installer only;
  target dir outside the repo. Auto-update rides Zed's mechanism (GitHub releases/latest redirect,
  detached non-silent Inno installer). Version single source: `PRODUCT_VERSION` in `zepi_runtime.rs`.
- Agent: single bun binary (agent.exe), TypeScript, ACP; browser on **browse** (opencode,
  MIT): a Rust relay + Chromium extension driving the user's real browser (logins/SSO),
  installed on demand from Settings > Browser.
- Build tools: MSVC v143 + Windows SDK 10.0.26100 + Spectre-mitigated libs v143 (individual Build
  Tools components, not the C++ workload), cmake and nasm in PATH, `.local/msvc-shim/stdalign.h`
  shim for wasmtime-c-api.

## Build, run, test

First build: follow [docs/BUILD.md](docs/BUILD.md#first-build) from the repository root, including
the separate ACP and runtime installs, `native.py fetch`, WebRTC and the MSVC shim.
`win-build.cmd` builds offline. `prepare` does not replace `fetch`.

After setup, run only the commands needed for the change, with user approval:

| PowerShell (repo root) | When to use it |
| --- | --- |
| `python scripts\native.py prepare` | After changes to `native/overlay` or `native/removed-paths.json` |
| `.\win-build.cmd` | Foreground build (default `ZEPI_JOBS=6`) |
| `.\scripts\win-build-bg.cmd` | Background build (default `ZEPI_BG_JOBS=10`, affinity `0x3FF`, below-normal priority); log in `.local\zbuild.log` |
| `.\scripts\win-check.cmd` | Link-free type-check of Zed; optionally pass a crate name (default `ZEPI_JOBS=12`) |
| `.\scripts\win-test-zepiui.cmd` | `zepi_ui` unit tests (default `ZEPI_JOBS=12`; first build ~40 min) |
| `.\scripts\build-agent.cmd` | Rebuild `agent.exe` after ACP or runtime changes |
| `python scripts\win-run.py` | Run with seeded configs |
| `.\scripts\prune-deps.ps1 -DryRun` | Preview cleanup of artifacts older than 7 days (`-Days`) |
| `.\scripts\build-installer.ps1` | Build release binaries and package matching Setup and ZIP |

Dev builds emit line-tables-only PDBs. `ZEPI_DEBUG=full` restores full debug info (one-off full
rebuild). Workspace crates build incrementally; dependencies use sccache when available
(`ZEPI_INCREMENTAL=0` / `ZEPI_NO_SCCACHE=1` to disable). A warm rebuild after a small overlay
edit takes ~3-4 min. See `<target>\cargo-timings\cargo-timing.html` for per-build timings.

- TS tests: `npm run test:acp` (clean env: unset OPENCODE_API_KEY), types: `npm run check`.
- Vendor tests: `cargo test` inside `native/overlay/vendor/gridcraft` (own workspace, fast).
- After medium or large changes, offer to run `npm run smoke -- --root <bundle>` (`--full` adds
  settings, extensions, ownership, codemode, errors, MCP and editor files). Only after a build and approval.
  Use a dedicated **dev bundle**, never the installed application. The local, untracked
  `scripts\deploy-bundle.ps1` is not part of a fresh clone or worktree. If available, follow
  [Runtime and dev bundles](docs/BUILD.md#runtime-and-dev-bundles). It mirrors
  `packages/{acp,runtime}/node_modules` via `sync-acp-modules.ps1` and copies both test trees
  and `packages/acp/adapter`. Suites run with `bun test` like `test:acp` (node/tsx trips on
  one fixture subtest). Smoke exits with code 2 on an installer-style root.

## Conventions

- Code, identifiers and code comments are English. Existing Russian comments were translated or
  removed; keep it that way.
- User-facing docs: README.md (English) and README.ru.md (Russian); AGENTS.md is English.
- Commit messages are English, matching the repository history.
- No secrets or internal endpoints in the repo: `native/pi-defaults` ships a neutral example
  (key via `$PROVIDER_API_KEY`); corp deployments keep their own seeds inside the bundle,
  never sync them back from the repo.
- Do not commit or push without an explicit user request.

## Gotchas (verified the hard way)

- Cargo builds from `.local/upstream/zed`, not `native/overlay`. Run `native.py prepare` after
  changing `native/overlay` or `native/removed-paths.json`. `native.py guard` checks the Zed pin
  and overlay stamp, **not** `removedSha256`. For a new Zed pin, follow [Build and run](docs/BUILD.md#build-and-run).
- Keep foreground builds at `ZEPI_JOBS=6` for desktop responsiveness, not memory. On 16 cores,
  10+ unrestricted jobs froze Windows; 12 was fatal under `debug=full`. The background script
  sets `ZEPI_JOBS` from `ZEPI_BG_JOBS` and limits CPU affinity. Check and test defaults are separate.
- zepi-build/release-fast/deps grows without bound across zed.json pin bumps and profile
  switches (cargo never deletes superseded artifacts). Run `scripts\prune-deps.ps1` by hand when
  disk runs low: it deletes deps, build and incremental artifacts older than a week plus old
  cargo-timings; the next build recreates anything still needed (Nov 2026: ~35 GB by hand, then
  ~24 GB by the script).
- Unlike upstream Zed, Zepi intentionally removed Keep/Reject for agent edits. Any remaining
  Keep/Reject or Undo Reject code, UI, keybindings, and tests are legacy, not supported functionality.
  Do not restore or re-enable them during bug fixes or Zed updates.
- `default-windows.json` is JSONC with comments; `json.load` is not a validity check.
- For a new office hotkey, update the overlay keymap and the seed in `zepi_runtime::prepare_settings`.
  The seed only creates `config/keymap.json` if missing. Never edit an existing user profile or
  replace installed binaries without separate user approval.
- Bundle sync only via `robocopy /XJ` (symlink packages/runtime/node_modules/zepi recurses);
  in Git Bash double the slashes (`//MIR //XJ`).
- Smoke vs installer layout: `build-installer.ps1` cuts packages node_modules, `acp/{adapter,test}`
  and `runtime/bin/pi-{settings,extensions}.mjs` on purpose (agent.exe subcommands replace them);
  never "fix" a missing-node_modules failure on a shipped bundle by syncing repo node_modules into
  it — run the smoke against a dev deploy instead.
- A dev bundle is not automatically isolated. With `zepi-root.txt` beside the exe, state lives
  there in `.zed` and `.pi\agent`. Without it, even a dev bundle uses `%LOCALAPPDATA%\Zepi\{zed,pi}`
  like the installed application.
- After manually replacing an installed exe, check `icacls <exe>` for a Low integrity label,
  especially when copying via `C:\temp`. A Low-labeled `zepi.exe` runs Zepi and its agent at Low
  integrity, preventing writes to the normal user profile and causing `EPERM` on the extensions
  lock. Use `icacls <exe> /setintegritylevel M` if needed, then restart Zepi normally; this may
  refresh inherited file permissions. Do not change the user's profile ACL or run Zepi elevated.
- Replace installed binaries only after a full Zepi exit (check `zepi`/`agent` processes first),
  then launch once. Overlapping instances overwrite the last-session record, so the next start
  restores a welcome-only session and the open projects appear lost (they stay in Recents).
- Excel holds open xlsx files with a sharing lock: writes fail with os error 32 and surface as the
  stock "Failed to save" prompt.
- gpui caches textures globally by `Image.id`: slides/word rasters carry a per-view `image_tag`,
  otherwise two open decks/documents swap pictures.
- pi defers session journal creation: fork/clone of an empty session must materialize the journal
  via `appendZepiEntry`, else ENOENT in detachHistoricalAgents.
- xlsx row resize persists only with `LineInfo.custom = true` (writer emits `customHeight`).
- The gridcraft streaming parser must not charge nodes inside split (streamed) elements against
  its kept-node budget, or big sheets get flagged damaged and lose `<cols>`.
- xlsx font sizes are points: render at pt * 4/3 px, else text fits differently than in Excel.
- When updating vendored gridcraft or wordcraft, reapply the matching local patch:
  `scripts/gridcraft-local-patches/gridcraft-local.patch` (XLSX rich text) or
  `scripts/wordcraft-local-patches/wordcraft-local.patch`. Word measurements and rationale
  live in the team wiki (7-zepi/патчи-wordcraft).
- browse relay bakes OPENCODE_BROWSER_TOOLS at startup: changing tools mode needs `browse restart`
  with the env (ensureRelayMode); a dead relay is revived on session start with a restart backoff.
- Updating browse while running hits EBUSY on browse.exe: stopBrowse (taskkill) before copying.
- photon_rs_bg.wasm must sit next to agent.exe (photon/): the bun binary bakes the build-machine
  path, pi redirects the read to the exe-dir fallback.

## Documentation

README.md — intro, distribution layout, licenses; `native/zed.json` — Zed pin;
`vendor/*/VENDOR.md`, `NOTICE` — vendored code provenance;
`LICENSE` — GPL-3.0-or-later.
