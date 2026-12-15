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

<details>
<summary>Linux requirements</summary>

Scrip runs on x86-64 Linux and uses GTK 4, libadwaita, GtkSourceView 5, and SQLite from your distribution. On Debian or Ubuntu, the runtime packages are `libgtk-4-1 libadwaita-1-0 libgtksourceview-5-0 libsqlite3-0`. See the [hlatex requirements][requirements] for the sandbox and installer.

</details>

## Use Scrip

| Action | Shortcut |
| --- | --- |
| Open the main `.tex` file | Ctrl+O |
| Save project files | Ctrl+S |
| Preview at the cursor | Ctrl+Enter |
| Export a verified PDF | Ctrl+Shift+E |
| Compare the active file with its disk version | Ctrl+Shift+R |

Switch between files in the project sidebar. The preview follows edits and keeps the last successful page visible if compilation fails. Open **Preferences** to change the theme, editor font, or preview behavior.

Ctrl+click a verified preview to jump to the corresponding source. After an interrupted session, reopen the project to restore local drafts of your unsaved changes.

Open **Build Diagnostics** from the app menu to copy the engine version, active profile, and last build error code. You can review a compiler excerpt before choosing to include it.

## Build from source

Install Rust 1.92 or newer. On Debian or Ubuntu, install `build-essential pkg-config libgtk-4-dev libadwaita-1-dev libgtksourceview-5-dev libsqlite3-dev`.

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
