# cola 用户使用手册

[English](user-guide.md) | **简体中文**

英文版是唯一事实来源；本译本与它的结构一致性由 `cargo xtask check-doc-drift` 守护。

这是日常运行 cola 的完整操作手册。安装与第一次对话请看 [README](../README.md)。

## 运行时文件

所有运行状态默认位于 `~/.cola/`：

| 文件 | 用途 | 可覆盖方式 |
| --- | --- | --- |
| `cola.toml` | 配置 | `./cola.toml`（当前工作目录）或 `cola --config <path>` |
| `cola.log` | 日志（追加写入，按日轮转） | `cola --log-file <path>` |
| `sessions.json` | 飞书话题 ↔ 会话映射 | `[bridge] session_file` |
| `chain_records.json` | 持久链记录：实时卡片、唤醒水位、任务结束、已送达位置 | 与 `session_file` 同目录 |
| `interactive_surfaces.json` | 重启后重新接管的权限/问答卡片与目录级 Location Form 表面（ADR-0038、ADR-0103） | 与 `session_file` 同目录 |
| `authored_turns.json` | cola 自己发起的轮次；让自行分配 id 的客户端也能区分自己的消息与外部消息（ADR-0092） | 与 `session_file` 同目录 |
| `pinned_chats.json` | 持久化的即时提醒置顶 | 与 `session_file` 同目录 |
| `platform_context.json` | 已注入平台上下文的 message id，重启后 Session Card 仍隐藏旧前缀 | 与 `session_file` 同目录 |
| `acp_sessions.json` | ACP 适配器按客户端保存的会话元数据，供重启/恢复使用（ADR-0147） | 与 `session_file` 同目录 |
| `terminal-runs/` | 实时/已结束 `/run` 卡片的终端运行记录 | 与 `session_file` 同目录 |
| `access.json` | 访问名单（机主；ADR-0035） | `[bridge] access_file` |
| `cola.lock` | 单实例锁（每台机器只能有一个 cola） | — |
| `restart-notify.json` | 重启通知记账 | — |
| `companion.log` | companion supervisor 日志（按日轮转） | — |
| `companion-bridge.log` | companion bridge 日志（按日轮转，与 supervisor 分开） | — |
| `companion-launcher.log` | 隐藏启动器失败日志（Windows `cola-companion.exe`） | — |
| `companion.json` | companion 传输模式（`shared` / `standalone`） | — |
| `companion.lock` | companion supervisor 单实例锁 | — |
| `companion-bridge.pid` | 供 stop/repair 回收的回环 bridge PID | — |
| `companion-cola.pid` | companion 等待 cola 取得单实例锁期间记录的 cola PID | — |

每个持久状态附属文件都带有格式 `version`（锁、日志与一次性重启记账除外）。以会话为键的记录还会标明所属的 **agent client**，因此两个客户端的会话可以共存于同一个文件。旧版本写出的文件按版本 0 读取，归入 `default` 客户端，并且只重写一次；来自**更新**版本的文件会被拒绝读取，而不是误读。因此，重命名 `[clients.<id>]` 的 id 属于**状态迁移**而非配置修改：必须把旧 id 下的记录重新键控，否则重命名后的客户端将看不到它们（ADR-0091）。

锁与配置正是自动启动启动器不需要每会话参数的原因：无论工作目录是什么，它都从 `~/.cola` 解析全部信息。

## 安装

