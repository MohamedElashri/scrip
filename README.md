# Scrip

[![Latest release](https://img.shields.io/github/v/release/MohamedElashri/scrip)][releases]
[![CI](https://github.com/MohamedElashri/scrip/actions/workflows/ci.yml/badge.svg?branch=main)][ci]
[![Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)

**A native Linux LaTeX editor with live PDF preview.**

Edit a multi-file project, jump to source diagnostics, and export a verified PDF from one window. [hlatex][hlatex] powers compilation and preview.

![Scrip showing the project sidebar, LaTeX source, and verified PDF preview side by side](docs/scrip.webp)

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/MohamedElashri/scrip/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
scrip paper/main.tex
```

The rootless installer downloads the [latest release][releases], hlatex, and its pinned XeLaTeX runtime.

Large projects and documents that need bibliography or reference passes can take several seconds to update the preview.

Use **About Scrip → Check for Updates** to look for a new release. Copies installed with the rootless installer can use **Install and Restart** to update in place.

<details>
<summary>Linux requirements</summary>

Scrip runs on x86-64 Linux and uses GTK 4, libadwaita, GtkSourceView 5, and SQLite from your distribution. On Debian or Ubuntu, the runtime packages are `libgtk-4-1 libadwaita-1-0 libgtksourceview-5-0 libsqlite3-0`. See the [hlatex requirements][requirements] for the sandbox and installer.

</details>

## Use Scrip

| Action | Shortcut |
| --- | --- |
| Open the main `.tex` file | Ctrl+O |
| Create a project from a starter | Ctrl+N |
| Open a file, symbol, recent project, or command | Ctrl+P |
| Save project files | Ctrl+S |
| Find and replace across project sources | Ctrl+Alt+F |
| Rename or move the active source | F2 |
| Complete a citation or reference key | Ctrl+Space |
| Go to a citation or reference definition | F12 |
| Build or cancel the PDF | Ctrl+Enter |
| Show build problems | Ctrl+Shift+M |
| Find text across the verified PDF | Ctrl+Shift+F |
| Export a verified PDF | Ctrl+Shift+E |
| Compare the active file with its disk version | Ctrl+Shift+R |

Use **Open Project Folder** and choose the main source on the first visit. **Project Settings** remembers the main file and build profile. Right-click a source or folder in **Files** to create, rename, or move sources.

Use the arrow next to **Open project** to open a recent project. Scrip reopens the last available project when launched without a file or folder. Change this in **Preferences → General → Startup**.

Project search includes unsaved buffers and shows a replacement preview before applying edits. **Outline** jumps to document headings, and **Problems** links build messages to source when a location is available. Use **Build Diagnostics** to copy technical details for an issue report.

Verified PDFs scroll continuously. Enter a page number to jump directly to it, or use Home, End, and the arrow keys while the preview has focus. The zoom menu offers **Fit Width**, **Fit Page**, **Actual Size**, and single-page mode. Ctrl+scroll zooms the preview.

Search the verified PDF to highlight matches, then use F3 and Shift+F3 in the preview to cycle through them. Ctrl+click a verified page to jump to source. Open the PDF in your system viewer from the app menu. **Export PDF** remembers the last destination for each project.

Click **Build** to compile the current source, including unsaved edits, with Live on or off. The last verified PDF stays available while a manual build runs. Click **Cancel** to stop it. Live mode shows eligible chapter drafts while XeLaTeX verifies the complete document.

When hlatex supplies a first-pass **Draft PDF**, you can scroll it while XeLaTeX checks references and layout. PDF search, source links, and export use the verified document.

Scrip keeps a private engine cache so it can reopen an unchanged PDF at the last viewed page. Run Scrip with `--temporary-engine` to keep engine working files for the current session only.

Set the project or document spelling language with an installed `enchant-2` dictionary. Search **Preferences** to find settings across **Appearance**, **Fonts**, **Editor**, **Preview**, and **General**. After an interrupted session, reopen the project to recover unsaved edits.

## Build from source

Install Rust 1.92 or newer. On Debian or Ubuntu, install `build-essential pkg-config libglib2.0-dev-bin libgtk-4-dev libadwaita-1-dev libgtksourceview-5-dev libsqlite3-dev`.

```sh
git clone https://github.com/MohamedElashri/scrip.git
cd scrip
cargo build --release --locked
cargo test --locked
```

To use an existing hlatex service, run `target/release/scrip --socket /path/to/service.sock paper/main.tex` with `--profile` set to the service's toolchain. Pass `--runtime-archive` and `--runsc` to start the engine within Scrip. See [Contributing](CONTRIBUTING.md) for the live preview test.

[releases]: https://github.com/MohamedElashri/scrip/releases/latest
[ci]: https://github.com/MohamedElashri/scrip/actions/workflows/ci.yml
[hlatex]: https://github.com/MohamedElashri/hlatex
[requirements]: https://github.com/MohamedElashri/hlatex#install
