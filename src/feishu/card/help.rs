use serde_json::json;

use super::shell::card_shell;

/// The `/help` reference card: a pure command manual grouped by 会话 / 操作 /
/// 运维, one line per command with a short description. No buttons — reading is
/// its only job (previously the "试试"/"看卡" buttons made it an execution
/// launcher, which mixed concerns and was hard to keep consistent). Detail for a
/// single command stays text via `/help <command>`.
fn command_groups() -> &'static [(&'static str, &'static [(&'static str, &'static str)])] {
    &[
        (
            "📂 会话",
            &[
                ("/new [名字]", "在当前项目声明新建会话（下一条消息创建）"),
                (
                    "/dir [路径] [名字]",
                    "声明在新目录开会话（下一条消息创建；无参弹最近目录卡片，卡片上可进入 📁 浏览目录）",
                ),
                (
                    "/topic --worktree [--name <标题>] [--branch <分支>] [--base <ref>]",
                    "打开话题，第一条消息创建新检出并在其中开始会话（分支可带 feat/ 等前缀；目录取最后一段）",
                ),
                (
                    "/new --worktree [--name <标题>] [--branch <分支>] [--base <ref>]",
                    "同上，用在当前对话",
                ),
                (
                    "/worktree",
                    "查看待建检出意图（目标 · 分支 · base @ sha）；--branch / --base 可改；已有检出用 /run git worktree list",
                ),
                (
                    "/cat <路径>",
                    "查看宿主机上的文件（相对路径按当前会话目录解析；目录则打开浏览卡）",
                ),
                ("/switch [关键字]", "会话卡片，或按名称/目录/ID 切换（含 forget）"),
                ("/sub [list [关键字]]", "本会话的子会话（只读，含运行状态）"),
                (
                    "/sub attach <ID|标题> [--force]",
                    "接管本会话的一个直接子会话到当前聊天",
                ),
                (
                    "/topic [目录] [名字]",
                    "新话题（下一条消息在该目录创建会话；无参用当前项目目录）",
                ),
                ("/topic --adopt <关键字> [--force]", "围绕已有会话开话题"),
                ("/name <名字>", "重命名当前会话（待创建时作为创建标题）"),
            ],
        ),
        (
            "⚙️ 操作",
            &[
                (
                    "/diff [--base <ref>]",
                    "发送仓库 review：当前分支相对 base 的改动（单个 HTML 文件）",
                ),
                (
                    "/run [--timeout <n>[smh]] [--] <命令>",
                    "在宿主机上执行一条命令并回复终端卡片（也可用 `!命令` 开头直接发）",
                ),
                ("/agent <名字>", "切换 agent（下条消息生效）"),
                ("/model <提供方/模型>", "切换模型（下条消息生效）"),
                ("/settings", "其余会话配置项（不含 model/mode/thought_level）"),
                ("/mode [值]", "查看/修改会话模式（Codex 审批/沙盒；ACP mode）"),
                (
                    "/think [等级]",
                    "设置/清除思考等级（模型变体或 ACP thought_level）",
                ),
                (
                    "#<技能ID>",
                    "加载一个 OpenCode 技能进本条消息的提示词（如 #implement-spec 644；可写多个）",
                ),
                ("/skill", "技能选择卡片：列出全部已注册技能"),
                ("/autoaccept [on|off]", "查看或切换自动授权"),
                ("/stop", "中断当前执行"),
                (
                    "/background",
                    "把前台阻塞的 shell/subagent 转入后台：继续运行，本回合不再等待",
                ),
                ("/compact", "压缩上下文"),
                (
                    "/card",
                    "把实时卡片拉回最新位置；没有渲染中的轮次时读取一次当前会话（状态、待处理数量、最近对话）",
                ),
                (
                    "/mcp",
                    "只读：当前目录的 MCP 服务器状态与待处理的 Location Form，可重新打开被「稍后」的表单",
                ),
            ],
        ),
        (
            "🛠 运维",
            &[
                ("/help [命令]", "全部命令，或单命令详情"),
                ("/restart", "重启 cola"),
                ("/restart-runtime", "重启当前 runtime（自有或 V2 托管服务）"),
                (
                    "/client [id]",
                    "切换当前活动的 Agent Client（无参弹选择卡片；写配置并重启 cola，不是重启 runtime）",
                ),
                ("/update", "检查并应用自更新"),
                (
                    "/version",
                    "显示 cola 版本与构建来源（release / crates.io / dev 构建）",
                ),
            ],
        ),
    ]
}

pub fn build_help_card() -> serde_json::Value {
    let groups = command_groups();
    let mut elements: Vec<serde_json::Value> = Vec::new();
    for (title, rows) in groups {
        elements.push(json!({ "tag": "markdown", "content": format!("**{title}**") }));
        for (cmd, desc) in *rows {
            elements.push(json!({
                "tag": "markdown",
                "content": format!("`{cmd}` · {desc}"),
            }));
        }
    }
    elements.push(json!({
        "tag": "markdown",
        "content": "详细用法发 `/help <命令>`，如 `/help switch`。群话题规则见首次引导。",
    }));
    card_shell("📖 cola 命令", "blue", elements)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `/help` card is a pure command manual: every command appears with a
    /// description, and there are NO buttons (no "试试"/"看卡", no `button`
    /// elements) — reading is its only job.
    #[test]
    fn help_card_is_a_buttonless_command_manual() {
        let card = build_help_card();
        let text = card.to_string();
        // Every top-level command is listed once.
        for cmd in [
            "/new",
            "/dir",
            "/worktree",
            "/cat",
            "/diff",
            "/run",
            "/switch",
            "/sub",
            "/topic",
            "/name",
            "/agent",
            "/model",
            "/settings",
            "/mode",
            "/skill",
            "/autoaccept",
            "/stop",
            "/background",
            "/compact",
            "/card",
            "/mcp",
            "/help",
            "/restart",
            "/restart-runtime",
            "/client",
            "/update",
            "/version",
        ] {
            assert!(text.contains(cmd), "missing command {cmd} in help card: {text}");
        }
        assert!(
            text.contains("选择卡片"),
            "the help card describes the bare /client selector card: {text}"
        );
        // Pure reference: no execution/preview buttons anywhere.
        assert!(
            !text.contains("试试") && !text.contains("看卡"),
            "help card must be buttonless: {text}"
        );
        assert!(
            !text.contains("\"tag\":\"button\"") && !text.contains("\"tag\": \"button\""),
            "help card must not embed buttons: {text}"
        );
    }

    /// The `/help` card must stay schema-V2-compatible: the `note` element is
    /// no longer supported (Feishu rejects the card with ErrCode 200861), which
    /// silently killed `/help` (the 400 only landed in the log). The footer hint
    /// renders as `markdown` instead.
    #[test]
    fn help_card_has_no_schema_v2_unsupported_note() {
        let card = build_help_card();
        let text = card.to_string();
        assert!(
            !text.contains("\"tag\":\"note\"") && !text.contains("\"tag\": \"note\""),
            "help card must not use the schema-V2-unsupported note element: {text}"
        );
    }
}
