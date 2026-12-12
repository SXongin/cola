# README media

The README's first screen is its only chance: a chat bot has to be *seen* before
it is read. This directory holds the hero animation and the stills `README.md`
links to by relative path, plus the generator that draws them.

## What is here

| File | Where it is used | What it shows |
| --- | --- | --- |
| `turn-card.gif` | hero, 880 px wide | **One turn, two clients.** The message leaves Feishu (left); the same turn streams in the OpenCode TUI (right); the tool call turns into a permission card, the tap on 「允许」 lands in both panes, and the turn settles on `1 个文件 +3 −1`. 15 s, 15 fps, 805 KB. |
| `permission-card.png` | "Decisions are two taps", 360 px | `执行 Shell 命令` with the command and the 允许 / 总是允许 / 拒绝 buttons. |
| `question-card.png` | same bullet, 360 px | A question card: four options with one chosen, a custom-answer field, `自定义` / `无法回答`. |
| `turn-diff.png` | "See what changed", 440 px | The self-contained HTML diff of the same turn — one file, `+3 −1`. |
| `file-viewer.png` | same bullet, 290 px | The `/cat` card for `money.py`, with its pager and the `重新读取` / `所在目录` / `发为文件` buttons. |
| `sessions.png` | "As many sessions", 470 px | The `/switch` card: four sessions, the active one marked `当前`. |

## These are recreations, not screenshots

Every frame is an SVG rendered at 2× by `rsvg-convert` and encoded by `ffmpeg`
(palette pass, 160 colours); each still is one frame. The **text** comes from a
real turn against a throwaway project — a 12-line `money.py` whose `yuan()`
drops the trailing zero, the prompt that was actually sent, the tool names, the
`+3 −1` hunk, the `3 passed`. The **chrome** around it (Feishu's window, the
TUI's) is redrawn.

That trade buys things a recorder cannot: the card healing one row at a time, two
clients updating in lockstep, the approval step rendered at a readable size. It
costs pixel fidelity — so do not describe these as screenshots, and never add a
frame showing something the product does not do.

## Regenerating

`render.mjs` is the whole generator: Node only, no packages. It writes SVGs; the
rasterising and encoding are two commands.

```bash
# hero: 225 frames at 15 fps
node docs/images/render.mjs hero /tmp/frames
mkdir -p /tmp/png
for f in /tmp/frames/*.svg; do
  rsvg-convert -w 1760 -o "/tmp/png/$(basename "$f" .svg).png" "$f"
done
ffmpeg -framerate 15 -i /tmp/png/f%03d.png \
  -vf "scale=880:480:flags=lanczos,split[a][b];\
[a]palettegen=max_colors=160:stats_mode=diff[p];\
[b][p]paletteuse=dither=bayer:bayer_scale=2" \
  -loop 0 docs/images/turn-card.gif

# stills: one SVG each, same names as the PNGs they become
node docs/images/render.mjs stills /tmp/stills
for f in /tmp/stills/*.svg; do
  rsvg-convert -w 1520 -o "docs/images/$(basename "$f" .svg).png" "$f"
done
```

The font families the assets were made with are `Microsoft YaHei` and
`Consolas`; `render.mjs` names them, so any machine with a CJK and a monospace
font renders something slightly different but structurally identical.

## Rules

- **Text may be recreated; claims may not.** Every number, file name and command
  comes from a real turn. Nothing advertises a capability the code lacks.
- **No personal data and no absolute paths.** Use `money.py`, `demo · main`,
  `~/demo` — never `/root/...`, `C:\Users\...`, a real name or a token. This is
  why the file card says `文件: money.py`.
- **One frame, one idea.** Crop to the card or the window — wallpaper, taskbars
  and unrelated chats add noise, not context.
- **Budget:** one GIF and at most five stills, each referenced from the README
  (a file nobody links is dead weight). Prefer a still to a GIF unless motion
  carries information.
- **Size:** keep the GIF under 2 MB and each still under ~500 KB. The whole set
  is ~1.2 MB, far from needing Git LFS — that starts to pay off around 5 MB per
  file, and a Release asset is better for anything bigger.
- **GIF over video.** GitHub cannot embed video in a README; a GIF is the only
  format that plays inline. Keep the MP4 out of the repo — link a Release asset
  if a smoother copy is ever wanted.

## crates.io caveat

crates.io renders the README with relative image paths broken — it does not have
this directory. If the images should show there too, use absolute
`https://raw.githubusercontent.com/SXongin/cola/main/docs/images/...` URLs in the
image tags instead of relative paths.
