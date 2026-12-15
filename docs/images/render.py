#!/usr/bin/env python3
"""Render the README media from the HTML/CSS scene in scene.html.

Requires Playwright (with a system Chrome/Edge channel) and ffmpeg on PATH:

    python docs/images/render.py stills
    python docs/images/render.py hero

Every asset is a recreation: the text and numbers come from real turns against
the throwaway `cola-demo` project, rendered from HTML/CSS rather than cropped
from screenshots. See docs/images/README.md for the provenance and the sanitising
rules (no absolute paths, personal names, avatars or tokens).
"""
from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCENE_URL = (HERE / "scene.html").as_uri()

STILLS = {
    "permission-card.png": ("permission", 360, 450, 2),
    "question-card.png": ("question", 360, 680, 2),
    "file-viewer.png": ("file-viewer", 360, 520, 2),
    "sessions.png": ("sessions", 360, 358, 2),
    "turn-diff.png": ("turn-diff", 620, 326, 2),
}


def launch(pw, width: int, height: int, scale: int, channel: str = "auto"):
    channels = ("chrome", "msedge") if channel == "auto" else (channel,)
    last_error = None
    browser = None
    for candidate in channels:
        try:
            browser = pw.chromium.launch(channel=candidate, headless=True)
            break
        except Exception as exc:  # try the other installed system browser
            last_error = exc
    if browser is None:
        raise RuntimeError(
            "could not launch system Chrome or Edge (tried: " + ", ".join(channels) + ")"
        ) from last_error
    try:
        context = browser.new_context(
            viewport={"width": width, "height": height},
            device_scale_factor=scale,
        )
        page = context.new_page()
    except Exception:
        browser.close()
        raise
    return browser, page


def open_scene(page, scene: str) -> None:
    page.goto(f"{SCENE_URL}?scene={scene}", wait_until="load")
    page.wait_for_function("window.sceneReady === true")


def render_stills(out_dir: Path, channel: str = "auto") -> None:
    from playwright.sync_api import sync_playwright

    out_dir.mkdir(parents=True, exist_ok=True)
    with sync_playwright() as pw:
        for filename, (scene, width, height, scale) in STILLS.items():
            browser = None
            try:
                browser, page = launch(pw, width, height, scale, channel)
                open_scene(page, scene)
                page.screenshot(path=str(out_dir / filename), type="png")
            finally:
                if browser is not None:
                    browser.close()
            print(f"still: {filename} ({width}x{height} @ {scale}x)")


def render_hero(out_file: Path, fps: int = 15, channel: str = "auto") -> None:
    from playwright.sync_api import sync_playwright

    tmp = Path(tempfile.mkdtemp(prefix="cola-hero-"))
    try:
        with sync_playwright() as pw:
            browser = None
            try:
                browser, page = launch(pw, 880, 600, 2, channel)
                open_scene(page, "hero")
                duration = page.evaluate("window.HERO_DURATION")
                frames = int(round(duration * fps))
                for i in range(frames):
                    t = i / fps
                    page.evaluate("(t) => window.renderAt(t)", t)
                    page.screenshot(path=str(tmp / f"f{i:04d}.png"), type="png")
            finally:
                if browser is not None:
                    browser.close()
        print(f"hero: {frames} frames ({duration:.1f}s @ {fps} fps) rendered")
        out_file.parent.mkdir(parents=True, exist_ok=True)
        vf = (
            f"scale=880:-2:flags=lanczos,split[a][b];"
            f"[a]palettegen=max_colors=128:stats_mode=diff[p];"
            f"[b][p]paletteuse=dither=none:diff_mode=rectangle"
        )
        cmd = [
            "ffmpeg", "-y", "-hide_banner", "-loglevel", "error",
            "-framerate", str(fps), "-i", str(tmp / "f%04d.png"),
            "-filter_complex", vf,
            "-loop", "0", str(out_file),
        ]
        subprocess.run(cmd, check=True)
        print(f"hero: wrote {out_file}")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["stills", "hero", "all"])
    parser.add_argument("--out", type=Path, default=HERE)
    parser.add_argument("--fps", type=int, default=15)
    parser.add_argument(
        "--channel",
        choices=["auto", "chrome", "msedge"],
        default="auto",
        help="browser channel; auto tries Chrome then Edge",
    )
    args = parser.parse_args(argv)
    if args.mode in ("stills", "all"):
        render_stills(args.out, channel=args.channel)
    if args.mode in ("hero", "all"):
        render_hero(args.out / "turn-card.gif", fps=args.fps, channel=args.channel)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
