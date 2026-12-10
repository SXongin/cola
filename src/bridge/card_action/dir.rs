//! The `/dir` picker's clicks: the Recent Directories card and its filesystem
//! browse sub-card (ADR-0025, ADR-0051, ADR-0078; ticket #1122).
//!
//! One registry entry, because the browse card multiplexes through the SAME
//! `action: "dir"` tag as the Recent Directories card, distinguished by
//! `view: "browse"` (ADR-0078) — the body keeps that split exactly as the
//! dispatch did. Recent Directories ops: `pick`, `topic` (+ `search`, `page`,
//! `browse`, `recent`); browse ops: `go`, `filter`, `restore`, `page`,
//! `show_hidden`, `pick`, `topic` (+ `recent` swapping back).
//!
//! `pick`/`topic` act on the directory you stand in and declare a Pending
//! Session (ADR-0041) or open a topic around one (ADR-0016); every pending
//! declaration and refresh rides the click's ONE `deadline` (ADR-0089), which
//! the dispatch derived — this module never mints one. The browse base path is
//! unchanged: a typed `path` wins over the payload's `dir`, and the current
//! project is the fallback when a name-only form submit lost both. Lazy-start
//! rules and the pitfall `card-inputs` layout are the card builders', untouched
//! here.

use std::sync::Arc;

use tokio::time::Instant;

use crate::bridge::card_action::VerbFuture;
use crate::bridge::core::SharedCore;
use crate::bridge::gone;
use crate::bridge::handler::{
    App, CARD_STORE_TIMEOUT, CardActionResult, build_dir_browse_card_for, card_before, declare_pending_dir,
    gone_directory_text, parse_show_hidden, reject_nested_topic, resolve_browse_dir, thread_key_from_value,
};
use crate::bridge::handles::GoneClean;
use crate::config::ThreadKey;
use crate::feishu::card::command::DirCleanData;
use crate::feishu::card::session::BrowseView;

/// The `/dir` card's callback: the Recent Directories ops, or — when the
/// payload says `view: "browse"` — the filesystem browse card's ops. Both ride
/// the click's one `deadline`.
pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a serde_json::Value,
    deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move { app.handle_dir_card_action(&app.core, value, deadline).await })
}

impl App {
    /// Rebuild the `/dir` Recent Directories card for a thread, narrowed by
    /// `keyword` and paged to `page` (ADR-0051, ADR-0052).
    async fn build_dir_card_for(
        self: &Arc<Self>,
        core: &Arc<SharedCore>,
        thread_key: &ThreadKey,
        keyword: &str,
        page: usize,
        deadline: tokio::time::Instant,
    ) -> serde_json::Value {
        let view = crate::feishu::card::command::dir_card_view(
            &core.command_handles(),
            thread_key,
            keyword,
            Some(deadline),
        )
        .await;
        crate::feishu::card::session::build_dir_card(
            thread_key,
            &view.dirs,
            view.current_dir.as_deref(),
            keyword,
            page,
            &view.gone,
            view.clean_available,
        )
    }

