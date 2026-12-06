# Zepi

[English](README.md) | [Русский](README.ru.md)

**A Windows workspace for code and office documents with an agent built in.**

Zepi wires the [Zed](https://github.com/zed-industries/zed) editor to the
[pi](https://github.com/earendil-works/pi) agent over ACP. One window holds code, terminal, git and a
chat with your model plus viewing and editing `.pptx`, `.docx` and `.xlsx` without Microsoft Office.

> Status: **beta**. Every [release](../../releases) lists the Zed base and the bundled pi
> version it carries.

## What it does

| Area              | Capabilities                                                                                                                                     |
|:----------------- |:------------------------------------------------------------------------------------------------------------------------------------------------ |
| **Code**          | Full Zed editor: LSP, git, terminal, panels, themes, multi-cursor, command palette                                                               |
| **Agent**         | Chat with your provider's models, tools (files, search, PowerShell, codemode), subagents, sessions (`/fork`, `/export`, `/compact`), MCP, skills |
| **Presentations** | `.pptx`: slide strip with zoom and search, text editing, send a slide or a region to the agent                                                   |
| **Documents**     | `.docx`: paginated view, search, editing, send a fragment to the agent                                                                           |
| **Spreadsheets**  | `.xlsx`: sheets, formulas, cell editing saved straight to disk                                                                                   |
| **Rendering**     | `zepi office render` turns pptx/docx/xlsx into PNGs with the same engine the viewer draws with — no LibreOffice, no Office                            |

The agent handles documents on its own: bundled skills `zepi-office-docs`, `zepi-docx`, `zepi-xlsx`,
`zepi-deck-build`, `zepi-deck-design`, `zepi-office-qa` plus a bundled Python 3.13 with python-docx,
openpyxl, python-pptx, pypdf and Pillow. Nothing to install.

## Install

1. Download the latest installer (`zepi-<version>-setup.exe`) from [Releases](../../releases).
2. Run it and accept the UAC prompt. Zepi installs to `C:\Program Files\Zepi` and appears under
   Settings → Apps.
3. Pick components:
   - **Zepi** — editor and agent (required);
   - **Python for Office documents** — needed for `.docx`/`.xlsx`/`.pptx` (56 MB).
4. Configure a model provider in the agent settings (`Settings → Agent`) or in
   `%LOCALAPPDATA%\Zepi\pi\models.json`. No providers ship with the build: bring your own endpoint
   and key.

Settings, sessions and skills live in `%LOCALAPPDATA%\Zepi`; updates never touch them. Zepi
checks [Releases](../../releases) and updates itself through a detached installer prompt.

### Requirements

- Windows 10/11 x64.
- A model provider (any OpenAI-compatible endpoint, or one of pi's built-in providers).
- For the agent's browser tools: a Chromium-family browser with the **browse** extension
  (opencode, MIT). browse drives your real browser (logins/SSO) via a Rust relay; install it
  on demand from Settings > Browser.
- The editor and agent need no system runtime (the agent is a bundled bun binary). Optional
  features use system tools: Node.js for language servers/preview, bun for MCP servers. Python is bundled.

## How it is built

```
zepi.exe                 editor + agent host (Rust: Zed plus the Zepi overlay)
agent.exe                bun binary: ACP adapter + pi, no Node at runtime
packages/                adapter/runtime sources + preview helpers
deps/python/             CPython 3.13 with document libraries
native/                  appearance, pi defaults, skills
```

State lives in `%LOCALAPPDATA%\Zepi\{zed,pi}`; viewer images and renders go to
`%LOCALAPPDATA%\Zepi\{temp,render}` and expire after 7 days.

## Building from source

Install the [Windows build prerequisites](docs/BUILD.md#prerequisites), then run from the repository root:

```powershell
npm ci
npm ci --prefix packages/acp --ignore-scripts
npm ci --prefix packages/runtime
python scripts\native.py fetch
```

Before building, set up the Windows WebRTC libraries and the `stdalign.h` shim as described in
[`docs/BUILD.md`](docs/BUILD.md#first-build). Then build and run:

```powershell
python scripts\native.py prepare
.\win-build.cmd
.\scripts\build-agent.cmd
python scripts\win-run.py
```

## Settings

Zepi reads its own knobs from the `zepi` section of the Zed `settings.json`
(`%LOCALAPPDATA%\Zepi\zed\config\settings.json`), grouped by area:

```json
{
  "zepi": {
    "agent": {
      "threadLineHeight": 1.5,
      "composer": { "minLines": 5, "maxLines": 12 }
    },
    "office": {
      "reloadDebounceMs": 600,
      "raster": { "cacheCap": 12, "maxPixels": 6000000 },
      "pageGap": 14,
      "zoomStep": 10,
      "sheet": { "fontScale": 1.25 }
    }
  }
}
```

- `agent.threadLineHeight` — line spacing of the agent thread markdown.
- `agent.composer.minLines` / `maxLines` — initial / maximum auto-height of the composer.
- `office.reloadDebounceMs` — delay before reloading a changed office file.
- `office.raster.cacheCap` / `maxPixels` — raster cache size / per-page pixel budget (Word/PPTX).
- `office.pageGap` — gap between pages/slides in the strip.
- `office.zoomStep` — wheel-zoom step, percent.
- `office.sheet.fontScale` — spreadsheet font calibration vs Excel (pt to px); tune it if text
  looks larger or smaller than in Excel.

Values are re-read when the file changes; no restart is needed.

## Beta limitations

- The installer is unsigned, so SmartScreen warns about an unknown publisher.
- No models are bundled; without a key the agent stays silent.

## Credits

- [Zed Industries](https://github.com/zed-industries/zed) — editor and the gpui platform.
- [tony3liu](https://github.com/tony3liu/eido) — eido: the first Zed + pi pairing on Windows, from
  which Zepi descends.
- [Mario Zechner](https://github.com/earendil-works/pi) — the pi agent and the ACP protocol.
- [storytold](https://github.com/storytold) — gridcraft, deckcraft, wordcraft (document engines).
- [browse](https://github.com/anomalyco/browse) (opencode, MIT) — real-browser automation via a Rust relay + Chromium extension.
- [browser-use](https://github.com/browser-use) — the page text-model helpers (MIT).
- The Node.js and crate/npm dependency communities.

## License

Code in this repository is **GPL-3.0-or-later** (`LICENSE`): the overlay is derived from Zed
(Apache-2.0 or GPL-3.0-or-later, GPL chosen) and from eido. pi packages are GPL-3.0-or-later.
Vendored gridcraft/deckcraft/wordcraft keep MIT OR Apache-2.0; their texts and attribution live in
their directories, summarised in `NOTICE`. Trademarks belong to their owners.
