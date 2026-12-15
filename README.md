# Scrip

Scrip is a native Linux LaTeX editor powered by [hlatex](https://github.com/MohamedElashri/hlatex). It combines a source editor, project files, live PDF preview, and source-linked diagnostics in one window.

## Install

On x86-64 Linux, run as your regular user. Scrip uses GTK 4, libadwaita, GtkSourceView 5, and SQLite from your distribution. The installer sets up hlatex and its pinned XeLaTeX runtime.

```sh
curl -fsSL https://raw.githubusercontent.com/MohamedElashri/scrip/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
scrip paper/main.tex
```

On Debian or Ubuntu, the runtime libraries are `libgtk-4-1 libadwaita-1-0 libgtksourceview-5-0 libsqlite3-0`. See the [hlatex requirements](https://github.com/MohamedElashri/hlatex#install) for the sandbox and installer.

## Use Scrip

Open the main `.tex` file with **Ctrl+O** and switch between included files in the project sidebar. The preview updates as you type. If compilation fails, Scrip keeps the last successful page and shows the error. Use **Ctrl+S** to save and **Ctrl+Shift+E** for a verified build. Set the theme to System, Light, or Dark in **Preferences**, where you can also adjust font, spacing, and preview behavior.

To use an existing hlatex service, launch `scrip --socket /path/to/service.sock paper/main.tex`. Set `--profile` to match the service if it uses a different toolchain.

## Build and contribute

Install Rust 1.92 or newer. On Debian or Ubuntu, install `build-essential pkg-config libgtk-4-dev libadwaita-1-dev libgtksourceview-5-dev libsqlite3-dev`.

```sh
git clone https://github.com/MohamedElashri/scrip.git
cd scrip
cargo build --release --locked
cargo test --locked
```

Run `target/release/scrip --socket /path/to/service.sock paper/main.tex` or pass `--runtime-archive` and `--runsc` to host the engine in the editor. See [Contributing](CONTRIBUTING.md) for the live preview test.

[Apache License 2.0](LICENSE).
