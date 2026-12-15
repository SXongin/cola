# README media

The README's first screen is its only chance: a chat bot has to be *seen* before
it is read. This directory holds the hero animation and the five stills
`README.md` links by relative path, plus the HTML/CSS scene that draws them.

## What is here

| File | Where it is used | What it shows |
| --- | --- | --- |
| `turn-card.gif` | hero, 880 px wide | **One session, two surfaces.** Left is the OpenCode TUI, right is Feishu. A prompt sent in Feishu appears there first and reaches the TUI next; the pending permission appears on both surfaces (the TUI's `⚠ Permission required` prompt alongside the Feishu card), and approving with `✅ 允许一次` on Feishu clears the TUI prompt and lets the shell test command run — either side can approve and the other resumes. The turn settles on `1 files · +3 −1`. Then a follow-up typed in the TUI shows in the terminal first, and Feishu updates after. 18 s, 15 fps, 880×600, 128-colour GIF over the whole sequence. |
| `permission-card.png` | "Decisions are two taps", 360 px | The 0.16.3 inline permission request: `⚡ 执行 Shell 命令`, the command `python -m unittest -v`, the note for `始终允许`, and the four full-width rows `✅ 允许一次` / `🔁 始终允许` / `🚫 拒绝` / `⚡ 开启自动授权`. |
| `question-card.png` | same bullet, 360 px | The multi-select question card from a throwaway turn: `5（整数分）` and `负数` selected, the custom answer `再加一个 1205（两位小数）` filled in (`15/500`), and `✍️ 自定义` / `✅ 确定该题` / `🚫 无法回答` below. |
| `file-viewer.png` | "See what changed", 360 px | `/cat guide.md` on 0.16.3: the 20.2 KB Markdown source preview with its `第 1/2 页 · 共 203 个` pager and the `📖 渲染预览` / `🔄 重新读取` / `📂 所在目录` / `发为文件` controls. |
| `turn-diff.png` | same bullet, 620 px | The real `查看完整变化` HTML artifact, cropped to the page itself (no browser chrome): `本轮期间的工作区变化`, `1 files · +3 −1`, `money.py`, the real `yuan()` hunk. |
| `sessions.png` | "As many sessions", 360 px | The `/topic` cover card for the demo session: `补零测试`, `cola-demo · master`, the session tail and directory, the thread reply hint and input. |
| `scene.html` | source | The HTML/CSS/JS scene for the hero timeline and the five stills. No dependencies. |
| `render.py` | source | Playwright + ffmpeg renderer for the files above. |

## These are recreations, not screenshots

The final assets are **HTML/CSS scene recreations**, not crops or composites of
screenshots and not the parked per-frame SVG route. Every string, number and
command comes from real captures against the throwaway `cola-demo` git project
on Windows:

- **Hero.** The main turn is the real `修 money.py 的 yuan() 补零，只改 money.py 并运行 python -m unittest -v，不要执行其他 shell 命令。` turn on cola 0.16.3: the edit to `money.py`, the three passing tests, `1 files · +3 −1`, the `cola-demo · master` footer, the `已允许本次执行` toast and `✅ 已允许一次` receipt, the real `Build · DeepSeek V4.1 Flash 1214 · 40.6s · 289.6 tok/s` line. The return direction is the real follow-up `用一句话总结你改了什么` typed in the OpenCode TUI, with the TUI's answer (`我将 money.py 中 yuan() 的返回逻辑改为先单独处理正负号，再用整数除法和取模格式化为两位小数，从而修复补零问题并保留负数格式。`, `1.3s · 248.6 tok/s`) and the matching card Feishu later showed.
- **Ordering.** A simultaneous desktop recording of the Feishu window and the Windows Terminal / PowerShell OpenCode TUI (`opencode -s …`, Windows OpenCode 2.4.3) was used as the timing ground truth. In the capture the Feishu message bubble appears immediately, before the TUI receives the prompt and starts streaming; in the other direction the TUI shows the prompt and streamed answer first, and Feishu's new completed card follows. The hero animates those two orders with a one-way beam and the captions `Feishu → Terminal` / `Terminal → Feishu`, never inventing an intermediate product screen. The raw capture stays out of the repo.
- **Permission card and the TUI prompt.** The card's copy and layout were captured from the real 0.16.3 inline permission request (`✅ 允许一次` / `🔁 始终允许` / `🚫 拒绝` / `⚡ 开启自动授权`); the hero uses the same block. The TUI pane also shows the real pending prompt observed in the same 0.16.3 / OpenCode 2.4.3 session (`⚠ Permission required`, `$ python -m unittest -v`, `Allow once` / `Always allow` / `Reject`, `ctrl+f fullscreen  ⏎ select  enter confirm`), and it clears when the Feishu `允许一次` click reaches it. Approving from either side resolves the other: in the capture a TUI `Allow once` click let the shell run while Feishu marked the block `已由其他客户端处理`. This supersedes the 2026-12-12 scope note's “TUI approval state unverified” restriction after the live capture.
- **Question card.** A real Feishu prompt asked the agent to use the `question` tool about boundary test cases in `cola-demo`; the options, descriptions and `已选` line are that real card's text, and `再加一个 1205（两位小数）` was typed into its real custom-answer field (15 characters, counter `15/500`).
- **File viewer.** A throwaway 203-line `guide.md` (20.2 KB) in `cola-demo` was opened with `/cat guide.md` on cola 0.16.3. Its length was chosen so the real card carries both the two-page pager (`第 1/2 页 · 共 203 个`) and the `📖 渲染预览` toggle; the visible source lines are that file's first lines.
- **Diff.** Clicking the real `🔍 查看完整变化` button in the captured 0.16.3 turn produced the HTML artifact; `turn-diff.png` redraws the exact `diff_html.rs` stylesheet and hunk content. The session/message identifiers are shortened and the directory is shown as `~/cola-demo`.
- **Sessions.** `sessions.png` is the `/topic` cover card of the same throwaway `补零测试` topic on cola 0.16.3 (`cola-demo · master`, thread reply hint), not a `/switch` list.

### Sanitising and disclosure

The real captures contain personal chat-list entries, names, avatars and a
Windows absolute project path. None of those are in the shipped assets: the
window chrome is redrawn, the bot is a neutral `cola` icon, no chat list or
avatar is shown, the project path is written `~/cola-demo`, and the session
identifier is reduced to its short tail. No tokens or credentials appear
anywhere. Window geometry and the Feishu/TUI chrome are approximations of the
real apps; the labels, counts, prompts, commands and answers are the real ones.
Do not describe these assets as screenshots.

## Regenerating

`scene.html` is the single source for the hero timeline and the stills; it takes
`?scene=hero|permission|question|file-viewer|sessions|turn-diff`. `render.py`
drives system Chrome through Python Playwright and encodes the GIF with ffmpeg
(a 128-colour palette computed over the whole sequence, so both the dark TUI and
the light Feishu pane keep their colour), then writes the stills at 2× CSS
resolution:

```bash
python docs/images/render.py stills   # five PNGs into docs/images/
python docs/images/render.py all      # stills + 18 s / 15 fps turn-card.gif
```

Requirements: Playwright (Python) with Chrome or Edge installed, and `ffmpeg` on
`PATH`. The renderer tries system Chrome first and falls back to Edge (or pass
`--channel chrome|msedge` to pin one); fonts fall back to the system CJK and
monospace faces.

## Rules

- **Text may be recreated; claims may not.** Every number, file name, command
  and status line comes from a real turn on the throwaway project. Nothing
  advertises a capability the code lacks, and the card states shown are ones
  actually observed on 0.16.3 / OpenCode 2.4.3. Both surfaces show the pending
  permission; approving on either side clears it on the other.
- **No personal data and no absolute paths.** Use `~/cola-demo`, `cola-demo ·
  master`, `补零测试` from the throwaway project — never a user directory, a real
  name, a personal avatar, a chat-list title or a token.
- **One frame, one idea.** Crop to the card or the window; desktop wallpaper,
  taskbars and unrelated chats add noise, not context.
- **Budget:** one GIF and five stills, each referenced from the README and the
  set kept tight. Prefer a still to a GIF unless motion carries information.
- **Size:** keep the GIF under 2 MB and each still under ~250 KB. The whole set
  is about 2.2 MB, far from needing Git LFS.
- **GIF over video.** GitHub cannot embed video in a README; a GIF is the only
  format that plays inline. Keep the raw capture out of the repo.

## crates.io caveat

crates.io renders the README with relative image paths broken — it does not have
this directory. If the images should show there too, use absolute
`https://raw.githubusercontent.com/SXongin/cola/main/docs/images/...` URLs in the
image tags instead of relative paths.
