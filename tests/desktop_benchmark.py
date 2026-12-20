#!/usr/bin/env python3
"""Measure the real Scrip window under Xvfb on reproducible LaTeX projects."""

import argparse
import ast
import hashlib
import json
import math
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

import gi
from PIL import ImageGrab

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib


def project(directory, kind, patras):
    if kind == "patras":
        shutil.copytree(patras, directory)
        return directory / "main.tex", directory / "content/introduction.tex"
    directory.mkdir()
    if kind == "article":
        preamble = r"\documentclass{article}"
        body = r"\input{late}"
        target = directory / "late.tex"
        target.write_text("A short article used to measure interactive editing.\n")
    else:
        preamble = (
            r"\documentclass{book}" + "\n" + r"\usepackage{tikz}"
            if kind == "figures"
            else r"\documentclass{book}"
        )
        chapters = directory / "chapters"
        chapters.mkdir()
        names = [f"chapter-{index:02}" for index in range(1, 9)]
        target = chapters / f"{names[-1]}.tex"
        for index, name in enumerate(names, 1):
            lines = [rf"\chapter{{Chapter {index}}}"]
            for paragraph in range(45):
                lines.append(
                    rf"\noindent Observation {paragraph + 1} records the measured values "
                    r"at several settings. The relationship $y = a x + b$ describes the "
                    r"local behavior. A second reading tests whether the change persists "
                    r"across consecutive samples.\par"
                )
                if kind == "figures" and paragraph % 10 == 0:
                    lines.append(
                        r"\begin{center}\begin{tikzpicture}"
                        r"\draw[->] (0,0) -- (4,0); \draw[->] (0,0) -- (0,2);"
                        r"\draw[thick] (0,0) parabola (3,1.5);"
                        r"\end{tikzpicture}\end{center}"
                    )
            (chapters / f"{name}.tex").write_text("\n".join(lines) + "\n")
        body = "\n".join(
            [r"\frontmatter", r"\tableofcontents", r"\mainmatter"]
            + [rf"\input{{chapters/{name}}}" for name in names]
        )
    root = directory / "main.tex"
    root.write_text(f"{preamble}\n\\begin{{document}}\n{body}\n\\end{{document}}\n")
    return root, target


def descendants(node):
    if node is None:
        return
    try:
        children = [node.get_child_at_index(i) for i in range(node.get_child_count())]
        yield node
        for child in children:
            yield from descendants(child)
    except GLib.Error:
        return


def wait_for(predicate, description, timeout=90):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = predicate()
        if result:
            return result
        time.sleep(0.01)
    raise RuntimeError(f"Timed out waiting for {description}")


def find(node, predicate):
    for child in descendants(node):
        try:
            if predicate(child):
                return child
        except GLib.Error:
            continue
    return None


def named(node, text):
    return find(node, lambda child: child.get_name().startswith(text))


def source_view(app, contents):
    prefix = contents[:80]
    for node in descendants(app):
        try:
            text = node.get_text_iface()
            if text and Atspi.Text.get_text(text, 0, len(prefix)) == prefix:
                return text
        except GLib.Error:
            continue
    return None


def xdotool(*args):
    subprocess.run(["xdotool", *map(str, args)], check=True)