从[最新的 GitHub Release](https://github.com/SXongin/cola/releases/latest) 下载对应平台的压缩包，把二进制放到 `PATH` 中一个**当前用户可写**的目录：

| 平台 | Release 资产 | 安装位置 |
| --- | --- | --- |
| Linux x86_64 | `cola-<version>-x86_64-unknown-linux-gnu.tar.gz` | `~/.local/bin` |
| macOS（Apple Silicon） | `cola-<version>-aarch64-apple-darwin.tar.gz` | `~/.local/bin` |
| Windows x86_64 | `cola-<version>-x86_64-pc-windows-msvc.zip` | `%LOCALAPPDATA%\Programs\cola` |

**校验下载（可选）。** 每个 Release 压缩包都带有 GitHub 构建来源证明（build-provenance attestation），可据此确认它由本仓库的 cola release 工作流构建：

    gh attestation verify cola-<version>-<target>.tar.gz --repo SXongin/cola

（`gh` 即 [GitHub CLI](https://cli.github.com)。）完整性另有 Release 的 `SHA256SUMS` 覆盖。

**为什么要放在用户可写目录？** cola 的自更新会就地替换自己的二进制（`/update`、`cola update`），这需要二进制所在目录可写。放在 root 拥有的位置（如 `/usr/local/bin`，或 `C:\Program Files`）cola 能正常运行，但**无法自更新**——每次发版都得手动替换。（cargo 安装不受影响：它们通过 cargo 更新。）

**macOS。** Release 构建只有 Apple Silicon（`aarch64`）：2020 年末以来售出的 Mac 全部是 ARM，且 macOS 26 Tahoe 是最后一个支持 Intel Mac 的 macOS 版本。`aarch64` 二进制无法在 Intel Mac 上运行（Rosetta 只把 x86 翻译成 ARM，不能反向）——Intel 用户可以从源码构建。下载的二进制未签名，解压后请清除 Gatekeeper 的隔离标记：

    xattr -d com.apple.quarantine ~/.local/bin/cola

**Windows。** 建议选择 `%LOCALAPPDATA%\Programs\cola` 而不是 `%USERPROFILE%\bin`：`AppData\Local` 用户可写且**不参与漫游**，不同于 `AppData\Roaming`（后者会把二进制通过域漫游配置文件同步）；而 `Programs\` 是每用户应用惯用的目录。把 `cola.exe` 与 `cola-companion.exe` 解压到同一个目录，把该目录加入用户 `PATH`（设置 → 系统 → 关于 → 高级系统设置 → 环境变量），然后重开终端。companion 入口是自动启动使用的无控制台启动器，请把它与 `cola.exe` 放在一起。

**crates.io。** 有 Rust 工具链时可以从 [crates.io](https://crates.io/crates/colark) 安装：`cargo binstall colark`（需要 [cargo-binstall](https://github.com/cargo-bins/cargo-binstall)）会下载对应平台的预编译 Release 二进制——无需编译；`cargo install colark` 则从源码构建。两种方式得到的二进制都叫 `cola`。源码构建需要 C 编译器与链接器——TLS 栈会构建 AWS-LC；在 Windows 上还需要 NASM（或设置 `AWS_LC_SYS_PREBUILT_NASM=1`）；不需要系统 OpenSSL。在精简的 Linux 镜像上，请安装 `ca-certificates`，以便飞书 WebSocket 握手能验证服务器。在没有预编译资产的平台上（Linux aarch64、Intel macOS），binstall 会回退为从源码编译；`cargo install colark` 直接走这条路。由 cargo 跟踪的二进制（binstall 安装也会写入 cargo 的安装记录）通过 cargo 更新，而不是 cola 的自更新——见[自更新](#自更新)。

**其他平台。** Linux aarch64 与 Intel macOS 没有预编译资产；通过 GitHub 渠道自更新时会报告 "no asset for this platform" 而不是失败（cargo 安装不受影响——它们通过 crates.io 更新）。从源码构建（前置条件与上面的 crates.io 安装相同）：`cargo build --release`；`cargo install --path .` 也会把二进制放进用户可写目录。

还要确保 `PATH` 中有 `opencode` 二进制——cola 会发现并启动它。OpenCode **1.18.x（V1）与 2.0.x（V2）都受支持**：cola 在每次附加/重连时探测所连接服务器的协议并记录结果（下面的 `generation` 设置是少见的覆盖手段）。自动启动启动器会在 `cola autostart enable` 时快照你的 `PATH`，所以请在启用自动启动**之前**把两者都装好。

## 飞书应用配置

cola 以企业自建应用的身份与飞书通信。首选方式是用 `cola setup` 完成应用绑定
（App Binding）；手动在控制台配置与 `/claim` 仍然保留为**高级 / 无头 / 回退**
路径。

### 让 coding agent 帮你配置

如果你本机已有 coding agent（OpenCode、Codex、Claude Code 等），可以把
[AI 配置指南](ai-setup.md) 发给它，让它按文档在这台机器上配置 cola。指南会
说明如何检查环境、选择 Agent Client、在你的确认下写入或修复 `cola.toml`、通过
`cola setup` 完成飞书绑定并验证就绪状态。飞书扫码和机主认领仍由你本人完成；
agent 不会泄露你的 app secret，也不会直接调用飞书 API。

### 使用 `cola setup` 自动配置

```bash
cola setup
```

在交互式终端中没有有效配置时，直接运行 `cola` 也会进入配置流程，并在成功后
继续正常启动。`cola setup` 会走飞书的 Device Flow：打开验证链接（TTY 下终端
放得下时也可扫码）并在飞书中确认应用。没有有效 `[feishu]` 配置时，交互式终端打开的落地页
同时提供“新建应用”和“选择你拥有所有者/管理员权限的已有应用”；非交互或脚本
运行则新建应用（`createOnly=true`），保持脚本行为确定。已有 `[feishu]` 应用时
只补齐权限清单中缺少的项（`clientID=<app_id>`），全部必需项都齐全则报告已就绪。
创建与更新请求都不会隐式追加可选权限。如果只缺可选权限，setup 默认仍报告已
就绪；传 `cola setup --include-optional` 会在创建或更新请求中一并申请缺失的
可选权限（也可以在开发者后台添加）。更新模式在展示链接前
会提醒：只有应用所有者（Owner）或应用管理员（Admin）可以扫码，开发者
（Developer）/ 运营（Operator）身份权限不足。落地页会预置 cola 所需的权限、
`im.message.receive_v1` 事件与 `card.action.trigger` 回调。

在交互式终端中已有配置时，setup 会先询问是否重新在飞书页面选择或新建应用并
覆盖当前配置；拒绝则保留现有应用并检查/更新它。需要跳过该询问（或在非交互
运行中强制页面选择）时传 `cola setup --choose-app`。该链接不携带 `createOnly`
与 `clientID`：本地没有有效凭证时也能直接绑定已有应用，已有配置时也可以切换
到其他应用。选择已有应用仍需要 Owner/Admin 扫码，且只补齐清单中缺失的项；
展示链接前会先给出同样的提醒。若所选应用就是当前已配置的应用、但飞书返回了
不同的 `app_secret`，setup 会像更新模式一样拒绝已轮换的密钥。切换到其他应用
会替换本地绑定；由于飞书 `open_id` 按应用区分，已认领的机主需要运行
`cola claim reset` 重新认领（setup 会在适用时提醒）。不带该参数时，已有配置
默认保持自动更新流程，除非在交互询问中确认覆盖。

只有扫码成功后才会写入凭证，写入 `~/.cola/cola.toml`（或你传入的
`--config <path>`），权限 0600。写入只更新 `[feishu]` 下的 `app_id` /
`app_secret` 键，保留其他表、注释与排版；配置文件格式错误时原样拒绝不改写，
并指向 `cola config validate`。交互式终端只有在完整链接与二维码都能放进检测
到的终端尺寸时才绘制二维码；否则只打印链接并提示终端尺寸不足，避免二维码折行
或滚出屏幕。非 TTY 运行只打印链接、不画二维码，并在设备码有效期内轮询
（Ctrl-C 可取消）；非 TTY 下直接运行没有有效配置的 `cola` 会快速失败并提示
运行 `cola setup`，绝不等待扫码。

绑定完成后，或应用已经就绪时，`cola setup` 还会在飞书结果之外运行只读的本地
Agent 客户端预检。它会列出所有已配置客户端的 kind 与端点并标记当前活动客户端，
把**飞书应用就绪**与**本地 Agent 就绪**作为两个独立结论报告，不启动服务器/守护进程，也不
消耗模型 token。当客户端的 `start_server` 策略与所需二进制允许启动时，缺失服务
只是提示；attach-only（`start_server = "never"`）下缺失服务、缺少必需二进制或
连接失败都判定为未就绪。本地失败绝不回滚已写入的飞书凭证：`cola setup` 以
非零码退出，直接运行的 `cola` 首次启动会在打印报告后停止，不进入正常启动。如果
配置没有声明 `[opencode]` 或 `[clients.*]`，setup 会写入最小脚手架——`opencode`
与 `codex` 都在或都不在 `PATH` 上时写入 `[opencode]`，仅找到 `codex` 时写入
`[clients.codex]`（`kind = "codex"`）及 `[bridge] default_client = "codex"`——
同时保留文件其余内容且无需额外确认；损坏的客户端配置只报告错误并指向
`cola config validate` 与 [AI 配置指南](ai-setup.md)，绝不静默修复。传 `--json`
会以结构化 JSON 输出绑定与本地预检结论（进度写到 stderr）。

交互式终端下，未认领的实例会展示扫码用户的飞书身份，并询问是否将该用户设为
机主（Host）。确认才会写入机主；拒绝则保持未认领并打印 `/claim` 指引。非 TTY
配置永不自动认领，已认领的实例保持原机主不变。绑定完成后，企业管理员待审批会
以「待审批」呈现而不是失败；`cola doctor` 会读回应用的权限、租户授权、事件
订阅、回调与发布/审批状态，把缺失的必需项指向 `cola setup`，把缺失的可选权限
指向 `cola setup --include-optional` 或开发者后台，而可选权限未获租户授权时
指向开发者后台。

### 手动控制台配置（高级 / 无头 / 回退）

无法运行 Device Flow 时（例如无头主机，或你不是已有应用的 Owner/Admin），或
更愿意手动配置应用时，请使用[开发者后台](https://open.feishu.cn/app)。[README
快速开始](../README.md#try-it) 有一份精简路径——本节是完整说明。随后按[配置](#配置)
写入 `[feishu]` 凭证，并按[认领（默认私有）](#认领默认私有)用 `/claim <code>`
认领机器人。

#### 1. 开启机器人能力

应用必须具备**机器人**能力（应用能力 → 机器人）。没有它，应用无法被加入聊天、无法接收消息、也无法以机器人身份发送——同时它也是消息与资源类 API 的硬性前置条件。

#### 2. 申请权限

| 权限 | 飞书权限名称 | cola 用它做什么 | 缺失后果 |
| --- | --- | --- | --- |
| `im:message` | 获取与发送单聊、群组消息 | 发送/回复消息并更新卡片；按 id 读取消息（引用上下文）；下载消息图片 | cola 无法回复或更新卡片——完全不可用 |
| `im:message:send_as_bot` | 以应用的身份发消息 | 以机器人身份发送和回复消息 | 卡片发送失败 |
| `im:message.p2p_msg:readonly` | 读取用户发给机器人的单聊消息 | 接收私聊消息 | 私聊消息永远到不了 cola |
| `im:message.group_at_msg:readonly` | 接收群聊中@机器人消息事件 | 接收 @ 机器人的群聊消息 | 群聊消息永远到不了 cola |
| `im:chat:readonly` | 获取群组信息 | 聊天显示名（`/attach` 拒绝卡片、`/switch` 卡片） | 只能显示原始 chat id 而不是名称 |
| `contact:contact.base:readonly` | 获取通讯录基本信息 | 授权通讯录 API 调用 | 无法获取用户名称 |
| `contact:user.base:readonly` | 获取用户基本信息 | 返回用户的 `name` 字段 | 完成通知失去 @名字 |
| `application:application:self_manage` | 管理应用自身资源 | 让 `cola doctor` 读回应用的权限、租户授权、事件订阅、回调与发布/审批状态 | doctor 无法自检应用状态，会提示运行 `cola setup` 补全权限 |
| `im:datasync.feed_card.time_sensitive:write` | 设置即时提醒 (`time_sensitive`) — 可选 | 即时提醒：在权限/提问等待期间置顶聊天或话题（`[bridge] instant_reminder`，默认关闭） | 跳过置顶（只记一行日志）；其他一切照常 |

说明：

- `im:datasync.feed_card.time_sensitive:write` 是唯一**可选**权限：
  它为会话级的即时提醒提供支持，这是一个可选功能
  （`[bridge] instant_reminder = true`，默认关闭）。在同一 `instant_reminder`
  开关下，等待中卡片的消息置顶不需要额外权限——`im:message` 已覆盖。只有你
  需要会话置顶时才授予它；没有它 cola 会记录失败调用并继续运行。除非显式传入
  `cola setup --include-optional`，Device Flow 不会申请它；也可在开发者后台添加
  并授权。
- `im:chat`（获取与更新群组信息）是 `im:chat:readonly` 的超集——cola 只
  读取群组信息，所以只读权限就是最小权限。
- 通讯录 API 需要两个权限：一个用于授权调用
  （`contact:contact.base:readonly`），一个用于返回 `name` 字段
  （`contact:user.base:readonly`）。
- 按 id 读取消息与下载消息图片仅凭 `im:message` 就能完成——
  媒体不需要额外权限。

#### 3. 订阅事件

- **事件与回调 → 回调配置**：选择**使用长连接接收事件**（长连接模式）。
  cola 启动时会作为 WebSocket 客户端连接，所以**请先运行 cola 再保存该设置**——
  只有在有长连接客户端连接时，飞书才接受该模式。
- 订阅 `im.message.receive_v1` 事件（接收消息）。卡片按钮回调
  （`card.action.trigger`）会经同一条连接自动到达——无需配置 webhook URL。
- 长连接模式仅适用于企业自建应用（不适用于应用商店应用），且每个应用
  最多允许 50 条连接——cola 占用一条。

#### 4. 发布

权限授予与事件订阅只有在**发布新版本**（版本管理与发布）之后才会生效。企业自建应用可以自行发布，无需应用商店审核。你不需要在每次 cola 更新时重新发布——只有改动应用的权限或事件时才需要。

## 配置

查找顺序：`cola --config <path>`（原样使用）→ `./cola.toml` → `~/.cola/cola.toml`。
只有 `[feishu]` 是必填的。想让本机 coding agent 写入或修复此配置，可以把
[AI 配置指南](ai-setup.md) 交给它。

### `[feishu]` —— 必填

```toml
[feishu]
app_id = "cli_xxxxxxxxxxxx"
app_secret = "your-app-secret"
```

### `[opencode]` —— 全部可选

```toml
[opencode]
url = "http://localhost:4096"    # preferred/fallback port (default 4096)
start_server = "auto"            # auto (default) | never | eager
# generation = "auto"            # auto (default) | v1 | v2
# model = "opencode/deepseek-v4-flash"
```

- **`url`** —— 只是一个*首选*端口。cola 会自动连接到**共享存储**上已在运行的
  `opencode serve`（用户名与密码直接读自运行中的服务器本身——它的环境变量，
  或 V2 Shared Service 的注册文件——所以无需配置），因此 `url` 只是同类多个服务器
  之间的优先级选择——也是 cola 启动自己的服务器时的回退端口。在 cola 可连接的
  服务器中，优先级是 **Shared Service > Coexistent Server > Owned Server**：
  V2 的 `serve --service` 最优先，其次是其他工具启动的服务器，最后才是
  cola 自己的。
- **`start_server`** —— cola 何时可以启动自己的 `opencode serve`：
  - `auto`（默认）—— 启动时只附加；仅当消息需要服务器而当时没有任何服务器
    在运行时，才启动自己的服务器。
  - `never` —— 只附加；没有服务器时 cola 回复 OpenCode 不可用。
  - `eager` —— 旧行为：启动时没有服务器就启动自己的服务器。
- **`generation`** —— cola 使用哪一代 OpenCode 协议：`auto`（默认）或强制的
  `v1`/`v2`。在 `auto` 下，cola 在每次附加/重连时探测所连接的服务器并记录
  证据（要查找的日志行见 [FAQ](#faq--故障排查)）。OpenCode 1.18.x（V1）与
  2.0.x（V2）都受支持；强制指定某一代只用于探测无法归类的代理或特殊构建，
  而与之矛盾的探测仍会带证据记录一条警告。在 `auto` 下，无法归类的服务器
  会让 cola 保持无服务器状态，而不是去猜测。
- **`model`** —— 新会话的默认模型（`provider/model`）。不设置（多数环境下
  推荐）→ cola 不固定任何模型，由 OpenCode 服务器使用**它自己的**默认模型。
  若设置，该模型必须在 cola 连接的服务器上存在（通常是 `opencode/...`）。
  会话级覆盖用 `/model` 设置。

### `[clients.<id>]` —— 可选，用于第二个 Agent Client

```toml
# `[opencode]` 已经是隐式 Agent Client `default`——不要改名。
[clients.ada]
kind = "codex"                   # 必填：opencode | codex | acp
# sandbox = "danger-full-access" # 可选的新线程默认值：read-only | workspace-write | danger-full-access
# approval_policy = "on-request" # 可选的新线程默认值：untrusted | on-request | never
# reasoning_summary = "auto"     # 可选的新线程默认值：auto | concise | detailed | none
# computer_use = false           # 可选，仅 Windows 的能力开关（默认关闭）

[bridge]
default_client = "ada"           # 哪个 Agent Client 处于活动状态（默认 "default"）
```

- **`kind`** —— 必填，用于选择适配器。`opencode` 是 OpenCode 适配器；
  `codex`（`app-server` 适配器，ADR-0090）能解析成功、能在 `$CODEX_HOME`
  下发现守护进程并探测其接口；`acp`（ADR-0147）通过 stdio 启动一条显式的
  ACP v1 agent 命令。三种 kind 都能启动：活动的 Agent Client 就是 cola 所
  服务的那个，而 Codex 客户端需要其 app-server 守护进程可连接（或按
  `start_server` 可启动）。agent 主动发起的提问只有在 daemon 侧的
  `~/.codex/config.toml` 中启用 `[features] default_mode_request_user_input =
  true` 时才会到达 Feishu；修改后需重启 daemon 与 TUI。未启用时模型只会在
  文本中提问。MCP elicitation 请求（`mcpServer/elicitation/request`）不受该
  特性影响。
- **选项与 `kind` 写在同一个表里。** `opencode` 的 Agent Client 接受 `url`、
  `start_server`、`generation` 与 `model`，和 `[opencode]` 完全一样；
  `codex` 的 Agent Client 接受 `start_server`（`auto`/`never`/`eager`）：
  `never` 只附加，其余取值允许通过 `codex app-server daemon start` 启动共享
  守护进程——cola 从不拥有、也从不回收它。它还接受作为新线程默认值的
  `sandbox`、`approval_policy` 与 `reasoning_summary`（下面逐项说明）；
  `acp` 的 Agent Client 接受 `command`、`args` 与 `env`（见下一节）。
  具名的 Agent Client 不会继承 `[opencode]` 的取值。
- **`sandbox` / `approval_policy`（仅 codex，新线程默认值）** —— cola 创建的
  Codex 线程运行在什么策略下。cola 只在 `thread/start` 上发送这一对，因此它
  创建的线程可以在这个仓库里开发：`sandbox = "danger-full-access"` 去掉沙箱
  及其网络限制，这正是 `git commit`、`gh` 以及修改 `.codex/` 能工作的原因
  （桌面端的“完全放行”就是这个模式）。另外两个模式是 `workspace-write` 与
  `read-only`；`workspace-write` 会保留 Codex 的受保护路径（`.git`、`.agents`、
  `.codex`、`.aws`）只读，且其命令网络受限，所以它并不能让 `git commit` 或
  `gh` 变得可用。`approval_policy` 取 `untrusted`、`on-request` 或 `never`。
  代价是真实的：`danger-full-access` 没有可逃逸的沙箱，所以即使
  `approval_policy` 是 `on-request`，**该会话也不再收到权限卡片**——它运行的
  一切拥有守护进程用户的权限（以 root 运行 cola 时，线程就能写 root 能写的
  任何位置）。`approval_policy = "never"` 同样会抑制卡片，与沙箱无关；带沙箱
  的客户端仍保留写入与网络限制。未设置的键不发送任何字段，由守护进程自己的
  默认值生效；`cola config show` 会打印文件里写了什么。这些只是**新线程默认
  值**：接管或重新附加已有线程时，cola 从不发送它们，也不发送任何线程级
  `config` 覆盖，因此你的 TUI/Desktop 创建的线程会保留它创建时的设置。
- **`apply_on_adopt` 已退役。** 仍在 `[clients.<id>]` 里写 `apply_on_adopt`
  （即使值为 `false`）的配置会被解析拒绝，并给出带键名的配置错误，说明
  `sandbox`、`approval_policy` 与 `reasoning_summary` 只是新线程默认值：
  只在 cola 创建的线程上由 `thread/start` 发送，绝不会在接管或重新附加时作为
  `thread/resume` 的线程级覆盖发送。要显式修改活动 Codex 线程的审批策略与
  沙盒，请用 `/mode`（见下文）。
- **provider 是配置事实。** Codex 一个 daemon 进程只运行一个 provider：就是该
  daemon 的 `$CODEX_HOME/config.toml`（默认 `~/.codex/config.toml`）顶层
  `model_provider`（未设置时为 `openai`）。更换它是改这个文件、再重启 daemon
  ——绝不是卡片点选，也绝不是 `/model` 或创建参数。`/new` 只把 `model` 交给
  `thread/start`；`/fork` 是后续版本才提供的独立功能（`threadId` + 所选
  `model`，不带 provider），现在不是可用命令。两者都不会更换渠道，活动线程的
  provider 也不会改变。`/model` 的引用以 `<provider>/<model>` 命名当前渠道，
  只有渠道未知时才退回中性的 `codex/<id>`。cola 从不写这个文件：它带有你的
  provider 凭据，并与 daemon 共享。
- **`reasoning_summary`（仅 codex，默认 `auto`）** —— 模型的思考过程有多大程度
  被总结成文字。cola 把它作为 `thread/start` 的
  `config.model_reasoning_summary` 发送，卡片会把结果渲染成可折叠的 💭 推理
  过程面板；取值有 `auto`、`concise`、`detailed` 与 `none`。Codex 在固定版本
  上的默认值是 `none`，这会让每个 reasoning item 都是空的，卡片上完全看不到
  思考——cola 的默认值因此改为 `auto`。`none` 恢复静默（也省掉总结产生的
  token）。和沙箱那一对一样，它是**新线程默认值**：只在 cola 创建线程时通过
  `thread/start` 发送，被接管或重新附加的线程保留自己的设置。只有文件里显式
  写了它，`cola config show` 才会打印。
- **`computer_use`（仅 codex，默认 `false`）** —— 可选的 Windows Computer Use
  能力开关。启用后，cola 会确定性地解析已安装的 ChatGPT Desktop runtime
  （优先 WindowsApps 安装包布局 `app/resources/cua_node` +
  `app/resources/codex.exe` + 内置 `unified-computer-use` 插件元数据；否则回退
  到匹配的 Desktop 启动缓存 `runtime + .mcp.json`），并只为新建的 cola 线程
  规划一份脱敏的 `mcp_servers.cua_repl` 覆盖：command
  `<runtime>/bin/node_repl.exe`。当 runtime 同时带有已验证的 Desktop helper
  （`<runtime>/bin/node_modules/@oai/sky/bin/windows/codex-computer-use.exe`，
  `@oai/sky` 版本 `0.8.8`）时，args 为 `["--require-browser-access"]`，由 cola
  通过 `\\.\pipe\cola-cua-helper-<hash>` 托管该 helper（`SKY_CUA_NATIVE_PIPE=1`、
  `SKY_CUA_NATIVE_PIPE_DIRECTORY=<pipe>`），保持 node_repl 默认沙箱开启并转发
  请求与审批回调；如果 helper 布局缺失或包版本不是探针验证过的版本，则回退到
  `["--require-browser-access", "--disable-sandbox"]`，且只作用于 `cua_repl`。
  覆盖还携带活动 `CODEX_HOME` 与解析出的 bundle 作为 `CODEX_CLI_PATH`，以及
  校验过的最小环境变量（`NODE_REPL_NODE_PATH`、
  `NODE_REPL_NODE_MODULE_DIRS`、`NODE_REPL_TRUSTED_CODE_PATHS`、
  `NODE_REPL_TRUSTED_SERVICES`、`NODE_REPL_JS_BANNER`、
  `CUA_REPL_ENABLED_SURFACES=computer`、`NODE_REPL_UNTRUSTED_ENV_ALLOWLIST`、
  `NODE_REPL_LAZY_TRUSTED_WORKER=0`）。cola 绝不复制 Desktop 的启动前环境、
  管道或线程级覆盖（`BROWSER_USE_ACCESS_*`、`artifact_session`、`features.*`、
  `node_repl`、`codex_app`）；匹配缓存里的模型可见说明字段可用时会使用，
  否则标记为仅安装包的最小回退。`cola doctor` 会报告 `helper-host` 或
  `legacy-disable-sandbox` 传输模式。当前范围仅 Windows，不包含内置浏览器与
  `artifact_session`；其他平台或 runtime 缺失/失效时该选项不会阻塞聊天，
  诊断会点名检查过的路径。只有文件里显式写了它，`cola config show` 才会打印。
  在全新的 `CODEX_HOME` 上，helper 可能向 `$CODEX_HOME/config.toml` 写入标准的
  `notify = [<runtime>, "turn-ended"]` 条目。
- **给其他客户端一个全放行默认值是 Codex 自己的配置，不是 cola 的事。** 如果
  你自己的 TUI/VSCode 线程也应默认全放行，请在守护进程所用 `$CODEX_HOME` 的
  `~/.codex/config.toml` 中设置 `default_permissions = ":danger-full-access"`，
  或者每次运行加 `-s danger-full-access`；然后重启守护进程并新建线程——已有
  线程会重新应用它们创建时的设置。cola 从不写这个文件：它带有你的 provider
  token，并与守护进程共享。两点后果值得注意。该键只影响共享同一个
  `$CODEX_HOME` 的客户端；而在 Codex 的 profile 下（`:workspace`），
  `[sandbox_workspace_write] network_access = true` 会被忽略——profile 的受限
  网络优先，这正是那里 `gh` 连不上 `api.github.com` 的原因。只需要偶尔全放行
  时，优先用每次运行的 `-s`。
- **只接受该 kind 自己的键。** 其他任何键——例如拼错的 `model_typo`，或嵌套的
  `[clients.ada.opencode]` 表——都是配置错误，并会指出
  `clients.<id>.<key>`；写在该 kind 会忽略的键上（例如 `kind = "codex"` 配
  `model`）同样是配置错误。绝不会被静默忽略。
- **`default_client`** —— 活动 Agent Client 的 id。不设置时是 `default`
  （即 `[opencode]`）。每个 cola 进程只有一个活动的 Agent Client（ADR-0090）；
  切换 Agent Client 就是改这个键并重启。
- **`[opencode]` 永远有效。** cola 把它当作隐式的 `clients.default` /
  `kind = "opencode"` 读取，并且从不改写你的文件——不会生成任何
  `[clients.*]` 表，也不会重命名任何键。显式的 `[clients.default]` 会作为
  该隐式 Agent Client 的重复被拒绝：请给表换一个 id，或把它的选项移进
  `[opencode]`。
- **Agent Client id 是持久状态。** cola 会把活动 id 记录在每个会话旁，因此
  重命名 id 是一次状态迁移，而不是一次配置修改。

### 连接 ACP Agent

任何 ACP v1 ACP Agent 二进制都可以通过显式启动配置成为 Agent Client
（ADR-0147）。没有内置预设、PATH 查找、安装管理或凭据存储：请自行安装并登录
ACP Agent，然后让 cola 指向它的命令。

```toml
[clients.acp]
kind = "acp"
command = "/path/to/acp-agent"     # 必填，非空
args = ["--stdio"]                 # 可选字符串数组
env = { OPENCODE_API_KEY = "..." } # 可选字符串到字符串映射

[bridge]
default_client = "acp"
```

- **`command`、`args`、`env`（仅 acp）** —— `command` 必填，必须指向一个可执行
  文件；`args` 与 `env` 默认为空。`env` 叠加在 cola 自己的环境变量上。`acp`
  Agent Client 不接受其他任何键，也绝不会继承 `[opencode]`。原生 `opencode`
  与 `codex` kind 仍是 peer-attachment 路径（ADR-0090）；ACP Agent 是独立的
  可生成进程，不承诺 peer。
- **单个共享 ACP Agent 进程。** cola 在首次使用时才生成配置的命令，并在该
  Agent Client 的所有会话之间共享这一个 ACP Agent 进程；每次 `session/new`
  都把会话的绝对项目目录作为 `cwd` 传入。进程退出后，下一次操作会重新生成它。
  `/restart-runtime` 会停止并重新生成该进程。
- **会话与恢复。** 当 ACP Agent 声明 `session/list` 时，`/switch` 会列出 ACP
  会话；声明 `session/set_title` 时，`/name` 调用它；声明 `session/close` 时，
  空闲释放会调用它。已映射的会话在 cola 重启或 ACP Agent 重新生成后，若声明了
  `session/resume` 则用它恢复，否则在声明 `session/load` 时用它恢复，两者都
  未声明时 cola 会报告会话已丢失并提示用 `/new` 新建。`fork`、后台运行读取、
  会话/回合 diff 读取与 MCP 状态拉取保持缺席。
- **回合与宿主回调。** 文本、思考、工具调用（包括 diff、终端与会话引用）、
  plan、压缩、用量与费用、子 agent、来自 ACP Agent 且带其自有选项标签/kind 的
  权限请求、会话配置项（`/model`、`/agent`、`/settings`）、form/URL
  elicitation 与 agent 方法认证都渲染在现有卡片与命令上。宿主 `fs/*` 与
  `terminal/*` 回调在会话根集合内直接执行；根集合之外的路径或终端 `cwd`，以及
  写入执行控制文件，会弹权限确认卡片。提示附件遵循 ACP Agent 的
  `promptCapabilities`（文本与资源链接始终支持；图片或嵌入上下文只在声明时
  发送；音频从不发送）。ACP Agent 斜杠命令作为普通提示文本发送，
  `session.notices` 不会被声明。

### 连接 Codex 客户端

Codex Agent Client 需要固定版本的 Codex CLI、已登录的 `$CODEX_HOME`，以及
下面的客户端表。没有 endpoint、端口或 socket 键需要配置：cola 自己解析
二进制，并通过 `codex app-server proxy` 到达 app-server daemon。

```toml
[clients.ada]
kind = "codex"
# start_server = "auto"           # auto（默认）| never | eager

[bridge]
default_client = "ada"
```

1. **安装 Codex CLI，或使用 ChatGPT Desktop。** cola 针对 `codex-cli 0.166.0` 编写；更旧的二进制会
   被拒绝，错误里带着固定版本；更新的二进制会用自己生成的 schema 探测。
   检测到的安装画像为 `desktop-only`（只有 ChatGPT Desktop，使用其内置
   runtime）、`cli-only`（`PATH` 上有独立 `codex`）、`both`、`none`，或在
   Desktop 检测查询失败时为 `unknown`；`cola companion status` / `doctor`
   会报告画像与选中的 CLI。选择是确定的：
   先 app-server daemon 报告的 `managedCodexPath`，再
   `$CODEX_HOME/packages/app-server-daemon/current/bin/codex` 托管包，再配置的
   CLI / `PATH` 上的 `codex`，最后是 ChatGPT Desktop 内置 runtime（Windows
   Appx 包里的 `app/resources/codex.exe`；macOS 依次尝试当前的
   `Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex`、
   `Contents/Resources/codex-cli/bin/codex`，以及旧版
   `Contents/Resources/codex`）。管理命令（`daemon start`/`version`）先用
   配置的/`PATH` CLI，再用 Desktop 内置 runtime，最后回退到托管包。双装时
   保留已选中的托管/独立 CLI，
   status/doctor 会列出 Desktop bundle 版本与不一致，不会静默切换二进制。
   都不可执行时，错误会列出每一步以及 Desktop 内置 runtime 的确切缺失/不可
   运行状态。没有 app-server daemon 运行时，`start_server = "auto"` 会通过
   选中的 CLI（Desktop-only 的 Windows 机器即内置 runtime）启动它。
2. **用 Codex 自己登录。** 运行一次 `codex login`；凭据保存在 `$CODEX_HOME`
   并与 app-server daemon 共享。cola 从不写这个文件。`CODEX_HOME` 默认
   `~/.codex`；要共享另一个存储时把它设为绝对路径。
3. **选择谁可以启动 app-server daemon。** `start_server = "auto"`（默认）
   允许 cola 在没有 app-server daemon 应答时运行
   `codex app-server daemon start`；`never` 只附加。cola 从不拥有、发送
   信号或回收 app-server daemon。TUI 已在运行时，只有当该 TUI 也连接到
   同一个 app-server daemon 时，cola 才会共享它的会话——同一个
   `$CODEX_HOME`，既没有 `--no-daemon`，也没有退回内嵌服务器。内嵌
   服务器或另一个 `$CODEX_HOME` 上的 TUI 不共享任何东西。
4. **验证。** `cola config show` 打印文件里序列化的 Agent Client 设置，
   包括会被解析拒绝的设置；它不做校验。`cola doctor` 才是检查：它报告
   app-server daemon 是否应答，以及它能否证明你自己的 TUI 已连接。在
   Windows 上这个证明只到进程身份与 `--remote` argv，所以 Agent Client 可能
   是 `unverified`，而传输本身正常——见下面的平台说明。

控制 socket 在所有平台上都是
`$CODEX_HOME/app-server-control/app-server-control.sock`。Windows 上它必须
满足 108 字节的 `sun_path` 限制；三条前置条件列在下面。

### Windows 上的 Computer Use

`computer_use = true` 让 Codex Agent Client 在 Windows 上启用原生 Computer Use，
且只作用于 **cola 创建的线程**。cola 会持久记录每个映射线程的 Thread Origin；
只有 `ColaCreated` 线程会在 `thread/start` 收到脱敏的 `mcp_servers.cua_repl`
覆盖，并与 `model_reasoning_summary` 合并进同一个 `config` 对象。被接管或重新
附加的线程绝不会在 `thread/resume` 收到能力配置或线程级覆盖，Desktop 拥有的
线程会保留其已加载配置。新进程中的冷恢复（cold resume）会丢失已加载的线程级
配置，因为 rollout 不持久化它；此时 cola 会在 `/card` 如实报告缺少 `cua_repl`，
而不是悄悄重新注入（需要重新提供时请新建 cola 线程）。不带 `config` 的
`thread/resume` 会保留已加载配置；带 `config` 的 resume 会替换上一层覆盖，而
不是合并。

- **审批持久化。** 应用使用审批沿用现有的 `mcp_tool_call` 权限卡片
  （ADR-0121）。cola 会回显请求提供的 `_meta.persist` 值，两者都提供时优先选择
  `"session"`：服务器把线程级 computer-use 状态保存在
  `$CODEX_HOME/computer-use/sessions/<threadId>.toml`，因此同一线程内再次访问
  同一应用不会重复弹窗。只提供 `"always"` 时，接受会写入全局允许列表
  `$CODEX_HOME/computer-use/config.toml`。持久化依赖真实回合在 MCP 调用上携带
  `x-codex-turn-metadata`；直接调用 `mcpServer/tool/call` 的探针不能证明这一点。
  `/autoaccept` 保持 ADR-0121 的 `Ordinary` 范围：它会应答普通权限（包括
  `mcp_tool_call`），但绝不会自动批准 `Explicit` 请求（例如浏览器授权）。关闭
  `computer_use` 或接管线程都不会改动这些由服务器拥有的状态文件。
- **helper-host 传输、回退与 `notify` 副作用。** 存在已验证的 Desktop helper 时，
  cola 提供每用户命名的管道（`\\.\pipe\cola-cua-helper-<hash>`），用
  `--parent-pid`、`CODEX_CLI_PATH` 与 `SKY_ENABLE_AUDIO=1` 启动 helper，并转发
  请求与审批回调（`requestComputerUseApproval`），因此 `cua_repl` 无需
  `--disable-sandbox`。`cola doctor` 会指出当前 `helper-host` 模式或
  `legacy-disable-sandbox` 回退。如果 helper 可执行文件缺失，或其 `@oai/sky`
  包版本不是已验证的 `0.8.8`，cola 回退到只作用于 `cua_repl` 的
  `--disable-sandbox`；它不会关闭线程的 `sandbox` 或 `approval_policy`。
  协议已针对 ChatGPT Desktop `26.1218.5643.0`（`@oai/sky` `0.8.8`）验证；未来的
  Desktop helper 版本在重新探针前都会回退。首版宿主尚未复刻 Desktop 针对物理
  Escape 键的回合中断标记（helper 以 130 退出时仍会让待处理请求失败）。在全新的
  `CODEX_HOME` 上，helper 可能向 `$CODEX_HOME/config.toml` 添加标准的
  `notify = [<runtime>, "turn-ended"]` 条目；cola 记录并允许该副作用，绝不内置
  或下载 runtime。内置浏览器与 `artifact_session` 仍不在范围内，它们的行绝不会
  从 provisioning plan 推断。
- **真实 Windows 验收清单（#1466）。** 在已安装 ChatGPT Desktop 的 Windows
  主机上：启用 `computer_use = true`，新建一个 cola 线程，并确认 `cola doctor`
  给出解析到的 runtime/bundle 路径以及 `desktop-cache-rich` 或
  `package-only-minimal`；在 `mcp_tool_call` 卡片上批准记事本（Notepad）一次；
  在 ChatGPT Desktop 未运行时验证原生应用操作可用；在同一线程再次访问同一
  应用，确认不会重复弹窗（会话状态文件存在）；不修改配置地重启 cola / 重新附加，
  确认已加载配置仍然生效；再打开一个被接管或冷恢复的线程，确认 `/card` 如实
  报告该能力缺失，且不声称浏览器/artifacts 可用或审批待处理。

### Linux、macOS 与 Windows 上的 Codex

`kind = "codex"` 客户端连接到 Codex 的 app-server daemon。app-server daemon
的控制套接字在所有平台上都是 AF_UNIX 套接字；cola 通过
`codex app-server proxy` 到达它，因此 cola 的路径上不需要 WebSocket 或 TCP
监听器，`ws://` 也不是面向用户的 app-server daemon 端点。不同之处在于
`cola doctor` 能要求什么证据，才会认定你自己的 Agent Client 确实已连接。

| 平台 | cola 连接 | `cola doctor` 证明*你的*客户端已连接 | 验证 |
| --- | --- | --- | --- |
| Linux | ✅ 由非强制 live 套件覆盖 | `/proc/<pid>/fd` 加 `ss -x -e` 的 peer 配对 | 非强制的 live 套件，托管 daemon |
| macOS | ✅ 由非强制 live 套件覆盖 | `lsof` 的 peer 地址配对 | 非强制的 live 套件，托管 daemon |
| Windows | ✅ 传输层与独立 app-server 由非强制 live 套件覆盖 | 只有进程身份与 `--remote` argv，因此**未经硬证明**（not hard-proven） | 非强制的 live 套件，独立 app-server |

这些是 live 套件覆盖的受支持状态，不是已经观察到的必需检查：Codex live
套件目前是非强制的（advisory），纯文档改动会跳过它们的步骤，所以一个绿色的
非强制检查可能只是被跳过的任务，而不是一次绿色运行。提升为必需检查由 spec
#948 下的 #953 跟踪。

**Linux。** Linux 没有官方支持的 ChatGPT Desktop，也没有 Desktop 传输层。共享
拓扑是每个 `$CODEX_HOME` 一个托管的 app-server daemon，客户端通过其 AF_UNIX
控制套接字直接连接——没有回环 TCP bridge，也没有 Desktop 环境变量。在 Codex
CLI `0.179.0`（并抽测了 `0.166.0`）上，不带参数的 `codex` TUI 会附加到已在运行
的 daemon；没有 daemon 运行时，它会自动启动托管 daemon 并附加。`codex --remote
unix://` 与 `codex --remote unix://PATH` 都会显式附加到该控制套接字。
`--no-daemon`（或没有 daemon 时的 `--disable daemon_auto_start`）会保留进程内
嵌服务器，不与其他客户端共享；`cola doctor` 会借助 `/proc/<pid>/fd` 与
`ss -x -e` peer 证据把它报告为失败并给出附加修复建议。Linux CLI/TUI 客户端
不会注入线程级能力配置覆盖；它们的线程只使用共享的全局配置与插件。只支持
WebSocket 的非官方桌面类或 IDE 包装器需要回环中继变通方案（由 #986 跟踪）；
受支持的 Linux CLI/TUI 拓扑不需要它，默认也不会启动任何 bridge。

Windows 的“未经硬证明”说的是**证明**，不是传输。非强制的 live 套件会用真实
固定版本的 Codex 二进制启动独立的
`app-server --listen unix://<short path>`（不是托管 daemon），通过代理连接
cola，并完成一个回合、一次审批往返和一次中断。cola 在 Windows 上看不到的是
*你自己的* TUI 的套接字描述符或 peer 地址，因此 `cola doctor` 会把该客户端
报告为 unverified 并给出原因，而不是把它的 `--remote` argv 提升为已连接。
托管 app-server daemon 在 Windows 上的连接尚未测量：app-server daemon 无法在
托管 Windows runner 上启动，因为 runner 的令牌是提升的。

在 Windows 上，启动 app-server daemon 有三个 doctor 检查；当 Codex 运行在
WSL 内时还有第四个约束。大多数失败在 TUI 层面是静默的（它会退回内嵌服务器）；
在
`cola doctor` 中，提升的令牌是 ❌，无法读取的提升状态是 ⚠️：

- **非提升的进程令牌。** 管理员令牌会让每个共享客户端继承管理员权限；请从
  非提升的终端启动 cola。
- **允许 breakaway 的启动器。** Codex 用 `CREATE_BREAKAWAY_FROM_JOB` 启动
  app-server daemon；`cargo run` 或外层 job 对象会拒绝这个子进程，请直接运行
  `codex.exe`。
- **较短的 `CODEX_HOME`。** Windows 在发布路径上绑定 AF_UNIX 控制套接字，
  该路径（含终止 NUL）必须不超过 108 字节；超出时请缩短 `CODEX_HOME`。
- **WSL 侧 home 不能来自 Windows 挂载。** 当 Codex 在 WSL 内运行时，位于
  Windows 挂载（DrvFS，`/mnt/c/...`）文件系统上的 `CODEX_HOME` 会被拒绝——
  这会影响在 WSL 下运行 Codex 的 Windows 用户。它不是 Windows 主机的前置条件。

`cola doctor` 会把前三条作为检查行列出，每行给出一条可执行的指示；第四条是
Codex 自己的拒绝。

### 与桌面应用共享 Codex 线程

Codex 的线程存储是**跨进程单写者**的：某个 app-server 进程加载一个线程后，
会持有 `$CODEX_HOME/thread-writer-locks/<thread-id>.lock`，第二个进程的
`thread/resume` 会失败并返回 `-32600 thread-store conflict: ... already has an
active writer`。桌面应用此时显示「已在另一个应用打开」，并提供 fork 选项。
读路径（`thread/list`、`thread/read`、`thread/turns/list`）不拿锁，所以桌面端
仍能显示线程——只是不能输入。

因此共享的前提是**一个 app-server 进程、两个连接**，而不是一个 store 上跑两个
runtime：cola 是其中一个连接，桌面端必须是另一个。这是
[多客户端同步](#多客户端同步) 在 Codex 上的形态。
在同一个进程内，这些连接是对等的：待处理的 Permission 会广播给所有订阅者，
任一方都可作答；第二个客户端的 `turn/start` 或 `turn/steer` 会并入当前回合
（ADR-0090）。

- **Windows（实验性）。** 先启动 app-server daemon
  （`codex app-server daemon start`），并让 cola 只附加
  （`start_server = "never"`），两边都不要另起第二个。桌面端会自己起一个
  embedded `codex app-server`（stdio）；跑一个回环中继（TCP → AF_UNIX）到
  `$CODEX_HOME\app-server-control\app-server-control.sock`（参考中继见 #986，
  或使用 `socat`），并在启动应用时设置
  `CODEX_APP_SERVER_WS_URL=ws://127.0.0.1:<port>`。该变量必须在应用启动**前**
  就位于它的环境里：从开始菜单正常启动不会继承它，请使用受控的启动方式。
  之后桌面端不应再有 `codex ... app-server` 子进程，而是到该端口的一条连接。
  参考中继、启动方式与「不受支持」的状态见 #986。
- **macOS（实验性）。** 当前 ChatGPT Desktop 的直接 local-daemon 分支不可达：
  local session 总是携带 config overrides，而 bundle 在连接控制套接字前要求
  override 数组为空（#1580）。因此 shared 模式使用与 Windows 相同的回环
  WebSocket bridge：`CODEX_APP_SERVER_WS_URL=ws://127.0.0.1:<port>`。
  companion 负责这套生命周期：它的 LaunchAgent 先启动共享 daemon 与 bridge
  再启动 cola，在 shared 模式下通过 `launchctl setenv` 设置
  `CODEX_APP_SERVER_WS_URL`，清除旧的
  `CODEX_APP_SERVER_USE_LOCAL_DAEMON` 变量，`cola companion desktop` 则完全
  退出所有 helper 后重启 ChatGPT.app。该传输不携带 Desktop 每次启动的 `-c`
  overrides 或浏览器/app-tool 环境，所以 Desktop 自带的 Computer
  Use/Browser 工具可能降级；Desktop 退出后共享 daemon 与 cola 仍继续运行。
  该 bridge 仍需在真实 Mac 上针对签名或 App Store 构建验收。
- **验证。** companion status/doctor 报告 app-server daemon、桌面端是否有
  `codex ... app-server` 内嵌子进程、是否通过 `lsof` 证明持有一条到共享 bridge
  端口的连接，以及 `launchctl` 环境是否与保存的模式一致。`cola doctor`
  报告 app-server daemon 与 cola 自身的连接；这些检查就是当前证据。

**限制。** 中继只绑定回环，且自身没有任何认证——绝不要把端口暴露到网络接口上。
共享拓扑里仍可能出现 `already has an active writer`：当另一方正在驱动一个活跃
回合时，resume 该线程就会得到这个答案（#986）。第一次做双向验证请用 `/new`，
不要去争一个已被驱动的线程。跨进程时冲突才是持久的：第二个 app-server 进程无法
加载该线程，直到持有它的进程退出，或在其空闲宽限期
（`thread_unload_delay_secs`，由 daemon 的配置决定）后卸载。关闭会话只是让宽限期
开始计时，锁不会在回合结束时消失。cola 这边的
`/switch forget` 同样只是让窗口开始计时：释放是尽力而为的，另一个客户端仍持有
的线程永远不会被卸载（ADR-0096）。

两个环境变量都未文档化、可能变更，升级桌面端或 Codex 后都需要重新验证中继和
开关；证据与当前状态由 #986 跟踪。

### 共享 Codex companion（Windows / Linux / macOS）

`cola companion` 无需快捷方式或手写脚本即可托管共享 Desktop/daemon 拓扑：

```bash
cola companion status
cola companion doctor
cola companion mode shared      # 默认：Desktop 通过 bridge 连接共享 daemon
cola companion mode standalone  # 调试：Desktop 使用自己的内嵌服务器
cola companion repair           # 立即执行一轮监督
cola companion desktop          # 以当前模式启动 Desktop
cola companion logs -f
```

`cola autostart enable` 会在 `HKCU\...\Run` 注册 `cola-companion.exe`，立即以
隐藏方式启动 supervisor，并在以后的登录中继续启动它。supervisor 启动官方
`codex app-server daemon`、只监听回环的 `127.0.0.1:4500` bridge 和 cola，以有界
退避重启失败组件，并在 shared 模式下维护用户环境变量
`CODEX_APP_SERVER_WS_URL`（standalone 模式下移除它）。仅当活动 Codex 客户端的
`start_server` 策略允许（默认 `auto`/`eager`）时 supervisor 才会启动 daemon；
`never` 保持只附加。`cola companion status` 打印安装画像、选中的 Codex CLI、
模式与拓扑；`cola companion doctor` 在模式环境变量漂移、daemon/bridge/cola
缺失、Desktop 仍使用内嵌 app-server，或监听暴露到非回环地址时以非零码退出并
给出修复建议。它还会把「Desktop 已安装但未运行」与「Desktop 未安装」区分开，
双装时列出 Desktop bundle 版本/不一致。CLI-only 画像下 supervisor 不启动也
不要求 Desktop bridge、Desktop 环境变量或 Desktop 拓扑，`cola companion
desktop` 会报告 ChatGPT Desktop 未安装。Desktop-only 画像下 supervisor 与
daemon 启动使用内置 runtime；内置 runtime 缺失或无法运行时，status/doctor
会报告确切路径与修复建议，而不是泛化的 `codex` 缺失错误。
`cola companion uninstall --yes` 会停止 companion 与 cola、移除
自启动注册并清除共享环境变量。supervisor 会观察 Desktop，但不会在登录时
自动启动它：请正常打开 ChatGPT Desktop，或运行 `cola companion desktop`
（先应用当前模式并交接空闲订阅）。`cola companion repair` 会持有 supervisor
锁，已有 supervisor 运行时直接跳过；bridge 日志单独写入
`companion-bridge.log`，启动器失败写入 `companion-launcher.log`。

**macOS。** shared 模式与 Windows 一样使用 `127.0.0.1:4500` 的回环 WebSocket
bridge；旧的直接 local-daemon 开关会被清除，因为当前 Desktop 构建要求 config
overrides 数组为空才能走该分支（#1580）。`cola autostart enable` 写入
LaunchAgent（`~/Library/LaunchAgents/com.cola.bot.plist`），其
`ProgramArguments` 运行 `<cola> companion run`，`EnvironmentVariables` 快照
`PATH` 与已设置的 `CODEX_HOME`。当活动 Codex 客户端与 `start_server` 允许时，
supervisor 先启动共享 `codex app-server daemon` 与 bridge，再监督 cola。shared
模式通过 `launchctl setenv` 应用
`CODEX_APP_SERVER_WS_URL=ws://127.0.0.1:4500`，standalone 通过
`launchctl unsetenv` 移除它。`cola companion status` 与 `doctor` 用
`launchctl getenv` 读回该值，报告漂移与旧的仅启动 cola 的 plist（给出
`cola autostart enable` 迁移建议），并区分内嵌 `codex app-server` 子进程、已连接
共享 bridge 的 Desktop、仍在运行但未连接的 Desktop，以及无法观测连接的情况
（没有证据绝不声称健康）。`cola companion desktop` 应用当前模式的环境变量，
通过 `osascript` 完全退出运行中的 ChatGPT.app，再用 `open` 重新启动；
`cola companion mode` 在应用新模式后也会对运行中的 Desktop 做同样的重启。
standalone 模式下 cola 的共享 daemon 保持运行。`cola stop` / `autostart
disable` 会 bootout LaunchAgent，同时保留共享 Codex daemon；uninstall 还会移除
plist 并清除该变量。该 bridge 模式不转发 Desktop 每次启动的 `-c` overrides 或
浏览器/app-tool 环境，因此 Desktop 自带的 Computer Use/Browser 工具可能降级，
直到 Desktop 支持携带这些配置共享接入；签名或 App Store 版本的真实 Mac GUI
环境继承仍需人工验证。

**Linux。** Linux 没有官方支持的 ChatGPT Desktop；companion 在 Linux 上以无桌面
模式由 systemd 用户单元运行。`cola autostart enable` 写入带 `KillMode=process`
的 `ExecStart=<cola> companion run`，因此登录时——当活动客户端是 Codex 且
`start_server` 允许启动时——supervisor 会先启动共享的
`codex app-server daemon`，再监督 cola（活动客户端不是 Codex 时只监督 cola）；
它不创建 Desktop bridge、Desktop 环境变量或 Desktop 拓扑。`cola companion
status` / `doctor` 报告 AF_UNIX 直连拓扑，并把 Desktop 模式、bridge 与 Desktop
检查标为不适用，而不是声称处于 Desktop 共享模式；旧的仅启动 cola 的 systemd
单元会被标出并给出 `cola autostart enable` 迁移建议。`cola companion mode` 与
`cola companion desktop` 在 Linux 上会拒绝执行，并指向 `codex` 或
`codex --remote unix://...`。没有单独的 `cola companion stop` 命令：`cola stop`
（或 `systemctl --user stop cola.service`）会停止受监督的 cola/helpers 并保留
共享 daemon，`cola companion uninstall --yes` 还会移除自启动注册。收到
SIGTERM/SIGINT 时 supervisor 会停止 companion 拥有的 cola/bridge/helpers 后正常
退出，保持共享 Codex daemon 继续运行；`cola stop`、`systemctl --user restart
cola.service` 与更新都不会停止用户的 daemon（停止它用
`codex app-server daemon stop`）。

companion 绝不复制或伪造 Desktop 的线程级能力配置/环境变量。cola 现在只在需要
时保持 Codex 的 `thread/resume` 订阅（自己的活跃回合、待回答的权限/问题，或
正在渲染的实时卡片）；空闲的映射会话在短暂宽限期后释放订阅，之后通过
`thread/status/changed`、`thread/read` 与 `thread/turns/list` 只读观察。下一条
飞书消息会重新订阅且不携带 config 覆盖，因此保留 Desktop 在线程无订阅者期间
应用的线程级配置。共享模式下 companion 启动 Desktop 前会先确认 app-server daemon 与
bridge 已就绪，再通过内部交接通道通知运行中的 cola 释放空闲映射订阅（保留映射
与卡片），使 Desktop 首次 resume 时零订阅者、立即应用新配置而不必等 60 秒卸载
宽限期。活跃回合与待处理请求期间绝不释放。在 cola 重新订阅前已经挂起的权限/
问题请求，在服务器会重放时会随重新连接恢复——固定版本 Codex app-server 在线程
仍加载时，`thread/resume` 会把未回答的请求重放给新连接，cola 也会为持久化的待
处理界面主动尝试重新附加，并沿用旧请求 id 重新采用已有卡片（#1298）。若服务器不重放，或线程已卸载，则只能在
Desktop/CLI 中回答或重新触发该操作；Codex 连接关闭会记录警告，点名当前连接
无法再回答的请求，cola 重启后若重新附加仍未恢复某个持久化请求也会发出警告。
真正冷卸载后的线程会丢失 Desktop 的线程级配置
（例如 `artifact_session` 或内置浏览器环境），能力诊断会如实报告这一缺失
（#1440/#1295）。bridge 是针对未文档化 `CODEX_APP_SERVER_WS_URL` 覆盖的临时
兼容层（#986）：只绑定回环，在 Windows 上
拒绝其他本地用户进程的连接，并限制并发连接数。

### `[bridge]` —— 全部可选

```toml
[bridge]
# session_file = "~/.cola/sessions.json"
# access_file = "~/.cola/access.json"
# work_dir = "/path/to/a/project"
# default_auto_accept = true
# group_completion_notice = true
# long_task_notice = true
# instant_reminder = true
# log_days = 14
# default_client = "default"
```

- **`session_file`** —— 话题↔会话映射的持久化位置。
- **`access_file`** —— 访问名单（机主，ADR-0035）的持久化位置。文件缺失表示
  机器人尚未被认领，它会拒绝每一条消息，直到 `/claim`。
- **`work_dir`** —— 对话没有活动会话时（全新聊天，或 `/switch forget` 之后），
  新会话的默认目录。默认取进程的当前工作目录。`/new` 继承活动会话的目录
  （或待建状态的目录）；`/dir` 指定显式目录。两者都只是声明会话：会话由该
  会话的下一条消息创建。
- **`default_auto_accept`** —— **默认关闭**：cola 创建的会话（全新聊天的首条
  消息、`/new`、`/dir`、`/topic`、404 重建）以自动授权启动，其工具权限请求会被
  自动应答而不是弹出卡片。接管已有会话不会开启它——会话保留自身状态；
  `/autoaccept off` 仍可按会话关闭。
- **`group_completion_notice`** —— 群聊中，向请求者回复一条简短的完成通知
  （流式卡片是就地更新的，不会推送新通知）。`false` 关闭它。私聊不需要。
- **`instant_reminder`** —— 可选，**默认关闭**：在权限请求或提问等待期间，
  用飞书的即时提醒把聊天或话题置顶到请求者消息列表的顶部。等待一解除，置顶
  立即清除；它是一个**状态**，会一直保留到你处理为止，因此不会像消息那样
  被错过。一个聊天或话题只有一个置顶：最新的等待拥有它；该等待解除时，
  下一个待处理的等待立即接管。置顶意味着「这个聊天或话题还需要你」——
  预览中的卡片标题会说明原因（等待你的授权 · 等待你的回答 · 两者合并为
  等待你的授权/回答）。需要 `im:datasync.feed_card.time_sensitive:write`
  权限；没有它时置顶会被跳过（只记一行日志），其他一切照常。在线的置顶
  会与会话映射一起持久化；若崩溃留下了孤儿置顶，启动时会清除（清除失败
  会在下次启动重试）。如果 cola 永久消失，置顶会保留——那是应用控制的
  平台状态，飞书客户端没有取消入口；把会话标记为完成可以移除它，但新活动
  会再次置顶。在同一开关下，等待中的卡片也会被消息置顶，因此打开聊天就能
  看到它。目录级 **Location Form** 也会取得这种消息置顶，但没有即时提醒：
  它没有可拥有提醒的轮次，而置顶仍能让等待中的卡片易于找到；回答、取消、
  稍后或卡片失效时，置顶都会被释放。
- **`long_task_notice`** —— **默认关闭**：在私聊中，当一个轮次运行了至少
  5 分钟时，回复请求者的消息，让长任务的结束以新消息形式送达。流式卡片
  是就地更新的，既不推送通知也不把会话顶起，所以没有它时，长任务的结束很容易
  被忽略；短轮次保持安静。群聊已通过 `group_completion_notice` 在每个轮次
  结束时通知。
- **`log_days`** —— 轮转后的每日日志保留多少天（默认 14）。
- **`default_client`** —— 活动 Agent Client 的 id，见上面的 `[clients.<id>]`。
  不设置时是 `default`（`[opencode]`）。

### `[review]` —— 全部可选

```toml
[review]
# base = "origin/main"
```

- **`base`** —— `/diff` 未显式指定时用于对比工作树的基准 ref。未设置时依次尝试
  `origin/main`、`main`，两者都不存在则报错。`/diff --base <ref>` 可覆盖单次调用。

### `[worktree]` —— 全部可选

```toml
[worktree]
# root = ".worktrees"
# base = "origin/main"
```

- **`root`** —— `/topic --worktree` / `/new --worktree` 创建检出所用的父目录。
  相对路径相对项目的**主检出**解析（主 worktree，而不是会话自己的目录——该会话
  本身可能就在某个链式 worktree 里）；绝对路径按原样使用。默认 `.worktrees`。
  OpenCode 自己读的是项目 `opencode.json` 里的 `worktree.directory`，那是桌面端
  /TUI 用的另一个设置；cola 只读这里这一个，需要两方一致时请把两处设成同一个值。
- **`base`** —— 新检出的起点 ref。未设置时依次尝试 `origin/HEAD`、
  `origin/main`、`origin/master`、`main`、`master`；命令上的 `--base` 优先。
  命令执行时就把选中的 ref 固定成 SHA，之后 ref 移动也不会改变承诺。配置了一个
  解析不了的 ref 会直接拒绝，而不是悄悄退到别的分支。

## 运行

```bash
nohup cola >/dev/null 2>&1 &
```

cola 会自动连接到已在运行的 OpenCode 服务器；在默认的 `auto` 策略下，它按需
启动自己的服务器，因此无需手动运行 `opencode serve`。如果配置文件还不存在，
cola 会打印一条提示，告诉你该把它放在哪里，然后退出。

## 权限请求

权限请求会显示在带「允许一次」「始终允许」「拒绝」和「开启自动授权」的卡片上。
当目标长到卡片放不下时——所有目标之和超过 cola 的**权限展示预算**，或渲染后的
正文超过单元素上限——cola 不会拒绝它：完整命令会作为一条 **companion 消息**
发送到聊天中（富文本消息；文本超过该通道上限，或 `post` 发送确定失败时，改为
文件消息），卡片上则显示目标摘要。在聊天里读完完整命令后，照常从卡片批准请求。

当请求有可用的卡片目标、而 companion 消息未能送达时，cola 既不会在未查看内容时
批准，也不会丢掉请求：卡片会说明风险，并在批准前要求你再次确认。请求仍在等待时，
原始客户端——连接到同一会话的 TUI 或桌面应用——仍是查看它的地方。完全没有卡片
目标的请求无法提供这个兜底：cola 会在服务端拒绝它，也不会送达任何卡片——原因
卡片本身也需要一个目标——因此它会被结清，而不是一直悬着。

**自动授权**会话保持自己的规则：它会在未查看内容的情况下批准每个权限请求，
并记录每次批准，包括超出预算的目标。命令形式见下文 `/autoaccept`。

## 目录级 MCP 请求

挂在某个目录上的 MCP 服务器在服务工具调用时可能要求输入。OpenCode 抛出的这类
请求没有会话——服务器属于目录，而不属于某一个对话——cola 把它叫做
**Location Form**（目录级输入请求）。它只会以自己的卡片推送一次，进入发起请求
目录中**最新的已映射会话**：聊天会收到聊天顶层的一条消息，话题则通过在话题内
回复一条消息送达（若找不到话题锚点，推送会留到下一次轮询重试，而不会退回聊天
大厅）。目录没有已映射的聊天/话题时，不会发送任何内容。

卡片会写明发起请求的 MCP 服务器、它的消息和所属目录。访问名单上的任何
Principal 都可以在该聊天/话题中作答。这个回答代表**整个目录**——使用该目录的
每个会话——并且由于池化（共享）的 MCP 连接可能被多个目录共用，它也可能一并
提交使用同一连接的其他目录的同类请求。卡片始终带有这条警告；协议层没有给
cola 区分「工具调用方归属的请求」与「共享请求」的标记。

用 **稍后** 收回卡片而不拒绝：请求仍然待处理，工具调用不会失败，卡片的消息
置顶会被释放。被收回的卡片会说明稍后可在 `/mcp` 中重新打开。只有明确点击
**取消** 才会拒绝。cola 绝不会按计时器自动拒绝
Location Form。URL 模式的请求会显示链接和「我已了解」；密码或 token 这类秘密
字段绝不会在共享卡片上收集——该拒绝适用于**所有** elicitation 表单，无论它是
会话自有还是目录级——卡片会显示私密输入的原因，并且只提供拒绝。不含这类字段的
会话自有表单仍使用普通问答卡片。

回复时若表单已不存在（404），这是一次**可重试**的失败：卡片及其记录都会保留，
cola 会告诉你答复没有送达；只有之后某次完整轮询确认表单已不在列表中，才会把
卡片标记为失效。若表单已被其他客户端结清（409），则走普通的「已处理」路径。
推送失败会在下一次完整轮询时重试。

`/mcp` 是当前项目目录的只读拉取界面：它列出该目录的 MCP 服务器状态——包括
`needs_auth`（服务器没有可用凭据，必须先登录才能处理它的表单）——以及**仅**
该目录的待处理 Location Form。会话自有的提问保留自己的卡片，不会出现在这里。
你用「稍后」推迟的表单会带「重新打开」按钮：先发送一张新卡片，成功后才清除
稍后状态，所以发送失败仍会保持稍后并可重试。重新打开会在点击回调内完成发送；
如果它超过回调时限，可能只会丢掉 `/mcp` 卡片的这次重绘——新的表单卡片和清除
稍后状态已经提交。`/mcp` 不会连接/断开、增删或登录 MCP 服务器，也不会浏览资源。
在没有完整「状态 + Location Form」接口的 Agent Client 上，它回答「不可用」，
而不是假装可用。

推送与「稍后」的决定会跨 cola 重启保留。重启会重新采用仍然存在的卡片，而不是
再发一张；你用 **稍后** 推迟的表单在 cola 仍将它列为待处理时会保持撤回状态，期间
不会被再次推送；单次完整轮询的列表短暂漏掉它并不会结束稍后状态，只有连续几次
完整轮询都不包含它才会丢弃该决定，之后再次列出则视为新请求，可能重新推送。已点击
选项的未完成选择和多选切换项（包括你自己添加的自定义多选
条目）也会跨重启保留，因此仍然显示的卡片和它确认/提交时发送的内容保持一致——
这些选择不需要重新选择。单选的自由文本答案或数字输入框不是切换项，绝不会写入
磁盘，重启后可能需要重新输入。这份记忆和卡片镜像的其他部分一样是尽力而为的：
镜像写失败可能要求重新选择。「稍后」的决定会在卡片被撤回之前写入，因此记录写失败时卡片仍然存活、可以
作答，而不会留下一张已无法操作、记录又仍显示待处理的卡片；此后的撤回失败或超时
也仍可通过 `/mcp` 重新打开。如果「稍后」已经保存而卡片 PATCH 失败或响应丢失，
稍后状态仍然成立且置顶会被释放；旧卡片可能继续存活，同时 `/mcp` 可以重新打开一张
新卡片——即两张存活卡片，属于重复而非无法挽回；答复任意一张都会结清表单。这种
恢复是尽力而为的：推送记录写失败或发送超时，
仍可能在重启后重复一张卡片，和任何独立卡片一样，cola 不声称能够完全避免。只要
表单已离开待处理列表且 cola 仍能代表其目录，记录才会被丢弃；
目录列表失败、或目录已不再映射，都绝不会被当作「表单已不存在」，因此目录恢复后
也不会重新推送你已经推迟的表单。

会话自有的 MCP 输入请求继续使用普通问答卡片和提醒。未标记为 MCP elicitation 的
无会话表单，以及没有会话的权限请求，仍保持旧的一行警告后跳过。

## 多客户端同步

cola 不为任何客户端做适配：同步发生在**服务器 + 共享存储 + 会话**这一层。
只要所有客户端都连同一个 default-store 服务器、并打开同一个会话，任一客户端
发出的提示词都会自动到达其他客户端。

**V2 的 canonical 服务器。** OpenCode V2 的 `opencode serve --service` 是整台机器
的会合点：TUI、桌面应用和 Web UI 都能零参数解析到它——不带参数的 `opencode`
就是那个进程。没有服务器在运行时，cola 会启动它（`start_server = "auto"` 或
`"eager"`）；否则附加到已在运行的那个。V1 没有 service，继续使用
`serve --port`。

**自动启动下的重启。** 当 cola 由 systemd **用户**单元（自动启动）拉起时，该单元默认的
`KillMode=control-group` 会在 `systemctl --user restart cola` 时、以及在 `/restart`
由该单元的进程处理时，连同 cola 一起停掉 cola 启动的 Shared Service。这是单元的 cgroup
边界，不是 cola 的泄漏：cola 把守护进程分离到自己的进程组，但单元仍然拥有它启动的每个进程。
要让 service 独立于 cola，请在 cola 之前自己运行 `opencode service start`（或在单元之外
运行 cola），也可以给单元设置 `KillMode=process`，这样重启只会停掉 cola。以其他方式启动
时，service 会比 cola 活得更久。

**OpenChamber** 默认起自己的 managed 服务器（随机端口），而不读注册文件，
因此在把它指向 service 之前不会同步：

```bash
OPENCODE_HOST=$(jq -r .url "${XDG_STATE_HOME:-$HOME/.local/state}/opencode/service.json") \
OPENCODE_SERVER_PASSWORD=$(jq -r .password "${XDG_STATE_HOME:-$HOME/.local/state}/opencode/service.json") \
OPENCODE_SKIP_START=true openchamber
```

注册文件位于 `$XDG_STATE_HOME`（默认 `~/.local/state`）——即守护进程注册时
解析到的 state home，也就是 cola 读取的那一个。`OPENCODE_HOST` 必须带显式端口、
不能带 path。`OPENCODE_SERVER_PASSWORD` 是
OpenChamber 读取服务器密码所用的名字（OpenCode 服务器也接受
`OPENCODE_PASSWORD`，但 OpenChamber 不读它）。`OPENCODE_SKIP_START=true`
让 OpenChamber 附加而不是自起服务器；去掉它就会重新启动那个随机端口的
managed 服务器。

**同一个会话是唯一的手动杠杆。** 只有同一个服务器还不够——两边必须打开同一个
会话：

| 客户端 | 加入共享会话的方式 |
| --- | --- |
| TUI | `opencode -s <会话 id>` |
| 飞书 | `/switch <id\|短哈希\|标题>` |

`/new` 会把 Active Session 切到新会话；在 TUI 里用 `-s` 打开那个新会话，两边
就会继续同步。非活动会话不会被跟随：那里的外部消息或回复不会推送到飞书
（ADR-0017）；权限/提问卡片仍会弹出，因为它们是按目录轮询的，而不是按会话。

**两个服务器。** 当有多个 default-store 服务器在运行时，cola 只确定性地选一个
——Shared Service 优先于 Coexistent Server，后者优先于 cola 自有的 Owned
Server。cola 从不聚合它们，两个服务器也不共享会话，所以不要指望两边都同步。
日志会说明选中了谁、忽略了谁，[`cola status`](#检查status--doctor--config)
会列出被忽略的服务器。

**配置语义。** `[opencode] url` 只是同类服务器之间的 tiebreaker——从来不是
pin，也无法越过 service 类。`start_server` 保持三态：`auto` 仅在消息需要服务器
时启动，`eager` 在启动时启动，`never` 只附加。`opencode service set disabled
true`（OpenCode 自己的设置）会让 cola 跳过启动 service；此时它会附加一个已在
运行的服务器，或回退到自有的 `serve --port`。

## 认领（默认私有）

当 `cola setup` 无法确认机主时（非 TTY、拒绝确认，或已有配置但尚未认领的实例），
这里是命名机主的**高级 / 无头 / 回退**路径。全新或升级后的 cola 以**未认领**
状态启动：它拒绝每一条消息。启动日志会打印
一次性的**认领码**（8 个字符，不含易混淆字形）；在**与机器人的私聊**中发送它
来指定机主：

    /claim <code>

- 在日志里找 `认领码`（`~/.cola/cola.log`，或前台运行时的终端）。认领码每次
  重启都会轮换，且从不写入磁盘。
- 群里的 `/claim` 会被拒绝——认领是私密行为。
- 认领成功后只有机主可以使用机器人；其他人会收到一句简短的拒绝。机主的
  `open_id` 保存在访问名单（`[bridge] access_file`）中，因此重启和升级
  都不会要求重新认领。
- 要在这台机器上更换机主，运行 `cola claim reset`。它会把访问名单恢复为
  未认领；若有 daemon 在运行，则通过 `cola restart` 重启它，让新实例打印新的
  认领码；若没有 daemon，则由下次启动打印。旧机主会被拒绝，任何飞书用户在
  私聊中发送新的认领码即可成为机主——不需要应用所有权。
- 重建飞书应用会改变每个用户的 `open_id`：删除访问名单文件，然后用新的
  认领码重新认领。

## 自动启动

把 cola 注册为开机/登录时启动。每个平台启动的都是 companion supervisor，因此它可以在 cola 之前拉起共享 Codex daemon 并重启崩溃组件：

- **Linux**：`cola autostart enable` 写入一个 systemd **用户**单元
  （`~/.config/systemd/user/cola.service`），其 `ExecStart` 以
  `KillMode=process` 运行 `cola companion run` 并启用它，使登录时先启动共享
  Codex daemon 再启动 cola，同时不把 daemon 放进 cola 的清理进程组。运行
  `loginctl enable-linger $USER`（会作为提示打印）以便服务在没有登录桌面
  会话时也能运行。已有的直接启动 `cola` 的旧单元会继续工作直到升级；重新运行
  `cola autostart enable`（并重启单元或重新登录）即可迁移。
- **macOS**：写入并重新加载 LaunchAgent
  （`~/Library/LaunchAgents/com.cola.bot.plist`），其 `ProgramArguments` 运行
  `cola companion run`，并快照 `PATH`/`CODEX_HOME`，使登录时先启动共享 Codex
  daemon 再启动 cola。已有的直接启动 `cola` 的旧 plist 会在 companion
  status/doctor 中被标出；重新运行 `cola autostart enable` 即可迁移。
- **Windows**：为同目录的 `cola-companion.exe` 写入 `HKCU\...\Run` 注册表值
  （缺失时退回 `cola.exe`），立即以隐藏方式启动 companion supervisor，并监督
  cola 与 Codex daemon/bridge 生命周期（#1048、#1257）。`cola autostart status`
  会同时列出注册项与 supervisor 是否在运行。

`cola autostart disable` 停止正在运行的实例并移除注册（见[停止](#停止)）；
`cola autostart status` 显示是否已安装。

> **重要**：`enable` 会把**当前二进制路径**、你的**当前 PATH**，以及（在
> Linux 与 macOS 上设置时的）**当前 CODEX_HOME** 快照进自动启动注册。请在
> 安装之后（移动二进制之前）运行它；如果你移动了 cola、`opencode` 或
> `CODEX_HOME`，请重新运行。

## 停止

`cola stop` 停止正在运行的 cola 实例；若有 companion supervisor 在运行，会先停止其监督的 cola 与 bridge/helpers，避免 cola 被重新拉起（在 Linux 与 macOS 上共享 Codex daemon 保持运行）：

- 已安装自动启动注册时，它先经平台的**监督程序**（systemd `stop` / launchd
  `bootout`）——否则带 `KeepAlive` 的 LaunchAgent 会把直接杀掉的进程重新
  拉起——然后回退为按 PID 终止单实例锁的持有者。
- 在交互式终端上它会先询问（正在运行的轮次的卡片会被截断）；`--yes` 跳过
  询问，非交互运行从不询问，因此脚本不受影响。
- 没有实例运行时打印 `cola 未运行` 并以 0 退出。cola 启动的 OpenCode 服务器
  会保持运行：它是共享存储的端点，其他客户端可能仍在使用。

`cola autostart disable` 两件事都做——先停止实例，再移除注册（停止失败也会
注销，并以非零码退出）。它还会停止仍在启动（或崩溃重启循环）中、尚未取得
单实例锁的被监督实例：决定 `disable` 停止什么的是注册，而不是锁。
`cola stop` 不动注册，所以下次开机 cola 会再次启动。

## 日志

cola 总是追加写入日志文件——默认 `~/.cola/cola.log`（不含 ANSI 转义码），
可用 `--log-file` 覆盖。重启不会清空历史（追加，而非覆盖）。日志按**天**
轮转：昨天之前的内容移到 `cola-YYYY-MM-DD.log`，更早的文件在超过
`[bridge] log_days`（默认 14）天后清除。跨天会话可用
`grep session_id=... cola-*.log` 查询。当 stdout 是真实终端时，日志也会
镜像到那里；被重定向的 stdout 不会收到 cola 日志，从而保持重定向目标干净。

`cola logs` 打印日志文件末尾（`-n N` 行，默认 50 行）；`--date YYYY-MM-DD`
读取某天轮转出的文件，`-f` 持续跟随新行，跨午夜轮转时会重新打开新文件。

## 检查（status / doctor / config）

`cola status` 打印一次性快照：运行状态、自启动、认领、解析到的配置与日志
路径、当前 Agent 客户端（id、kind、端点、连接状态与所公布的能力），以及所
连接的 OpenCode 服务器及其世代。`--json` 以相同事实输出，供脚本使用；新增的
`client` 对象承载客户端相关行，既有键保持不变。

`cola doctor` 运行支持排查所需的检查——配置解析、飞书凭证、客户端二进制与
运行时、单实例锁、日志路径、自启动二进制路径——每项带 ✅/⚠️/❌ 标记并给出
汇总，任一检查失败时以非零码退出。飞书方面还会读回应用的权限、租户授权、
事件订阅、回调与发布/审批状态，逐项点名缺失内容并提示运行 `cola setup`；
企业管理员待审批以警告（待审批）呈现，不算失败。OpenCode 客户端仍探测共享服务器；Codex
客户端则报告 app-server daemon、你自己的客户端是否连接到它，以及运行时是否
公布了预期的能力。连接与否由平台提供的套接字证据证明——Linux 上是客户端进程
打开的套接字描述符（`/proc`、`ss`），macOS 上是 `lsof` 的 peer 地址配对——
而不是只看 argv。Windows 上只能看到进程身份与 `--remote` argv，因此那里的
本地客户端会被报告为 unverified，而不是已连接；上面的 Codex 平台章节解释了
这意味着什么，并列出了 app-server daemon 的前置条件。无法证明的 argv 匹配会
给出警告，而带 `--no-daemon` 或指向其他端点的客户端会被明确判为失败。这里与
`cola setup` 预检采用同一套启动可用性规则：当客户端的 `start_server` 策略允许
启动且所需二进制存在时，缺失但可启动的服务只是提示；attach-only
（`start_server = "never"`）下缺失服务、缺少必需二进制或连接失败则判为未就绪。
完全没有本地客户端时（纯 Feishu 部署）该检查通过，因为没有需要连接的对象。
Codex 客户端下 doctor 还会检查 `config.toml` 的 `mcp_servers.node_repl.command`
与插件 `.mcp.json` 中引用的 command 路径；失效路径以警告报告，点名失效路径并
给出修复建议（打开并重启一次 ChatGPT Desktop 以刷新 runtime/config/plugins）。
当活动客户端是 Codex 时，`cola doctor` 还会报告 `Codex Computer Use` 行，给出
解析到的 runtime/bundle 路径与版本、已启用/未启用/不受支持状态，模型可见
说明来自匹配的 Desktop 缓存（`desktop-cache-rich`）还是仅安装包的最小回退
（`package-only-minimal`），以及 Computer Use 传输模式（`helper-host` 或
`legacy-disable-sandbox`）。未启用但存在 runtime 是信息项；已启用但路径
缺失/失效是具名失败，包含检查过的路径以及修复/重装/重启 Desktop 的建议。在
全新的 `CODEX_HOME` 上，helper 可能向 `config.toml` 添加
`notify = [<runtime>, "turn-ended"]`；cola 既不内置也不下载 runtime 或插件，
非 Windows 主机报告为不受支持，而不是让默认聊天失败。
`cola doctor --json` 会把检查与本地 Agent 客户端结论输出为 JSON。如果完全无法读取令牌
的提升状态，doctor 会给出警告而不是通过，只运行只读诊断，并跳过真实回合
探测，因此不会产生 provider 费用。

`cola doctor` 会验证配置的 provider 能否完成一次真实回合：它在**共享**
daemon（并非 cola 所有）上创建一个临时线程并发起最小回合并等待
`turn/completed`，遇到可重试或终止性错误、或回合超出 60 秒预算未完成时判定
失败。这会写入共享 daemon，并**可能产生 provider 费用**：doctor 会创建以探针
命名的临时线程，在回合仍在运行时中断它，然后删除该线程（清理失败会报告为
警告）。`--no-turn-check` 跳过该检查；`--check-turn` 仍作为旧脚本的无效别名
被接受。所有检查都不读取 ChatGPT 账号状态——使用 provider key 的
`[model_providers.*]` 配置可以全绿。

`cola config path|show|validate` 分别打印解析到的配置路径、脱敏后的生效配置、
或做一次解析校验。`cola version` 等价于 `--version`。`cola completions <shell>`
打印补全脚本；加上 `--install` 则把脚本写入该 shell 的用户补全目录（遵循
`XDG_DATA_HOME`/`XDG_CONFIG_HOME`，`--dry-run` 只预览，省略 shell 时从 `$SHELL`
推断），且绝不覆盖不是 cola 生成的文件。自动安装仅支持 Unix；符号链接或硬链接的
补全文件、以及符号链接的父目录组件，都会被拒绝而不是跟随。PowerShell 不支持自动
安装——请重定向脚本并在 `$PROFILE` 中 source；zsh 会打印需加入 `fpath` 的目录。

## 单实例锁与重启

同一时间只能运行一个 cola（两个实例会重复处理飞书事件）。锁位于
`~/.cola/cola.lock`。

- **非交互地**在另一个实例运行时启动 cola：cola 拒绝启动并打印清晰提示。
  用 `cola --replace` 接管，或在飞书里给旧实例发送 `/restart`。
- 交互式启动（终端）时，cola 会询问
  `⚠️ 另一个 cola 实例（PID x）正在运行。是否替换它并接管？[y/N]`。
- `/restart` 会以 `--replace` 重新执行 cola 自身（保留它的启动参数与日志
  重定向），因此新进程总能接管锁。接管对处于 `exit()` 中途的旧实例是健壮的：
  不再**功能存活**的持有者（已死、僵尸进程、或正在拆除）会被回收，而不是
  阻塞重启。
- 在 systemd 单元下，`/restart`（与 `/update` 一样）不会派生新子进程——
  它以重启码退出，由单元的 `Restart=on-failure` 用同一个 ExecStart 把
  cola 拉起来。

`cola restart [-y]` 无需手动先停后启即可重启运行中的实例：当平台监督者正是
该实例的启动者时走监督者，否则读取锁持有者自身的命令行与工作目录，并以脱离
终端的方式重新执行（附加 `--replace`）。两条路径都会确认新实例已接管锁，再
报告成功。

## 自更新

`/update`（飞书）或 `cola update [--check]` 按 cola 的安装渠道更新。

- **GitHub Releases 安装**：检查 GitHub Releases，下载对应平台的二进制，
  用 Release 的 `SHA256SUMS` 校验，把正在运行的 `cola` 二进制与同目录的
  `cola-companion` 启动器作为同一版本单元一起替换并重启。若主二进制替换
  失败，会回滚 companion 替换，保证旧的一对仍可用；启动器与主二进制版本
  兼容，过渡期间重叠也能启动旧二进制。二进制所在目录必须**当前用户可写**
  （见[安装](#安装)）。在 systemd 单元下，重启交回 `Restart=on-failure`；
  其他情况下 cola 重新执行自身。
- **cargo 安装**（`cargo install colark` / `cargo binstall colark`）：cola
  检测到 cargo 的安装记录，不会替换任何文件。它检查 crates.io 上的版本，
  并回复要执行的命令：`cargo install colark`——从源码编译——或
  `cargo binstall colark`，下载预编译的 Release 资产；如果 cargo 提示
  "already installed"，加上 `--force`。通过 cargo 更新能让它的安装记账
  （`cargo install --list`、cargo-update）保持真实。
- 没有预编译二进制的平台（如 Linux aarch64）会报告这一点，而不是失败。

## 飞书命令

无法识别的 `/...` 命令会转发给 OpenCode。`/help <command>` 显示其中任何一条的详细帮助。

| 命令 | 作用 |
| --- | --- |
| `/dir <path> [name]` | 声明一个以 `<path>` 为根的新会话——由下一条消息创建 |
| `/claim <code>` | 把本 cola 认领为机主（仅私聊；认领码来自启动日志） |
| `/cat <path>` | 在 File Viewer 卡片中打开机主机器上的文件：文本使用带扩展名语言提示的围栏代码块（markdown 文件保留源码，另给「📖 渲染预览」切换），`.csv`/`.tsv` 使用 markdown 表格，图片在飞书限制允许时内嵌。其他二进制文件、超过内嵌限制的图片以及超过 8 MB 预览上限的文本，仅在飞书 30 MB 上传上限内通过文件消息通道发送；超过上限则不发送，卡片会写明「未发送」。卡片标明解析后的路径、大小与类型。`/cat <directory>` 在该目录打开 Directory Browser；裸 `/cat` 回复用法（`/help cat` 提供详情）。`~` 会展开，相对路径按会话目录解析（会话待建时按当前项目目录），绝对路径按绝对路径解析，包括会话目录之外的路径 |
| `/diff [--base <ref>]` | 把当前分支的**仓库 review** 作为单个自包含 HTML 文件消息发送：相对分叉点的已提交改动、未提交的 tracked 改动，以及未跟踪文件。base 依次取 `--base`、`[review] base`、`origin/main`、`main`；cola 不会 fetch，也不会暂存任何条目（不使用 `git add -N`），也不会修改 tracked 内容；git 可能刷新 index 的 stat 数据。命令在对话当前项目目录中执行，并回复到命令消息（其聊天或话题）。没有改动时回复 `分支 <branch> 相对 <base> 没有改动`，空仓库还没有提交时回复 `仓库还没有提交，没有可对比的改动。`；非 git 目录和找不到 base 各有可读错误。同一聊天 10 秒内只允许一次 `/diff`（`稍后再试`） |
| `/dir` | 最近目录卡片：选一个文件夹并在那里声明会话，或将其作为新话题打开（每行「建话题」= `/topic <dir>` 的免打字版）；其 📁 浏览目录 按钮打开文件系统浏览器——逐级进入子目录、输入路径（前往 浏览它、选择 直接声明）、显示/隐藏点目录、过滤子目录名 |
| `/dir clean` | 预览 cola 指向「目录已不存在」的映射与 Pending——数量、路径，以及用 `/dir clean --yes` 一次写入删除它们。只删引用：不删除文件、不碰 git 元数据、不删除服务端会话；被移除的会话仍在服务器上，可用 `/switch` 重新接管。除「不存在 / 不是目录」外的 stat 错误都按存活处理。已绑定话题里拒绝执行 |
| `/topic --worktree [--name <标题>] [--branch <分支>] [--base <ref>]` | 打开一个话题，其第一条消息在当前项目创建一个链式检出并在其中启动会话。命令本身不创建任何东西，关掉话题不会留下检出。封面在第一条消息前就写明目标、分支与 `base @ sha`。`--name` 是会话标题（可中文）；`--branch` 是完整分支名——可以按仓库规范写 `feat/fix-login`，目录取最后一段（`fix-login`）；省略时从 ASCII 标题推导，推不出用 `YYYYMMDD-1`；不固定 `wt/` 前缀。`--base` 覆盖集成分支阶梯并固定成 SHA。检出位于 `<root>`（默认 `.worktrees`）下，永远与源检出同级，不嵌套。目录冲突只给目录加后缀，分支保持你写的名字 |
| `/new --worktree [--name <标题>] [--branch <分支>] [--base <ref>]` | 相同的检出意图，用在当前对话——第一条消息创建检出和其中的会话 |
| `/worktree` | 查看待建检出意图：目标、分支、`base @ sha`、源目录。第一条消息前可用 `/worktree --branch <分支>` / `--base <ref>` 修改；检出已创建后拒绝（目录已固定）。旧的只读清单卡片已退休——用 `/run git worktree list` 查看检出，用 `/dir <路径>` 进入 |
| `/switch` | 会话卡片：浏览 / 搜索 / 接管 / 新建 |
| `/switch <kw>` | 按名称/目录/id 切换会话（会接管他人会话；无匹配时打开预过滤的卡片） |
| `/switch <id> [--force]` | 按 id/标题接管会话 |
| `/switch forget` | 解除本聊天的会话映射（服务器上的会话保留） |
| `/sub` | 子会话卡片：当前会话的直接子会话，只读（每行 运行中/空闲） |
| `/sub list [kw]` | 同上卡片，按关键词过滤（标题/目录/id）；过滤与分页像 `/switch` 一样往返保留 |
| `/sub attach <id\|标题> [--force]` | 把当前会话的一个直接子会话接管到本聊天（一行回执，带会话状态；`--force` 抢走其他聊天持有的映射） |
| `/new [name]` | 在当前项目中声明新会话——由下一条消息创建（无会话 → 默认目录） |
| `/topic [dir] [name]` | 在 `<dir>` 中打开新的飞书话题；其第一条消息创建会话（不带参数的 `/topic` 使用当前项目） |
| `/topic --adopt <kw> [--force]` | 围绕已有会话打开话题 |
| `/name <name>` | 重命名当前会话（服务器侧，所有客户端可见；对待建状态则设置创建标题） |
| `/stop` | 中断执行 |
| `/background` | 把当前会话里阻塞前台的 shell/subagent 工作转入后台：工作继续运行，agent 继续本回合，完成后由既有的后台通知恢复卡片。与 `/stop` 相反（后者中断并结束工作）。会话空闲时回答「当前没有正在执行的工作。」并跳过写入；没有前台阻塞工具时写入是空闲 no-op。仅 OpenCode V2 提供该端点（V1/Codex 回答不可用）；`/bg` 是隐藏别名 |
| `/compact` | 压缩上下文 |
| `/card` | 在轮次中间的命令回复把实时卡片埋到下面之后，把它拉回最新位置；没有渲染中的轮次时读取一次会话并发送只读的「📄 会话」卡片（状态、等待你处理的数量、最近四条对话）；在 Codex 上，服务器报告时还会显示一行只读的当前模式（线程的审批策略与沙盒；未知或不支持时省略），并列出该线程的能力摘要（来自 `mcpServerStatus/list`：每个 MCP 服务器的状态、失败服务器的 `runtimeStatus`/`toolsError` 原因，以及缺少或不支持 Desktop 专属能力（如 `artifact_session`、内置浏览器）时的如实说明，不会声称「等待 Desktop 批准」）；若读取显示会话正忙或等待后台任务、且最新消息不是 cola 写的，则该卡片会跟随这次运行直到结束。cola 自己启动的运行保持静态读取，静态读取不会承诺自动更新 |
| `/agent <name>` | 切换 agent（下一条消息生效；持久化；`--reset` 清除为服务器默认） |
| `/model <p/m>` | 切换模型（OpenCode：下一条消息生效并持久化；Codex：为活动线程记录一次性选择，在下一个新消息生效，重启后丢弃；待建会话会保留创建选择） |
| `/mode` / `/mode <审批策略> [沙盒]` | 查看或修改当前 Codex **活动会话（Active Session）** 的审批策略（`untrusted`/`on-request`/`never`）与沙盒（`read-only`/`workspace-write`/`danger-full-access`）。不带参数打开专用控制卡（每个取值一个按钮，不使用表单或 overflow）显示当前值；文本形式的校验规则与卡片相同。只向 `thread/settings/update` 发送发生变化的字段（绝不发送 `config`）；已加载的线程级 config 覆盖保持不变，绝不回退到 `thread/resume` 覆盖。放宽到 `danger-full-access` 或 `never` 会先发一张明确确认卡，写明改动与后果；关闭、取消或拒绝确认不会发送任何修改，收紧权限或恢复审批策略则直接生效。待建会话（Pending Session）只收到“仅适用于活动会话”的拒绝且不调用服务器，继续使用 `[clients.codex]` 新线程默认值；不支持 Thread Settings 的客户端回答不可用；没有 `thread/settings/update` 的服务器在可读取时保持只读，并以点名不支持的消息拒绝修改 |
| `/think [level]` | 设置/清除思考等级，按模型生效（OpenCode：下一条消息生效并持久化；Codex：对活动线程一次性作用于下一个新消息，重启后丢弃；待建会话会保留创建等级） |
| `#<id> [#<id> …] [text]` | 把 OpenCode 技能加载进本条消息的提示词（如 `#implement-spec 644`）；整段消息原样提交，匹配不到技能的 `#<id>` 原样保留为正文（`#644`、`C#caveman`、`##foreman` 都不是技能记号）。裸 `/skill` 打开技能选择卡片——可按 id/名称/描述搜索、每页 20 个翻页——`/skill <id>` 是别名，用于 `#` 形式打不出的 id（`2fa-helper`、`web_scrape`） |
| `/autoaccept [on\|off]` | 查看/切换本会话是否自动放行工具权限请求。所有请求都会在未查看的情况下批准，包括卡片无法完整显示的目标（例如过长的命令）；这类批准会连同请求 id 与目标长度记入日志 |
| `/restart` | 重启 cola（保留启动参数与日志重定向） |
| `/restart-runtime` | 重启当前 Agent Client 的 runtime（cola 启动的 OpenCode 服务器，或通过其自身 CLI 的 V2 Shared Service；`/restart-opencode` 是别名）。不归 cola 管的 runtime——其他工具的服务器、Codex 的 app-server daemon——永不重启。cola 忙时会先弹一张确认卡 |
| `/update` | 按安装渠道更新 cola（GitHub Releases 自更新，或 `cargo install`/`cargo binstall` 安装的 cargo 命令） |
| `/version` | 显示 cola 版本与构建来源（release / crates.io / dev 构建） |
| `/status` | 显示当前模型/等级、下一条新消息的待应用选择，以及一段简短的会话摘要 |
| `/mcp` | 只读：当前项目目录的 MCP 服务器状态（包括明确的 `needs_auth` 登录提示）以及**仅**该目录待处理的 Location Form。用「稍后」推迟的表单带有「重新打开」按钮：先发送一张新卡片，成功后才清除稍后状态，所以发送失败仍会保持稍后并可重试。命令不会连接/断开、增删、登录 MCP 服务器，也不会浏览资源。在没有「状态 + Location Form」接口的 Agent Client 上回答不可用 |
| `/help [command]` | 列出命令，或显示某一条的详细帮助 |

说明：

- `/cat` 在 cola 运行的机主机器上读取文件字节——不经过模型，且无论 OpenCode
  是哪一代，行为都一样。查看器标明解析后的路径、大小与类型；文本显示为带语言
  提示的围栏代码块（不支持的语言提示会退化为纯文本，较大的文本预览按行分页），
  `.csv`/`.tsv` 显示为 markdown 表格，图片在飞书限制允许时内嵌。其他二进制文件、
  超过内嵌限制的图片以及超过 8 MB 预览上限的文本，仅在飞书 30 MB 上传上限内通过
  文件消息通道发送；超过上限则不发送，卡片会写明「未发送」。放不进卡片的预览可能
  使用富文本消息通道，具体渲染受飞书限制；超过该通道 30 KB 预算的内容会改用文件
  消息通道（仍受相同的上传上限限制）。卡片会说明发送结果。
  「发为文件」会把原始字节作为一条文件消息发送。文本、内嵌图片和富文本预览
  都保留此按钮；原始字节已通过文件消息发送后则不再显示。若文件消息发送超时，
  卡片会说明结果未知，并且不会重试，以免重复发送。
  对 markdown 文件（`.md`/`.markdown`/`.mark`），卡片保留源码预览，并把文档**渲染**后
  的文本放在首按钮「📖 渲染预览」后面（「查看源码」切回）。渲染体积超出卡片时不提供该
  按钮；文件消息仍是完整、无上限的渲染。
  `.html`/`.htm` **文本**文件的传输按钮会**排在首位**并显示为「🌐 预览网页」：飞书会在
  打开该文件消息时把上传的 `.html` 渲染成页面（内联脚本也会执行），因此文件消息
  才是这类文件真正的查看器——卡片组件无法渲染 HTML。
  「🔄 重新读取」会重新读取文件并就地更新查看器。「📂 所在目录」打开文件所在目录的 Directory Browser；
  从浏览卡文件行打开的查看器可用「← 返回目录」回到原列表。写入/编辑工具面板折叠时，
  标题会显示它操作的文件名；「📂 打开」按钮位于折叠卡内，展开面板后即可在查看器中
  打开对应文件。`write` 面板还会预览它写入的内容（按文件语言加代码块围栏，截断到与
  `read` 相同的 3000 字符预览，并附上同样的截断提示）。对 HTML 页面（`.html`/`.htm`）该按钮显示为「🌐 预览网页」，点击直接
  把文件作为一条文件消息发送，无需先打开查看器：面板已经展示了源码，剩下的只是它
  渲染出的页面。文件消息是供读者下载或交给客户端处理
  的文件：cola **不承诺**平台会内联预览。飞书自身的预览会渲染
  `.md` 与 `.html`（已实测），但那是客户端行为，cola 无法控制。
- **路径作用域**（`~` 展开、相对路径按会话目录解析、绝对路径按绝对路径解析）是**隐私提示，
  不是安全控制或边界**：机主进程能读取的路径都可达；不存在、无法读取和空文件都会
  带解析后的路径分别说明。示例：`/cat src/main.rs`、`/cat ~/notes.md`、
  `/cat /etc/hosts`。卡片内容对聊天里的每个人可读，因此群聊成员可以读取机主打开的
  任何内容。Access List（`/claim`）控制谁能在 cola 中**操作**（发送命令或驱动会话），
  **不控制谁能阅读**：卡片内容对聊天里的每个人可见。
- `/diff` 回复一个自包含的 `.html` **文件消息**（没有卡片）：打开后阅读分支
  review，逐文件折叠，hunk 有红绿底色。产物每次调用都重新生成，并发送到命令所在的
  聊天或话题；没有改动时不发文件，发送结果未知时不会重试（重试可能重复消息）。
  同一聊天 10 秒冷却用于阻止连点重复上传同一份 review；改完代码后想立刻重跑，
  需要稍等片刻。
- `/new`、`/dir`、`/topic`、`/topic --worktree` 与 `/new --worktree` 只**声明**
  会话——会话由该会话下一条非命令消息创建并映射到这里，所以在下一条消息之前，
  误发的 `/new`、`/dir`、`/topic` 或 worktree flag 可以用另一个 `/new`、`/dir`、
  `/switch` 或 `/topic` 纠正，而不会在共享存储里留下会话。在仍在等待第一条消息的
  话题里，`/switch <id>` 则会改把该话题指向一个已有会话。`/dir` 卡片的点选与
  建话题遵循相同时机（建话题的封面卡片在此之前显示「下一条消息创建」）。
- worktree 待建会话在整个待建窗口里保留**源**目录：`/cat`、`/diff`、`/dir` 读的是
  会话当前所在的目录，`/worktree` 单独说明将要创建的目标。第一条消息先用命令时
  固定下来的 base SHA 创建检出，再在其中创建会话，所以放弃的待建话题不会留下检出。
  这也是 worktree flag 可以在轮次运行中安全使用的原因：它只写意图，不移动任何东西，
  进行中的步骤绝不会被打断（#428 中途移动走不通的根源）。创建失败会保留待建会话和
  消息，重试会复用第一次已经建好的检出。第一条消息要检出整棵工作树（并启动该目录的
  实例），可能多等几秒；cola 会在 Git 调用前先回一条“正在创建 worktree”，后续消息
  不再付这份开销。
- `/sub` 是当前会话**子会话**的只读视图——即它的 `task` 工具调用创建的那些
  会话。每一行带有子会话的标题、id、agent、最后活动时间与实时状态
  （Busy/Retry 显示 运行中，Idle 显示 空闲），每渲染一行读取一次状态；
  其他会话的子会话不会出现，且只列出**直接**子会话（没有嵌套后代，没有
  转录）。`list <kw>` 按标题/目录/id 过滤，每页六行，关键词与页码像
  `/switch` 卡片一样在每次重建后保留。没有活动会话（或只有待建状态）的
  对话打开纯空状态。`/sub list` 视图仅供观察：它从不向子会话发消息。
  `/sub attach <id|id-prefix|title> [--force]` 把当前会话的**直接**子会话
  之一接管到本聊天——与 `/switch` 相同的接管（一行文字回执，带会话状态
  ——等待你的确认 / 等待后台任务 / 运行中 / 需要重试 / 空闲——不再发卡片，
  待处理的权限/提问各自显示在自己的卡片上；除非 `--force`，否则以点名另一
  聊天的方式拒绝，`--force` 会抢走该映射）。查询接受与 `/switch` 相同的形式
  （精确 id、唯一 id 前缀、标题子串），但限定在这些子会话内：未知与歧义
  查询会被报告，不是直接子会话的会话会被拒绝。接管运行中的子会话是允许的，
  回执会显示其实时状态。父会话
  保持映射，所以 `/switch` 可以切回去，对已处于活动状态的子会话重复
  `/sub attach` 不会改变任何东西。这是 cola 唯一获准接管子会话的途径；
  任何消息都不会被注入正在运行的子会话（ADR-0054）。
- `/dir` 卡片的行是一个**并集**（ADR-0052）：共享存储的会话目录、cola 已
  映射的目录——它们在其他客户端删除其会话后仍然存在——以及对话的当前目录，
  因此 当前 总能被标记，只有待建状态的目录也绝不会缺失。所以「最近」指的是
  cola 所知道的，而不是服务器上仍然存在的：会话已被清理的目录可以再次出现。
  丢掉已映射目录的是 `/switch forget` 与移除话题。
- 路径已不存在的行仍会列出且不标记——卡片不做文件系统 I/O。`/dir clean`
  预览 cola 自己指向失效目录的引用（当前客户端的映射与 Pending，绝不含只由
  服务端会话列表携带的目录），`/dir clean --yes` 用一次 store 写入删除该集合：
  收集每个被移除会话的等待卡片、释放其客户端流，并 PATCH 被移除 Pending 的
  话题封面。它只删引用——不删除文件、git 元数据或服务端会话，被移除的会话可
  用 `/switch` 重新接管。除「不存在 / 不是目录」外的 stat 错误都按存活处理，
  不做任何删除。
- 并集只装 cola 已经知道的目录；其「📁 浏览目录」按钮打开**目录浏览器**
  （ADR-0078），可到达机器上的任意目录：可点击的面包屑、逐级下钻的目录行
  （仓库优先并标 📦），随后是显示文件名与大小的文件行，标题为「子目录与文件」。
  点击文件行会在原位用 File Viewer 替换浏览卡；「← 返回目录」会恢复原列表，
  包括页码、过滤条件与隐藏项设置。卡片还有「显示隐藏项」开关、子项名称过滤与
  路径表单（前往 浏览输入的路径，选择 直接在那里声明会话——等同于 `/dir <路径>`
  而不必离开卡片）。列表为空时显示「没有子目录或文件」；路径已不存在时回退到
  最近的已存在祖先，只有已存在的目录才能被选择。**路径作用域不是安全边界**：
  浏览器可到达机主进程能读取的任意目录。群聊中的每个人都能阅读卡片，而 Access
  List 控制谁能在 cola 中操作，不控制谁能阅读。
- `/agent`、`/model`、`/think`、`/autoaccept` 都是**会话级**的，从下一条消息
  起生效；在 OpenCode 上它们重启后仍然保留。在 OpenCode 2 上，前三个是会话的持久状态——所选值
  写入会话本身（`POST /api/session/{id}/model|agent`，思考等级在模型引用
  内部），因此无需重发即可持久，共享存储上的其他客户端也能看到。对仍处于
  待建状态的会话（`/new`、`/dir` 或 `/topic` 在其第一条消息之前——包括它们的
  卡片形式），覆盖值记录在待建状态上，并应用于第一条消息创建的会话。Codex
  Agent Client 是例外：在活动线程上它的 `/model` 与 `/think` 是一次性的
  「下一个新消息」待应用选择，重启即丢弃；待建会话的选择随会话存储，直到会话
  创建前都会保留——见下文「Codex 客户端上的 `/model`」。
  在 OpenCode 上，`/model` 的值必须在 cola 连接的服务器上存在；Codex 既不校验
  内置目录也不校验手输的 id，拼错会在下一条消息上以 provider 自身的报错出现。
  不带参数的 `/model` 打开选择卡片
  （OpenCode 的 provider → model 两级、Codex 的单个模型页），其说明会显示下一条
  消息实际将运行的模型（会话
  自身的选择，否则 `[opencode] model`，否则服务器记录的值）。`/compact` 与
  `/stop` 需要真实会话，对待建状态保持它们的「还没有会话」回复。
- `/restart-runtime` 只在 cola 可以触碰该 runtime 时才重启：cola 启动的
  OpenCode Owned Server，或通过其自身 CLI 重启的 V2 Shared Service
  （`opencode service restart`；这个服务不归 cola 所有，但它的 CLI 是受支持的
  重启路径）。由其他工具启动的
  服务器不会被动（`NotOwned`），Codex 的 app-server daemon 永不重启——请自己
  运行 `codex app-server daemon restart`。没有 runtime 时命令只报告、不启动；
  下一条消息会按 `start_server` 启动一个。cola 忙时会先弹一张确认卡：重启会中断
  正在进行的回合、丢弃待回答的问题与授权，并杀掉后台任务（`/restart-opencode`
  是同一条命令的旧别名）。
- 话题规则：在已绑定会话的话题里，`/switch`、`/switch <关键词>`、`/switch
  <id> --force`、`/new`、`/dir` 与 `/sub attach` 会被拒绝——请回到主聊天操作。
  `/switch forget` 是唯一例外：它只解绑、不选会话，所以已绑定话题正是它该用、
  也只能由它自己完成的地方——服务器会话保留。解绑后话题回到未绑定状态，上面那些
  命令又能重新绑定它。解绑同时会移除话题的锚点记录，此后该话题像手工创建的话题
  一样，普通回复会把根消息/封面卡当作引用注入（ADR-0023 的 2026-11-05
  amendment）。从未绑定过会话的话题（包括 `/topic` 打开、仍在等待第一条消息的
  话题）可以用它们来绑定它唯一的会话。

### Codex 客户端上的 `/model`

Codex 的模型轴不是 provider → model 树：provider 是**配置事实**，模型是
**每轮**事实，内置目录是**全局**的。因此不带参数的 `/model` 只有一行当前
模型与**一个模型页**——没有 provider 页，也没有 provider 行或成对行，更不会
出现「选择 provider（共 1 个）」这种伪层级：

- **点选只是记录，不是立即切换。** `/model` 把选择记录成一次性的待应用
  **Pending Model**（模型加上它的 `/think` 等级，保存在内存）——并回复
  「已记录：将在下一条新消息生效」。卡片同时显示
  两个事实：**当前**——线程自身的 `provider / model`（由最新的 `thread/read`
  或 `thread/settings/updated` 刷新），加上 cola 为会话最后记录的思考等级
  （`/think`）；peer 修改的 effort **不会**被采纳，所以当前行可能刷新而等级
  仍是 cola 的；**待应用**——当前渠道上记录下的模型引用（`/think` 待应用时带
  `@等级`），标注「下一条新消息生效」。服务器
  运行之前，当前行绝不会被改写，所以其他客户端改过线程后再打开卡片能看到那次
  变化，footer 与选择卡片不会各说一套。
- **provider 是配置事实，页面只说一次。** Codex 一个 daemon 进程只运行一个
  provider：daemon 自己那份 `$CODEX_HOME/config.toml`（默认
  `~/.codex/config.toml`，未设置时为 `openai`）的顶层 `model_provider`。
  更换它是改这个文件、再重启 daemon——绝不是一次点选，也绝不是 `/model`——
  而且 cola 从不写它。页面只说明这一次，并只列出当前 provider 的模型，引用
  形式为 `<provider>/<model>`。
- **渠道可知时，指向其他 provider 的引用会被拒绝。** 手输的
  `/model <provider>/<model>` 若 provider 与活动线程的（Pending Session 上则是
  配置的）不同，**不发送任何请求**，并说明 provider 是配置事实、同时点名两个
  渠道并指出 `model_provider` 与重启。中性的 `codex/<id>` 例外：它不点名任何
  渠道，所以无论渠道是否已知都会被接受，由服务器解析真实 provider。渠道无法
  判定时（`config/read` 失败、未连接），点选和手输的 ref 都只按模型记录，由
  Codex 在下一条消息上的报错兜底。
- **下一个新消息生效，且只生效一次。** 那一轮的 `turn/start` 携带 `model` +
  `effort`；该轮被接受后选择即被**消费**，之后每条消息都不再携带模型与思考
  等级：线程自身的默认值就是事实，peer 后来的修改会被尊重，读回只刷新「当前」。
  只有 cola 观察到的下一个新轮开始才算——steer、cola 观察到被折叠进运行中轮次的
  `turn/start`、以及 `/compact` 这样的命令都不消费它。明确拒绝（JSON-RPC
  错误）会保留它供重试；结果不明的提交（超时、响应丢失）会丢弃它，因为服务器
  可能已经接受；cola 重启同样会丢弃**活动线程**的待应用——它是内存状态——请
  重新用 `/model` 选择模型；若当时只有思考等级待应用，请用 `/think` 重新设置
  （只发 `/model` 不会恢复 `/think` 等级）。
- **`/think` 是同一个一次性窗口。** 在活动 Codex 线程上，思考等级被记录为
  下一条新消息的 `effort`（保留已有的待应用模型），不是每次 prompt 的覆盖；
  生效之后，后续消息不再携带 effort。`/think --reset` 清除待应用等级；换到
  不支持该等级的新模型时同样会清除。
- **`/status` 是这两个事实的文本视图。** 它打印「当前」（与模型卡片相同的
  effective-selection 阶梯）；活动 Codex 线程有待应用选择时打印「待应用」
  （显式 reset 为「清除思考等级」）；最后是一行会话摘要（会话、目录、agent、
  自动通过）。待建会话显示创建模型，标注「将在会话创建时生效」，没有「待应用」；
  OpenCode 只显示当前行，没有待应用行。
- **待建会话的选择是创建参数。** 第一条消息之前没有线程，所以选择就是
  `thread/start` 的 `model`——不带 `modelProvider`——回复说「将在会话创建时
  生效」——绝不是「待应用」。那里的 `/think` 也是同一个创建意图：在线程建立后随
  第一条新轮生效。两者都随会话存储，而不在 adapter 的一次性窗口里，所以重启
  会保留它们，直到第一条消息创建线程。
- **「模型」** 列出只与模型有关的来源：`model/list` 的内置目录
  （分组为「内置目录（全局，未校验）」——这些 id 不属于任何 provider，可以经
  任意一个运行）、配置顶层 `model`（配置默认），以及**当前 provider** 的
  `/models` 返回的 id。每个选项的值——以及手输提示——都写作
  `<provider>/<model>`，provider 是当前渠道：活动线程用线程自身的 provider，
  待建会话用配置的 `model_provider`，只有渠道无法判定时才退回中性的
  `codex/<id>`。点选只是记录，不会每条消息都发送：它只在下一个新消息的
  `turn/start.model` 中出现一次。
- **任何清单之外的 id 用文本输入。** `/model <provider>/<model>`——例如
  `/model opencode-go/deepseek-v4-pro`——把该模型记录到当前渠道上；中性的
  `/model codex/<id>` 不点名任何渠道，所以无论渠道是否已知都会被接受，由
  服务器解析真实 provider。Codex 对两者都不校验：只有内置目录
  的条目带显示名、上下文窗口与思考等级，所以拼错会在下一条消息上以 provider
  自身的报错出现。
- **`[profiles.*]` 不会被读取。** Codex 0.134+ 已不再读取它（`--profile` 会
  分层 `$CODEX_HOME/<name>.config.toml`），所以 cola 忽略该表：profile 既不
  增加模型行，也不提供 provider。

**`/models` 探测是尽力而为，它被拒绝也不算错误。** `GET <base_url>/models`
不属于 Responses API——`wire_api = "responses"` 并不保证它存在。cola 用各
`[model_providers.<id>]` 自己的 `experimental_bearer_token` 去问，每次探测
2 秒，并缓存结果：确定性的答案（鉴权被拒、没有 `/models` 端点、`env_key`、或
解析出的模型）缓存三分钟，**暂时性**失败（超时、网络错误）只缓存约 20 秒，
下次打开就会重试。只有当前 provider 的 id 会进入模型页——探测失败就一个都不加
——内置目录与配置默认始终在。卡片回调只从缓存作答，所以
第一次冷点击可能缺少探测到的 id，下一次打开时补齐。token 只出现在请求的 `Authorization`
头里：卡片、日志行与错误信息中都不会出现。

**Codex 一次只用一个 provider。** daemon 自己顶层的 `model_provider`（未设置时
为 `openai`）是它创建的线程唯一能运行的渠道：provider 不同的线程每次输入都会被
`ModelProviderMismatch` 拒绝（「This chat uses X, but your current provider is
Y」）。这就是卡片没有 provider 选择的原因——它能提供的永远只是进程已经在跑的
那个渠道。配置文件就是 daemon 自己的那一份——`$CODEX_HOME/config.toml`，默认
`~/.codex/config.toml`。换渠道是改该文件里的 `model_provider` 再重启 daemon，
绝不是一次 `/model`，而且 cola 从不写这个文件。

**provider 从不被选择。** `thread/start` 与 `thread/fork` 都不带
`modelProvider`，`turn/start` 没有 provider 字段，卡片上也没有任何行点名它。
`/new` 只把 `model` 交给 `thread/start`；`/fork` 是后续版本才提供的独立功能
（届时使用 `thread/fork`，带 `threadId` + 所选 `model`，不带 provider），
cola 目前没有 `/fork` 命令，输入它会被当成普通消息提交。因此：

- **点选只是一次模型变更。** 目录/默认引用，或当前 provider 自己 `/models`
  返回的行，都只记录并随下一个新消息生效——不 resume、不重新加载、不改动线程。
- **活动线程的 provider 不可变。** `/model` 选到不同 provider 时会被拒绝且
  **不发送任何请求**——没有 `turn/start`，也没有 `thread/resume`——并说明
  provider 是配置事实、点名配置修改与重启。它绝不会指向 `/new`：新会话跑的仍
  是同一个渠道。
- **中性的 `codex` 引用不是渠道。** `codex/<id>` 是渠道未知时 cola 记录的回退
  写法——一个共享的中性命名空间，永远不是真实 provider。因此
  `[model_providers.codex]` 不会贡献可选的渠道或探测分组。中性引用在渠道已知时
  也照样被接受：它不点名渠道，点选或手输都只按模型记录，由服务器决定真实
  provider，线程读回后当前行显示真实渠道。分类是纯字面的，因此目录点选从不
  读取你的配置。

手输的 `/model <provider>/<model>` 遵循同一规则：渠道可判定时，provider 必须
写当前渠道（否则拒绝，绝不静默改指），但中性的 `codex/<id>` 例外——它总是被
接受：不点名渠道，渠道未知时就用它，渠道已知时也依然有效。

### Codex 客户端上的 `/mode`

`/mode` 查看并修改**活动会话（Active Session）**上的两个服务器自有
**Thread Settings** 字段：`approvalPolicy`（`untrusted`、`on-request`、`never`）
与 `sandbox`（`read-only`、`workspace-write`、`danger-full-access`）。不带参数的
`/mode` 打开专用控制卡，显示当前值与每个可选取值各一个按钮；
`/mode <审批策略> [沙盒]` 使用同一套校验与确认门控。两者都只通过
`thread/settings/update` 发送发生变化的字段；已加载的线程级 `config` 覆盖
既不会发送也不会丢失，绝不回退到 `thread/resume` 覆盖。没有
`thread/settings/update` 的服务器在可读取时保持只读，并以点名不支持的消息
拒绝修改。

放宽到 `danger-full-access` 或 `approval_policy = never` 会先发一张明确确认卡，
写明改动与后果；关闭、取消或拒绝确认不会发送任何修改。收紧权限或恢复更安全
的取值（例如 `untrusted`、`on-request`、`read-only`、`workspace-write`）直接
生效。待建会话（Pending Session）永不被修改：`/mode` 不调用服务器，只回答
“仅适用于活动会话”，待建会话的第一条消息继续使用 `[clients.codex]` 的新线程
默认值。OpenCode（没有 Thread Settings 能力）回答不可用，也不显示模式界面。

## FAQ / 故障排查

**升级后机器人拒绝一切。** 全新或升级后的 cola 以未认领状态启动（ADR-0035）。在启动日志里找到认领码（`认领码`），从私聊发送 `/claim <code>`——一次即可。见[认领（默认私有）](#认领默认私有)。

**机器人看不到我的群消息。** 有两道门槛。第一，飞书只推送 @ 机器人的群消息——这是服务端的应用设置，cola 无法修复。第二，应用需要 `im:message.group_at_msg:readonly` 权限、订阅 `im.message.receive_v1`、一个**已发布**的版本，并且机器人必须是群成员（见[飞书应用配置](#飞书应用配置)）。机器人始终可以私聊（`im:message.p2p_msg:readonly`）。

**私聊能到达机器人，群消息却总是不能。** 应用缺少 `im:message.group_at_msg:readonly`，或群消息没有 @ 机器人。添加权限并重新发布。

**图片在提示词里显示为 `[图片]`。** cola 用 `im:message`（已在权限集中）下载图片。当机器人不是图片所在聊天的成员，或消息被标记为保密时，下载会失败——cola 会降级为占位符，而不是报错。

**`另一个 cola 实例（PID x）正在运行`** —— 另一个实例持有锁。用 `cola --replace` 接管，或在飞书里给旧实例发送 `/restart`。

**`/update` 失败并报权限错误。** 二进制位于 root 拥有的目录（如 `/usr/local/bin`）。重新安装到 `~/.local/bin`（见[安装](#安装)），或手动替换该二进制。

**`/model` 报告模型不存在。** 模型必须在 cola 连接的 OpenCode 服务器上可用（通常是共享服务器上的 `opencode/...` provider）。拿不准时，从配置里删掉 `[opencode] model`，让服务器使用自己的默认模型。

**cola 支持 OpenCode 2 吗？** 支持——OpenCode 1.18.x（V1）与 2.0.x（V2）都受支持，cola 会自动选择协议世代：无需任何配置，原地升级 OpenCode 也不需要改动 cola。每次附加/重连都会记录选择及其探测证据：

    Attached to OpenCode server at http://localhost:4096 — generation=v2 (probe: GET http://localhost:4096/api/info -> 200 application/json (V2 info envelope, version 2.0.18))

如果探测无法归类某台服务器（代理或特殊构建），用 `[opencode] generation = "v1"` 或 `"v2"` 强制指定。存储是共享的，V2 首次启动时会原地迁移它，因此升级会影响使用该存储的每个客户端；会话 id 保持不变，所以聊天↔会话映射会存活下来。

**我移动了 cola 二进制，自动启动坏了。** 重新运行 `cola autostart enable`——启动器在启用时会快照二进制路径。
<!-- ruleset verification commit -->