    /// Handle a `/dir` Recent Directories card button (ADR-0025): `op:
    /// "pick"` re-roots the thread into the picked directory by declaring a
    /// Pending Session there (the card form of `/dir <path>`, ADR-0041 — the
    /// first message materialises it); `op: "topic"` wraps a NEW session in a
    /// brand-new Feishu topic instead — the card equivalent of `/topic <dir>`.
    /// Clicking the current directory's `pick` is a no-op that just toasts.
    /// `op: "search"` rebuilds the card narrowed by the typed keyword at page
    /// 1 (ADR-0051); `op: "page"` flips to the payload's page. Every rebuild
    /// keeps the active keyword and page (ADR-0052) — a row action no longer
    /// resets the filter. Refreshes the card in place so the pending's
    /// directory shows as `当前`.
    async fn handle_dir_card_action(
        self: &Arc<Self>,
        core: &Arc<SharedCore>,
        value: &serde_json::Value,
        deadline: tokio::time::Instant,
    ) -> Option<CardActionResult> {
        // ADR-0078: the browse card multiplexes through the same `dir` action,
        // distinguished by `view: "browse"`, so one dispatch arm serves both.
        if value.get("view").and_then(|v| v.as_str()) == Some("browse") {
            return self.handle_dir_browse_action(core, value, deadline).await;
        }
        let op = value.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let thread_key = thread_key_from_value(value);
        // The card's stateless filter (ADR-0052): the active keyword and page
        // ride every button. A missing/garbage page reads as 1; the builder
        // clamps an out-of-range page to the last page.
        let keyword = value
            .get("keyword")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let page = value.get("page").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as usize;
        // The search submit and a page flip carry no directory, so they are
        // handled before the directory guard below (as are the browse swap and
        // the cleanup).
        if let Some(result) = self
            .dir_card_view_action(core, &thread_key, value, op, (&keyword, page), deadline)
            .await
        {
            return Some(result);
        }
        let directory = value
            .get("directory")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if directory.is_empty() {
            return Some(CardActionResult {
                card: None,
                toast: Some("无效操作".to_string()),
            });
        }
        // #864: a marked row's click re-stats before acting — the card's mark is
        // advisory, never the click's authority.
        if let Some(refusal) = self
            .refuse_gone_row(
                core,
                &thread_key,
                value,
                (op, &directory),
                (&keyword, page),
                deadline,
            )
            .await
        {
            return Some(refusal);
        }
        match op {
            "pick" => {
                // Pending-first (ADR-0041): 当前 is the pending's directory
                // when one exists, else the active session's. The equality rule
                // is the browse card's own ✅ 当前 rule (`command::same_dir`), so
                // the two pick surfaces agree on what "current" means.
                let current_dir = tokio::time::timeout_at(deadline, core.sessions.lock())
                    .await
                    .ok()
                    .and_then(|store| store.current_directory(&thread_key));
                if current_dir.is_some_and(|current| crate::bridge::command::same_dir(&current, &directory)) {
                    return Some(CardActionResult {
                        card: card_before(
                            deadline,
                            self.build_dir_card_for(core, &thread_key, &keyword, page, deadline),
                        )
                        .await,
                        toast: Some("已在当前目录".to_string()),
                    });
                }
                Some(
                    match declare_pending_dir(core, &thread_key, &directory, deadline).await {
                        Some(toast) => CardActionResult {
                            card: card_before(
                                deadline,
                                self.build_dir_card_for(core, &thread_key, &keyword, page, deadline),
                            )
                            .await,
                            toast: Some(toast),
                        },
                        None => CardActionResult {
                            card: None,
                            toast: Some(CARD_STORE_TIMEOUT.to_string()),
                        },
                    },
                )
            }
            "topic" => {
                // A topic can only be created from a non-topic message
                // (ADR-0006, ADR-0025): a `/dir` card opened inside a
                // never-bound topic — which may legally bind its single
                // session via `pick` — must not nest another topic. The guard
                // is location-based, so it also covers a topic that bound
                // itself via the row's left button on this same card. The
                // topic anchors on the card's own message (`open_message_id`,
                // threaded by `extract_card_action_value`), so fallback cards
                // can reply inside it (ADR-0016).
                let open_message_id = value.get("open_message_id").and_then(|v| v.as_str());
                match open_topic_from_card(core, &thread_key, open_message_id, directory).await {
                    Ok(display) => Some(CardActionResult {
                        card: Some(
                            self.build_dir_card_for(core, &thread_key, &keyword, page, deadline)
                                .await,
                        ),
                        toast: Some(format!("已建话题（{display}）——下一条消息创建会话")),
                    }),
                    Err(rejection) => Some(rejection),
                }
            }
            _ => Some(CardActionResult {
                card: None,
                toast: Some("无效操作".to_string()),
            }),
        }
    }