def click(node, window):
    rect = node.get_component_iface().get_extents(Atspi.CoordType.WINDOW)
    if rect.width < 1 or rect.height < 1:
        return False
    xdotool("mousemove", "--window", window, rect.x + rect.width // 2,
            rect.y + rect.height // 2, "click", 1)
    return True


def move_to_line(app, line):
    def position():
        label = named(app, "Ln ")
        return label.get_name().split() if label else None

    xdotool("key", "ctrl+Home")
    current = wait_for(position, "cursor position")
    for _ in range(120):
        if int(current[1]) == line:
            xdotool("key", "Home")
            return
        xdotool("key", "Down")
        previous = current
        current = wait_for(lambda: (new := position()) and new != previous and new,
                           "cursor movement", timeout=2)
    raise RuntimeError(f"Could not move the cursor to line {line}")


def page_image(app):
    window = find(app, lambda node: node.get_role() == Atspi.Role.FRAME)
    if window is None:
        return None
    rect = window.get_component_iface().get_extents(Atspi.CoordType.SCREEN)
    if rect.width < 100 or rect.height < 100:
        return None
    x = rect.x + rect.width * 3 // 5
    y = rect.y + rect.height // 7
    bounds = (x, y, x + rect.width * 3 // 8, y + rect.height * 3 // 4)
    pixels = ImageGrab.grab(bounds, xdisplay=os.environ["DISPLAY"]).tobytes()
    return hashlib.sha256(pixels).digest()


def rendered_updates(log_path, offset):
    with log_path.open("rb") as trace:
        trace.seek(offset)
        updates = [
            json.loads(line.split(b" ", 1)[1]) for line in trace
            if line.startswith(b"scrip-preview ") and line.endswith(b"\n")
        ]
    return [update for update in updates if update["quality"] != "ready"]


def verified_frame(log_path, offset):
    with log_path.open("rb") as trace:
        trace.seek(offset)
        for line in trace:
            if line.startswith(b"scrip-timing ") and line.endswith(b"\n"):
                event = json.loads(line.split(b" ", 1)[1])
                if event["stage"] == "gtk.verified_edit_paint":
                    return event["ms"]
    return None


def run(binary, directory, kind, edits, chapter_dwell_ms, patras, measure_frame):
    root, target = project(directory / kind, kind, patras)
    env = dict(os.environ, GDK_BACKEND="x11", GSK_RENDERER="cairo", GTK_A11Y="atspi",
               GDK_DEBUG="no-portals",
               GTK_USE_PORTAL="0", GIO_USE_VFS="local", GSETTINGS_BACKEND="memory",
               SCRIP_TRACE_PREVIEWS="1",
               HLATEX_TRACE_TIMINGS="1",
               XDG_CACHE_HOME=str(directory / "cache"),
               XDG_CONFIG_HOME=str(directory / "config"),
               XDG_STATE_HOME=str(directory / "state"))
    started = time.monotonic()
    log_path = directory / "scrip.log"
    with log_path.open("w") as log:
        process = subprocess.Popen([binary, str(root)], env=env, stdout=log, stderr=log)
        app = None
        try:
            desktop = Atspi.get_desktop(0)
            app = wait_for(
                lambda: find(desktop, lambda item: item.get_process_id() == process.pid),
                "Scrip accessibility tree",
            )
            first = wait_for(
                lambda: page_image(app) if named(app, "Title page") or named(app, "Page 1")
                or named(app, "Checking the complete document")
                or named(app, "Preview verified") else None, "first painted page")
            first_ms = milliseconds(started)
            wait_for(lambda: named(app, "Preview verified"), "initial verification")
            initially_verified_ms = milliseconds(started)
            window_id = subprocess.check_output([
                "xdotool", "search", "--onlyvisible", "--pid", str(process.pid), "--name", "^Scrip$"
            ], text=True).splitlines()[0]
            xdotool("windowfocus", window_id)
            contents = target.read_text()
            if kind == "patras":
                xdotool("key", "ctrl+p")
                wait_for(lambda: named(app, "Quick Open"), "Quick Open dialog")
                xdotool("type", "--clearmodifiers", str(target.relative_to(root.parent)))
                wait_for(lambda: named(app, target.name), "nested source search result")
                xdotool("key", "Return")
                wait_for(lambda: source_view(app, contents), "the selected nested source")
            else:
                candidates = [child for child in descendants(app) if child.get_name() == target.name]
                for candidate in candidates:
                    click(candidate, window_id)
                    try:
                        wait_for(lambda: source_view(app, contents), "the selected source", timeout=1)
                        break
                    except RuntimeError:
                        continue
                else:
                    detail = [(item.get_role_name(), [rect.x, rect.y, rect.width, rect.height])
                              for item in candidates
                              if (rect := item.get_component_iface().get_extents(Atspi.CoordType.WINDOW))]
                    raise RuntimeError(f"Could not activate {target}. Candidates: {detail}")
            edit_line = 1 if kind == "article" else 8
            move_to_line(app, edit_line)
            wait_for(lambda: named(app, f"Ln {edit_line}   Col 1"), "the edit position")
            if kind != "patras":
                xdotool("key", "ctrl+Return")
                wait_for(lambda: named(app, "Preview verified"), "verified source view")
            if kind != "article" and chapter_dwell_ms:
                time.sleep(chapter_dwell_ms / 1000)
            samples = []
            for index in range(edits):
                previous = page_image(app) or first
                trace_start = log_path.stat().st_size
                started = time.monotonic()
                xdotool("type", "--clearmodifiers", "--delay", "0", f" Measured edit {index + 1}.")
                wait_for(lambda: rendered_updates(log_path, trace_start)
                         and (current := page_image(app)) and current != previous,
                         "changed preview pixels")
                painted = milliseconds(started)
                chapter_draft = named(app, "Chapter draft") is not None
                wait_for(lambda: named(app, "Preview verified"), "verified edit")
                verified_ms = milliseconds(started)
                updates = rendered_updates(log_path, trace_start)
                sample = {"painted_ms": painted, "chapter_draft": chapter_draft,
                          "verified_ms": verified_ms,
                          "checkpoint": any(update["checkpoint"] for update in updates)
                          if updates else None}
                if measure_frame:
                    sample["verified_frame_ms"] = wait_for(
                        lambda: verified_frame(log_path, trace_start), "verified GTK frame", timeout=5
                    )
                samples.append(sample)
            started = time.monotonic()
            xdotool("type", "--clearmodifiers", "--delay", "0", r" \undefinedBenchmarkCommand")
            wait_for(lambda: named(app, "Action needed"), "LaTeX diagnostic")
            error_ms = milliseconds(started)
            started = time.monotonic()
            xdotool("key", "ctrl+z")
            wait_for(lambda: named(app, "Preview verified"), "recovered verification")
            recovered_ms = milliseconds(started)
            output = directory / "export.pdf"
            xdotool("key", "ctrl+shift+e")
            wait_for(lambda: named(app, "Export verified PDF"), "export dialog")
            started = time.monotonic()
            xdotool("key", "ctrl+a")
            xdotool("type", "--clearmodifiers", "--delay", "0", output.name)
            xdotool("key", "Return")
            wait_for(output.is_file, "exported PDF")
            with output.open("rb") as pdf:
                prefix = pdf.read(5)
                assert prefix == b"%PDF-"
                export_ms = milliseconds(started)
                digest = hashlib.sha256(prefix)
                for block in iter(lambda: pdf.read(1024 * 1024), b""):
                    digest.update(block)
            phases = [json.loads(line.split(b" ", 1)[1]) for line in log_path.read_bytes().splitlines()
                      if line.startswith((b"scrip-timing ", b"hlatex-timing "))]
            return {"fixture": kind, "first_painted_ms": first_ms,
                    "initially_verified_ms": initially_verified_ms, "edit_line": edit_line,
                    "chapter_dwell_ms": chapter_dwell_ms, "edits": samples,
                    "error_ms": error_ms, "recovered_ms": recovered_ms,
                    "export_ms": export_ms, "export_sha256": digest.hexdigest(),
                    "phases": phases}
        except Exception:
            print(log_path.read_text(), end="", file=sys.stderr)
            print([node.get_name() for node in descendants(app)], file=sys.stderr)
            raise
        finally:
            process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def milliseconds(started):
    return round((time.monotonic() - started) * 1000, 1)


def summary(samples):
    ordered = sorted(samples)
    if not ordered:
        return None
    return {"p50": statistics.median(ordered), "p95": ordered[math.ceil(0.95 * len(ordered)) - 1]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scrip", type=Path, required=True)
    parser.add_argument("--fixture", choices=("article", "thesis", "figures"), action="append")
    parser.add_argument("--patras", type=Path, help="Path to the hlatex Patras compatibility fixture")
    parser.add_argument("--verified-frame-limit-ms", type=int,
                        help="Fail if any verified GTK frame reaches this edit-to-paint limit")
    parser.add_argument("--opens", type=int, default=3)
    parser.add_argument("--edits", type=int, default=10)
    parser.add_argument("--chapter-dwell-ms", type=int, default=0,
                        help="Wait after selecting the chapter to model a pause before editing")
    parser.add_argument("--output", type=argparse.FileType("w"), default=sys.stdout)
    args = parser.parse_args()
    if args.patras and not all((args.patras / name).is_file()
                               for name in ("main.tex", "content/introduction.tex")):
        parser.error("--patras must point to the Patras compatibility fixture")
    if args.verified_frame_limit_ms is not None and args.verified_frame_limit_ms <= 0:
        parser.error("--verified-frame-limit-ms must be positive")
    if min(args.opens, args.edits) < 1:
        parser.error("opens and edits must be positive")
    if args.chapter_dwell_ms < 0:
        parser.error("chapter dwell must be nonnegative")
    with subprocess.Popen(["dbus-daemon", "--session", "--nofork", "--print-address"],
                          text=True, stdout=subprocess.PIPE) as bus:
        try:
            response = subprocess.check_output([
                "gdbus", "call", "--address", bus.stdout.readline().strip(),
                "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus",
                "--method", "org.a11y.Bus.GetAddress",
            ], text=True)
            os.environ["AT_SPI_BUS_ADDRESS"] = ast.literal_eval(response)[0]
            Atspi.init()
            measure(args)
        finally:
            bus.terminate()


def measure(args):
    fixtures = list(args.fixture or [])
    if args.patras:
        fixtures.append("patras")
    failed = []
    for kind in fixtures or ("article", "thesis", "figures"):
        measure_frame = kind == "patras" or args.verified_frame_limit_ms is not None
        runs = []
        for _ in range(args.opens):
            with tempfile.TemporaryDirectory(prefix="scrip-benchmark-") as directory:
                runs.append(run(args.scrip.resolve(), Path(directory), kind, args.edits,
                                args.chapter_dwell_ms, args.patras, measure_frame))
        edits = [edit for run_result in runs for edit in run_result["edits"]]
        reported = [edit["checkpoint"] for edit in edits if edit["checkpoint"] is not None]
        frames = [edit["verified_frame_ms"] for edit in edits if measure_frame]
        if args.verified_frame_limit_ms is not None and max(frames) >= args.verified_frame_limit_ms:
            failed.append(f"{kind} reached {max(frames):.1f} ms")
        print(json.dumps({
            "fixture": kind,
            "cold_painted_ms": summary([r["first_painted_ms"] for r in runs]),
            "cold_verified_ms": summary([r["initially_verified_ms"] for r in runs]),
            "first_edit_painted_ms": summary([r["edits"][0]["painted_ms"] for r in runs]),
            "checkpoint_hit_painted_ms": summary([e["painted_ms"] for e in edits if e["checkpoint"]]),
            "warm_painted_ms": summary([e["painted_ms"] for e in edits]),
            "warm_verified_ms": summary([e["verified_ms"] for e in edits]),
            "warm_verified_frame_ms": summary(frames),
            "chapter_drafts": sum(e["chapter_draft"] for e in edits),
            "checkpoint_hits": sum(reported) if reported else None,
            "checkpoint_observations": len(reported),
            "runs": runs,
        }), file=args.output, flush=True)
    if failed:
        raise SystemExit(f"Verified frame target below {args.verified_frame_limit_ms} ms missed: "
                         + "; ".join(failed))


if __name__ == "__main__":
    main()
