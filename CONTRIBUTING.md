# Contributing to Scrip

Open an issue for a bug or feature. Include the Scrip version, distribution, and steps to reproduce the issue. For preview bugs, attach a small LaTeX project and the system information from **About Scrip**.

Before submitting a pull request, run these checks.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

To test live editing, set `HLATEX_TEST_RUNTIME_ARCHIVE` to the installed academic runtime and `HLATEX_TEST_RUNSC` to the pinned gVisor executable, then run `GDK_BACKEND=x11 xvfb-run -a cargo test --release --locked -- --ignored`. The test requires a Linux user session that supports the hlatex sandbox.

## Measure desktop preview latency

Run the measurement against a rootless-installed Scrip binary on a Linux desktop. It opens an article, a thesis, and a figure-heavy book in a virtual display. It records painted and verified timings, exercises LaTeX error recovery, and checks PDF export.

```sh
xvfb-run -a -s '-screen 0 1360x860x24' /usr/bin/python3 tests/desktop_benchmark.py \
  --scrip "$HOME/.local/bin/scrip" --opens 5 --edits 10 --output timings.jsonl
```

The script uses Python GObject with the AT-SPI 2.0 typelib, Pillow with X11 capture, D-Bus, Xvfb, and xdotool. Use the same host and sample counts for comparisons. Set `--chapter-dwell-ms` to measure an edit after time spent reading a verified chapter. The report includes actual screen paint, trace timings, and checkpoint hits.