    /// #864: a `pick`/`topic` click whose directory is definitively gone
    /// answers #450's ending instead of declaring a Pending Session or opening
    /// a topic that could never materialise. `None` means the click may proceed.
    async fn refuse_gone_row(
        self: &Arc<Self>,
        core: &Arc<SharedCore>,
        thread_key: &ThreadKey,
        value: &serde_json::Value,
        row: (&str, &str),
        filter: (&str, usize),
        deadline: tokio::time::Instant,
    ) -> Option<CardActionResult> {
        let (op, directory) = row;
        if !matches!(op, "pick" | "topic") {
            return None;
        }
        // Bound every read in this guard by the click's deadline (ADR-0089). A
        // read that resumes late is not evidence the directory is live, and a
        // `topic` click has no further deadline: refuse rather than let it run.
        let sessions = core.command_handles().flow.sessions;
        match tokio::time::timeout_at(deadline, sessions.gone_checks_enabled()).await {
            Ok(true) => {}
            Ok(false) => return None,
            Err(_) => return Some(store_timeout()),
        }
        if tokio::time::Instant::now() >= deadline {
            return Some(store_timeout());
        }
        match gone::is_gone_within(directory, deadline).await {
            // A directory that can be checked and is live lets the click run.
            Some(false) => return None,
            Some(true) => {}
            // Unknown (deadline, no worker slot, join failure) is never live: a
            // `topic` click has no later deadline, so it must refuse.
            None => return Some(store_timeout()),
        }
        let (keyword, page) = filter;
        // The full ending is a text reply, as on the prompt path (#450): a toast
        // is too short for it. It rides the click's deadline like every other
        // callback read/write; a stalled Feishu call must not outlive the ack.
        if let Some(open_message_id) = value.get("open_message_id").and_then(|v| v.as_str()) {
            match tokio::time::timeout_at(
                deadline,
                core.command_handles()
                    .flow
                    .platform
                    .reply_text(open_message_id, &gone_directory_text(directory)),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    tracing::warn!("could not send the gone-directory ending: {error}");
                }
                Err(_) => {
                    tracing::warn!("the gone-directory ending did not fit the click budget");
                }
            }
        }
        Some(CardActionResult {
            card: card_before(
                deadline,
                self.build_dir_card_for(core, thread_key, keyword, page, deadline),
            )
            .await,
            toast: Some("目录已不存在".to_string()),
        })
    }

    /// The Recent Directories ops that need no `directory` (#864): a search or
    /// page rebuild, the browse swap, the cleanup. `None` when `op` is a row
    /// action the caller handles below.
    async fn dir_card_view_action(
        self: &Arc<Self>,
        core: &Arc<SharedCore>,
        thread_key: &ThreadKey,
        value: &serde_json::Value,
        op: &str,
        filter: (&str, usize),
        deadline: tokio::time::Instant,
    ) -> Option<CardActionResult> {
        let (keyword, page) = filter;
        let card = |card| {
            Some(CardActionResult {
                card: Some(card),
                toast: None,
            })
        };
        match op {
            // A search always lands on page 1; a flip rebuilds the payload's.
            "search" => card(
                self.build_dir_card_for(core, thread_key, keyword, 1, deadline)
                    .await,
            ),
            "page" => card(
                self.build_dir_card_for(core, thread_key, keyword, page, deadline)
                    .await,
            ),
            // ADR-0078: 浏览目录 opens the filesystem browse card in place.
            "browse" => card(self.build_dir_browse_for_start(core, thread_key).await),
            // ADR-0078: ← 最近目录 swaps back in place, keeping the filter/page
            // the cleanup's terminal card carried (#864).
            "recent" => card(
                self.build_dir_card_for(core, thread_key, keyword, page, deadline)
                    .await,
            ),
            "clean" | "clean_confirm" | "clean_cancel" => Some(
                self.dir_clean_action(core, thread_key, value, op, filter, deadline)
                    .await,
            ),
            _ => None,
        }
    }

    /// The cleanup's three ops (#864): open the confirmation, confirm the
    /// all-or-nothing removal, or cancel with no store write.
    async fn dir_clean_action(
        self: &Arc<Self>,
        core: &Arc<SharedCore>,
        thread_key: &ThreadKey,
        value: &serde_json::Value,
        op: &str,
        filter: (&str, usize),
        deadline: tokio::time::Instant,
    ) -> CardActionResult {
        let (keyword, page) = filter;
        // The confirmation's own page (ADR-0052); the Recent Directories
        // filter's `page` rides separately for the return button.
        let clean_page = value
            .get("clean_page")
            .and_then(|v| v.as_u64())
            .unwrap_or(1)
            .max(1) as usize;
        match op {
            "clean" => {
                self.dir_clean_card_for(core, thread_key, keyword, page, clean_page, deadline)
                    .await
            }
            "clean_confirm" => {
                self.dir_clean_confirm(core, thread_key, value, keyword, page, deadline)
                    .await
            }
            _ => CardActionResult {
                card: Some(crate::feishu::card::dir_clean::build_dir_clean_result_card(
                    thread_key,
                    "已取消，未做任何修改。",
                    &[],
                    false,
                    false,
                    keyword,
                    page,
                )),
                toast: None,
            },
        }
    }

    /// Open the cleanup's confirmation card (#864): exactly the store mappings
    /// and Pendings under a Gone Directory, or a toast when there are none /
    /// the sweep could not finish in the click's budget.
    async fn dir_clean_card_for(
        self: &Arc<Self>,
        core: &Arc<SharedCore>,
        thread_key: &ThreadKey,
        keyword: &str,
        page: usize,
        clean_page: usize,
        deadline: tokio::time::Instant,
    ) -> CardActionResult {
        match crate::feishu::card::command::dir_clean_data(&core.command_handles(), thread_key, deadline)
            .await
        {
            DirCleanData::Ready { rows, directories } => {
                let set: std::collections::BTreeSet<String> = directories.iter().cloned().collect();
                CardActionResult {
                    card: Some(crate::feishu::card::dir_clean::build_dir_clean_card(
                        thread_key,
                        &rows,
                        directories.len(),
                        crate::bridge::gone::set_digest(&set),
                        keyword,
                        page,
                        clean_page,
                    )),
                    toast: None,
                }
            }
            DirCleanData::Nothing => CardActionResult {
                card: None,
                toast: Some("没有需要清理的项".to_string()),
            },
            DirCleanData::TimedOut => CardActionResult {
                card: None,
                toast: Some(CARD_STORE_TIMEOUT.to_string()),
            },
        }
    }

    /// Confirm the cleanup (#864): recompute the affected set under the store
    /// lock, re-stat it, drop the directories that came back, then remove the
    /// rest in ONE mutation and one deferred write. The deadline is hard before
    /// that mutation; a miss refuses the click with nothing changed.
    async fn dir_clean_confirm(
        self: &Arc<Self>,
        core: &Arc<SharedCore>,
        thread_key: &ThreadKey,
        value: &serde_json::Value,
        keyword: &str,
        page: usize,
        deadline: tokio::time::Instant,
    ) -> CardActionResult {
        // Claim the handler under the same lock the stop drain sets `stopping`
        // in: a click that starts after the drain has begun is refused (nothing
        // mutated), and one that starts before is counted from its first read
        // through the registered (or inline) post-write pass.
        let _op = {
            let state = core.cleanup_tasks.lock().await;
            if state.stopping {
                return CardActionResult {
                    card: None,
                    toast: Some("⚠️ 服务正在停止，本次操作未执行。".to_string()),
                };
            }
            state.ops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            CleanupOp(Arc::clone(&state.ops))
        };
        // The card carries no paths, only the count it showed (ADR-0130): the
        // set is recomputed under the store lock, so the payload cannot grow
        // with the store and a stale card can never name a record the store no
        // longer holds.
        let expected = value
            .get("expected_dirs")
            .and_then(|value| value.as_u64())
            .unwrap_or_default() as usize;
        let expected_digest = value.get("dirs_digest").and_then(|value| value.as_u64());
        let sessions = core.command_handles().flow.sessions;
        let Ok(candidates) = tokio::time::timeout_at(deadline, sessions.gone_candidates()).await else {
            return store_timeout();
        };
        if candidates.is_empty() {
            return status_card(thread_key, "没有需要清理的项", expected > 0, keyword, page);
        }
        // Re-stat: only the directories that are STILL gone may be removed. A
        // sweep that cannot finish is not evidence either way, so it refuses
        // the click (ADR-0089's hard pre-mutation deadline).
        let Some(still_gone) = gone::sweep_within(candidates, deadline).await else {
            return store_timeout();
        };
        // The set's digest catches a same-size swap too (A recovered while C
        // became gone), not just a count difference. A card from before the
        // digest falls back to the count.
        let changed = match expected_digest {
            Some(digest) => crate::bridge::gone::set_digest(&still_gone) != digest,
            None => expected != still_gone.len(),
        };
        if still_gone.is_empty() {
            return status_card(thread_key, "没有需要清理的项", changed, keyword, page);
        }
        // Collect every affected mapping's waiting card BEFORE the removal: a
        // stop that lands after the store write can then never strand one. A
        // collect PATCH the click budget cuts does not refuse the confirmed
        // removal (the card state is already collected); the post-write pass
        // flushes that card, so the visible card matches the removed mapping.
        // Only a collect that actually changed a card state may proceed past a
        // spent click budget: a read that never answered changed nothing and
        // refuses here (the amended #864 acceptance).
        let collected_pre = match collect_gone_cards(core, &still_gone, deadline).await {
            GoneCollect::TimedOut => return store_timeout(),
            GoneCollect::Done => Vec::new(),
            GoneCollect::Cut(attempted) if attempted.is_empty() => return store_timeout(),
            GoneCollect::Cut(attempted) => attempted,
        };
        let store_deadline = tokio::time::Instant::now() + crate::bridge::handler::CARD_STORE_BUDGET;
        match core
            .command_handles()
            .flow
            .unmap_gone(&still_gone, store_deadline)
            .await
        {
            Ok(Some(GoneClean::Removed {
                entries,
                pendings,
                saved,
            })) => {
                let mut directories: Vec<String> = Vec::new();
                for directory in entries
                    .iter()
                    .map(|entry| entry.directory.as_str())
                    .chain(pendings.iter().map(|pending| pending.directory.as_str()))
                {
                    if !directories.iter().any(|seen| seen == directory) {
                        directories.push(directory.to_string());
                    }
                }
                let lead = format!("已清理 {} 条映射、{} 个 Pending。", entries.len(), pendings.len());
                // The collect/release/cover work is best-effort and slow (each
                // release has its own bound); run it after the ack so it never
                // drops the terminal card, but register it for the stop drain.
                finish_gone_after_ack(core, entries, pendings, collected_pre).await;
                CardActionResult {
                    card: Some(crate::feishu::card::dir_clean::build_dir_clean_result_card(
                        thread_key,
                        &lead,
                        &directories,
                        changed,
                        !saved,
                        keyword,
                        page,
                    )),
                    toast: None,
                }
            }
            Ok(Some(GoneClean::Nothing)) => {
                status_card(thread_key, "没有需要清理的项", changed, keyword, page)
            }
            Ok(None) => CardActionResult {
                card: None,
                toast: Some(CARD_STORE_TIMEOUT.to_string()),
            },
            Err(error) => {
                tracing::warn!("gone-directory cleanup failed: {error}");
                CardActionResult {
                    card: None,
                    toast: Some("清理失败，请重试".to_string()),
                }
            }
        }
    }

    /// Open the `/dir` browse card (ADR-0078) at the conversation's current
    /// project directory.
    async fn build_dir_browse_for_start(
        self: &Arc<Self>,
        core: &Arc<SharedCore>,
        thread_key: &ThreadKey,
    ) -> serde_json::Value {
        let start = core.command_handles().current_project_directory(thread_key).await;
        self.build_dir_browse_for(
            core,
            thread_key,
            BrowseView {
                dir: &start,
                show_hidden: false,
                keyword: "",
                page: 1,
            },
        )
        .await
    }

    /// Rebuild the `/dir` browse card (ADR-0078) for `view.dir`, clamping a
    /// vanished path to its nearest existing ancestor and marking the
    /// conversation's current directory.
    pub(crate) async fn build_dir_browse_for(
        self: &Arc<Self>,
        core: &Arc<SharedCore>,
        thread_key: &ThreadKey,
        view: BrowseView<'_>,
    ) -> serde_json::Value {
        let sessions = core.command_handles().flow.sessions;
        build_dir_browse_card_for(&sessions, thread_key, view).await
    }

    /// Handle a `/dir` browse-card click (ADR-0078). `go` drills down (a child
    /// row, a breadcrumb hop, or the form's typed path); `pick`/`topic` act on
    /// the directory you stand in (or the typed path), mirroring the Recent
    /// Directories card's two ops; `filter`/`page`/`show_hidden` rebuild the
    /// view; `restore` rebuilds it untouched (a viewer's 「← 返回目录」);
    /// `recent` swaps back to the Recent Directories card. A typed path
    /// wins over the payload's `dir`, and the current project is the fallback
    /// when a name-only form submit lost the dir.
    async fn handle_dir_browse_action(
        self: &Arc<Self>,
        core: &Arc<SharedCore>,
        value: &serde_json::Value,
        deadline: tokio::time::Instant,
    ) -> Option<CardActionResult> {
        let op = value.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let thread_key = thread_key_from_value(value);
        let show_hidden = parse_show_hidden(value);
        let keyword = value
            .get("keyword")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let page = value.get("page").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as usize;
        let dir = value
            .get("dir")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let path = value
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        // The typed path wins over the payload's dir on 前往/选择; a name-only
        // submit of 过滤 lost both, so it falls back to the current project.
        let target = if !path.is_empty() {
            path
        } else if !dir.is_empty() {
            dir
        } else {
            core.command_handles()
                .current_project_directory(&thread_key)
                .await
        };
        let base = BrowseView {
            dir: &target,
            show_hidden,
            keyword: &keyword,
            page,
        };
        match op {
            "go" => Some(CardActionResult {
                card: Some(
                    self.build_dir_browse_for(
                        core,
                        &thread_key,
                        BrowseView {
                            keyword: "",
                            page: 1,
                            ..base
                        },
                    )
                    .await,
                ),
                toast: None,
            }),
            "filter" => Some(CardActionResult {
                card: Some(
                    self.build_dir_browse_for(core, &thread_key, BrowseView { page: 1, ..base })
                        .await,
                ),
                toast: None,
            }),
            // ADR-0083 §3: a File Viewer's 「← 返回目录」 restores the listing
            // it was opened from — a pure rebuild of the payload's own state
            // (directory, filter, hidden toggle, page), so `base` is used
            // verbatim. `go` cannot serve it: a drill-down deliberately clears
            // the filter and returns to page 1.
            "restore" => Some(CardActionResult {
                card: Some(self.build_dir_browse_for(core, &thread_key, base).await),
                toast: None,
            }),
            "page" => Some(CardActionResult {
                card: Some(self.build_dir_browse_for(core, &thread_key, base).await),
                toast: None,
            }),
            "show_hidden" => Some(CardActionResult {
                card: Some(
                    self.build_dir_browse_for(
                        core,
                        &thread_key,
                        BrowseView {
                            show_hidden: !base.show_hidden,
                            page: 1,
                            ..base
                        },
                    )
                    .await,
                ),
                toast: None,
            }),
            "pick" => self.browse_pick(core, &thread_key, base, deadline).await,
            "topic" => {
                let Some(directory) = resolve_browse_dir(&target) else {
                    return Some(CardActionResult {
                        card: None,
                        toast: Some(format!("目录不存在：{target}")),
                    });
                };
                let open_message_id = value.get("open_message_id").and_then(|v| v.as_str());
                match open_topic_from_card(core, &thread_key, open_message_id, directory.clone()).await {
                    Ok(display) => Some(CardActionResult {
                        card: Some(
                            self.build_dir_browse_for(
                                core,
                                &thread_key,
                                BrowseView {
                                    dir: &directory,
                                    ..base
                                },
                            )
                            .await,
                        ),
                        toast: Some(format!("已建话题（{display}）——下一条消息创建会话")),
                    }),
                    Err(rejection) => Some(rejection),
                }
            }
            _ => Some(CardActionResult {
                card: None,
                toast: Some("无效操作".to_string()),
            }),
        }
    }

    /// The browse card's 选择: declare a Pending Session in `view.dir` (Lazy
    /// Session Creation, ADR-0041) — the card form of `/dir <path>`. A target
    /// that is not a directory is refused with a toast instead.
    async fn browse_pick(
        self: &Arc<Self>,
        core: &Arc<SharedCore>,
        thread_key: &ThreadKey,
        view: BrowseView<'_>,
        deadline: tokio::time::Instant,
    ) -> Option<CardActionResult> {
        // The whole click shares ONE deadline (ADR-0089), started by
        // `handle_card_action`: the topic guard's read, the current-directory
        // read, the pending write and the refresh below all ride it, so a click
        // can never commit a pending after Feishu has stopped listening.
        // ADR-0007: a bound topic owns exactly one session. `/dir` and the
        // `/dir` card are refused there at command entry
        // (`Command::topic_rejection`), but `/cat <directory>` legitimately
        // renders the same browse card inside a topic (a read surface, never
        // gated — spec #669 story 41). Its 选择/切换到这里 must therefore
        // refuse the same way here, or a click would supersede the topic's
        // session through the pending declaration below.
        if thread_key.thread_id != thread_key.chat_id {
            match tokio::time::timeout_at(deadline, core.sessions.lock()).await {
                Ok(store) if store.get_active(thread_key).is_some() => {
                    return Some(CardActionResult {
                        card: None,
                        toast: Some(crate::bridge::command::TOPIC_SELECTION_REJECTION.to_string()),
                    });
                }
                // A guard that cannot answer in time also refuses: the topic's
                // one-session rule must not be bypassed by a slow store.
                Err(_) => {
                    return Some(CardActionResult {
                        card: None,
                        toast: Some(CARD_STORE_TIMEOUT.to_string()),
                    });
                }
                Ok(_) => {}
            }
        }
        // Resolving the target is filesystem work (`canonicalize` + `is_dir`),
        // and a synchronous call blocks the executor thread where no deadline
        // can reach it — so it runs on the blocking pool, bounded by the click's
        // deadline. Past that, the click refuses like any other overrun.
        let target = view.dir.to_string();
        let resolution = tokio::time::timeout_at(
            deadline,
            tokio::task::spawn_blocking(move || resolve_browse_dir(&target)),
        )
        .await;
        let directory = match resolution {
            Ok(Ok(Some(directory))) => directory,
            // The scan itself failed (a join error): report the path as
            // unusable, exactly as an absent directory reads.
            Ok(Err(_)) | Ok(Ok(None)) => {
                return Some(CardActionResult {
                    card: None,
                    toast: Some(format!("目录不存在：{}", view.dir)),
                });
            }
            Err(_) => {
                return Some(CardActionResult {
                    card: None,
                    toast: Some(CARD_STORE_TIMEOUT.to_string()),
                });
            }
        };
        // Pending-first (ADR-0041): 当前 is the pending's directory when one
        // exists, else the active session's. The comparison is the SAME one the
        // card's ✅ 当前 mark uses (`command::same_dir`), so a directory the card
        // marks current is never re-declared by a click.
        let current_dir = tokio::time::timeout_at(deadline, core.sessions.lock())
            .await
            .ok()
            .and_then(|store| store.current_directory(thread_key));
        let settled = BrowseView {
            dir: &directory,
            ..view
        };
        if current_dir.is_some_and(|current| crate::bridge::command::same_dir(&current, &directory)) {
            return Some(CardActionResult {
                card: card_before(deadline, self.build_dir_browse_for(core, thread_key, settled)).await,
                toast: Some("已在当前目录".to_string()),
            });
        }
        Some(
            match declare_pending_dir(core, thread_key, &directory, deadline).await {
                Some(toast) => CardActionResult {
                    card: card_before(deadline, self.build_dir_browse_for(core, thread_key, settled)).await,
                    toast: Some(toast),
                },
                None => CardActionResult {
                    card: None,
                    toast: Some(CARD_STORE_TIMEOUT.to_string()),
                },
            },
        )
    }
}

/// Marks a cleanup click handler in flight for the stop drain (#864), from the
/// confirm's entry through its post-write pass. A Drop guard, so a cancelled or
/// panicked handler cannot leave the drain waiting on a phantom.
struct CleanupOp(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for CleanupOp {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Run the cleanup's post-write pass after the ack (#864): spawn it and register
/// the handle for the stop drain, or — once a stop request has begun — run it
/// inline, because a spawn would land in the shutdown window the drain has
/// already passed.
async fn finish_gone_after_ack(
    core: &Arc<SharedCore>,
    entries: Vec<crate::config::SessionEntry>,
    pendings: Vec<crate::bridge::session::PendingEntry>,
    force_flush: Vec<String>,
) {
    let mut state = core.cleanup_tasks.lock().await;
    if state.stopping {
        drop(state);
        core.command_handles()
            .flow
            .finish_gone(entries, pendings, force_flush)
            .await;
        return;
    }
    state.tasks.retain(|task| !task.is_finished());
    let post = Arc::clone(core);
    let handle = tokio::spawn(async move {
        post.command_handles()
            .flow
            .finish_gone(entries, pendings, force_flush)
            .await;
    });
    state.tasks.push(handle);
}

/// What a pre-removal collect pass did (#864).
enum GoneCollect {
    /// Every card was collected inside the click budget.
    Done,
    /// The loop was cut; these cards' state may already have changed and need
    /// the post-write flush.
    Cut(Vec<String>),
    /// The records could not even be read inside the budget: no card state
    /// changed, so the caller must refuse rather than grant a fresh budget.
    TimedOut,
}

/// Collect every affected mapping's waiting card before the removal (#864).
async fn collect_gone_cards(
    core: &Arc<SharedCore>,
    still_gone: &std::collections::BTreeSet<String>,
    deadline: tokio::time::Instant,
) -> GoneCollect {
    let sessions = core.command_handles().flow.sessions;
    let Ok((to_collect, _)) = tokio::time::timeout_at(deadline, sessions.gone_records(still_gone)).await
    else {
        return GoneCollect::TimedOut;
    };
    let cards = core.command_handles().flow.cards;
    let mut attempted = Vec::new();
    let completed = tokio::time::timeout_at(deadline, async {
        for entry in &to_collect {
            // Record before the call: a collect cut mid-flush must still be
            // flushed by the post-write pass (the state change happened first).
            attempted.push(entry.session_id.clone());
            crate::bridge::turn::Turn::collect_waiting(
                &cards,
                &entry.session_id,
                crate::bridge::turn::CollectReason::SwitchedAway,
            )
            .await;
        }
    })
    .await
    .is_ok();
    if completed {
        GoneCollect::Done
    } else {
        GoneCollect::Cut(attempted)
    }
}

/// The store-deadline refusal a click answers when a read could not finish
/// inside its budget.
fn store_timeout() -> CardActionResult {
    CardActionResult {
        card: None,
        toast: Some(CARD_STORE_TIMEOUT.to_string()),
    }
}

/// The cleanup's terminal card when nothing was removed (#864): still a
/// terminal state, so a repaint cannot leave the confirmation buttons live.
fn status_card(
    thread_key: &ThreadKey,
    lead: &str,
    changed: bool,
    keyword: &str,
    page: usize,
) -> CardActionResult {
    CardActionResult {
        card: Some(crate::feishu::card::dir_clean::build_dir_clean_result_card(
            thread_key,
            lead,
            &[],
            changed,
            false,
            keyword,
            page,
        )),
        toast: None,
    }
}

/// Open a NEW topic for `directory`, anchored on the card's own message
/// (`open_message_id`) — the shared body of the `/dir` and browse cards' 建话题
/// (ADR-0016, ADR-0025). `Ok(display)` carries the directory basename for the
/// success toast; `Err(result)` is the exact refusal to return as-is.
async fn open_topic_from_card(
    core: &Arc<SharedCore>,
    thread_key: &ThreadKey,
    open_message_id: Option<&str>,
    directory: String,
) -> std::result::Result<String, CardActionResult> {
    if let Some(rejection) = reject_nested_topic(thread_key) {
        return Err(rejection);
    }
    let Some(open_message_id) = open_message_id else {
        return Err(CardActionResult {
            card: None,
            toast: Some("无法创建话题（缺少卡片消息引用）".to_string()),
        });
    };
    // Creation title policy (ADR-0007): unnamed, like `/topic <dir>`; the cover
    // shows the directory basename until the server auto-generates a title.
    let display = crate::bridge::display::dir_basename(&directory);
    match crate::bridge::topic::open_topic(
        &core.topic_handles(),
        &thread_key.chat_id,
        open_message_id,
        crate::bridge::topic::TopicOpening::Fresh {
            directory,
            name: None,
            worktree: None,
        },
    )
    .await
    {
        Ok(_opened) => Ok(display),
        Err(crate::bridge::topic::OpenTopicError::NoThreadId) => Err(CardActionResult {
            card: None,
            toast: Some(
                "当前会话不支持创建话题（未返回 thread_id）。请改用 `/dir <目录>` 或在飞书里手动创建话题。"
                    .to_string(),
            ),
        }),
        Err(crate::bridge::topic::OpenTopicError::Failed(e)) => {
            tracing::warn!("dir card topic: create topic failed: {}", e);
            Err(CardActionResult {
                card: None,
                toast: Some("创建话题失败".to_string()),
            })
        }
    }
}
