//! Skills — loading OpenCode skills into the prompt (spec #652, tickets
//! #654/#656; the `#<id>` form, spec #662). The Bridge parses the invocation,
//! resolves the skill ids against a single generation-neutral list read, and
//! submits the whole original message text verbatim with the neutral
//! [`PromptSkill`] attachment. Which generation carries that attachment — V2's
//! structured `skills` array or V1's text instruction — is the Generation
//! Strategy's business (#653), so the Bridge is asserted here through the mock
//! Backend's recorded prompt calls: identical on either generation.
//!
//! A user who does not know an id is not stuck: a bare `/skill` (or a typed id
//! that resolves to nothing) shows the picker card source-listed from the same
//! read, and a tap on a row re-enters this same pipeline as `#<id>`. The `#<id>`
//! message form has no picker of its own: an id that resolves nothing is
//! ordinary prose and the message just submits as a plain prompt.

use crate::backend::{PromptSkill, SkillInfo};
use crate::bridge::test_support::*;
use crate::feishu::card::element;
use std::sync::Arc;

/// The registered skills the standard fixture serves: `implement-spec` with a
/// description, `foreman` without one, and a hidden user-invoked skill. The
/// canonical `name` is deliberately distinct from the `id`, so a test proves
/// the Bridge attaches the resolved entry, not the raw token.
fn fixture_skills() -> Vec<SkillInfo> {
    vec![
        SkillInfo {
            id: "implement-spec".into(),
            name: "Implement Spec".into(),
            description: Some("Drive a spec to shipped code.".into()),
            content: Some("# Implement Spec\n\nDrive it.".into()),
        },
        SkillInfo {
            id: "foreman".into(),
            name: "Foreman".into(),
            description: None,
            content: Some("# Foreman\n\nRun the batch.".into()),
        },
        SkillInfo {
            id: "hidden-tool".into(),
            name: "Hidden Tool".into(),
            description: Some("Never advertised to the model.".into()),
            content: None,
        },
    ]
}

/// The canonical attachment a typed id resolves to.
fn resolved(id: &str) -> PromptSkill {
    let skill = fixture_skills()
        .into_iter()
        .find(|s| s.id == id)
        .expect("the fixture lists this id");
    PromptSkill {
        id: skill.id,
        name: skill.name,
    }
}

/// The `/skill` tests' fixture: a MockBackend-backed app plus the two prompt
/// recorders a skill assertion reads. Holds the working-dir and config-dir
/// guards so both outlive the app.
struct SkillFixture {
    _work_dir: tempfile::TempDir,
    _config_dir: tempfile::TempDir,
    app: Arc<App>,
    platform: Arc<RecordingPlatform>,
    prompt_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    prompt_skills: Arc<tokio::sync::Mutex<Vec<Vec<PromptSkill>>>>,
    list_skills_calls: Arc<std::sync::atomic::AtomicUsize>,
    list_skills_directories: Arc<tokio::sync::Mutex<Vec<Option<String>>>>,
}

impl SkillFixture {
    /// The standard fixture: the registered skills above.
    async fn build() -> Self {
        Self::with_skills(fixture_skills()).await
    }

    async fn with_skills(skills: Vec<SkillInfo>) -> Self {
        let mut backend = MockBackend::new(realistic_parts());
        backend.with_skills(skills);
        Self::with(backend).await
    }

    async fn with(backend: MockBackend) -> Self {
        Self::with_policy(backend, crate::config::ServerStartPolicy::Auto).await
    }

    /// [`Self::with`] under an explicit `start_server` policy — the serverless
    /// (`never`) path's fixture.
    async fn with_policy(backend: MockBackend, policy: crate::config::ServerStartPolicy) -> Self {
        let work_dir = test_work_dir();
        let config_dir = tempfile::tempdir().unwrap();
        let mut cfg = test_config(&config_dir.path().join("sessions.json"));
        cfg.opencode.start_server = policy;
        let prompt_calls = backend.prompt_calls.clone();
        let prompt_skills = backend.prompt_skills.clone();
        let list_skills_calls = backend.list_skills_calls.clone();
        let list_skills_directories = backend.list_skills_directories.clone();
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
        Self {
            _work_dir: work_dir,
            _config_dir: config_dir,
            app,
            platform,
            prompt_calls,
            prompt_skills,
            list_skills_calls,
            list_skills_directories,
        }
    }

    /// Feed one message through the coordinator's production entry point.
    async fn send(&self, text: &str) {
        self.app
            .handle_message(incoming(
                "msg_skill".into(),
                "chat_1".into(),
                "p2p".into(),
                None,
                text.into(),
                None,
            ))
            .await;
    }

    /// Every button `(label, value)` of the first replied card, in order.
    async fn picker_buttons(&self) -> Vec<(String, String)> {
        let cards = self.platform.replied_cards().await;
        assert_eq!(cards.len(), 1, "exactly one picker card expected");
        card_buttons(&cards[0])
    }

    /// The first replied card's intro markdown.
    async fn picker_intro(&self) -> String {
        let cards = self.platform.replied_cards().await;
        assert_eq!(cards.len(), 1, "exactly one picker card expected");
        cards[0]["body"]["elements"][0]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

/// The `(label, value)` of every button in a card, in order.
fn card_buttons(card: &serde_json::Value) -> Vec<(String, String)> {
    card["body"]["elements"]
        .as_array()
        .expect("card body elements")
        .iter()
        .filter(|element| element::is(element, ElementTag::Button))
        .map(|element| {
            (
                element["text"]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                element["value"]["value"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

/// The Turn's settled card: its newest in-place update, or the Loading reply
/// when the turn never patched (an empty scripted transcript still replies one).
async fn turn_card(fx: &SkillFixture) -> serde_json::Value {
    let updated = fx.platform.updated_cards().await;
    if let Some(card) = updated.last() {
        return card.clone();
    }
    fx.platform
        .replied_cards()
        .await
        .pop()
        .expect("the turn replies a card")
}

/// The one visible line carrying `prefix`, e.g. the unknown-id warning.
fn receipt_line(card: &serde_json::Value, prefix: &str) -> String {
    card_texts(card)
        .into_iter()
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starts with {prefix:?}: {}", card_text(card)))
}

/// Every loaded-skill fold panel on `card`, in body order.
fn skill_folds(card: &serde_json::Value) -> Vec<&serde_json::Value> {
    card["body"]["elements"]
        .as_array()
        .expect("card body elements")
        .iter()
        .filter(|element| {
            element::is(element, ElementTag::Panel)
                && element["header"]["title"]["content"]
                    .as_str()
                    .is_some_and(|title| title.starts_with("🧩 已加载技能"))
        })
        .collect()
}

/// The visible title of each loaded-skill fold.
fn skill_fold_titles(card: &serde_json::Value) -> Vec<String> {
    skill_folds(card)
        .iter()
        .map(|panel| panel["header"]["title"]["content"].as_str().unwrap().to_string())
        .collect()
}

/// The body markdown of one loaded-skill fold.
fn skill_fold_body(panel: &serde_json::Value) -> String {
    panel["elements"][0]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// Wait until `recorder` holds at least `n` entries (a submission off the ack
/// path runs on a spawned task), or fail loudly.
async fn wait_for<T>(recorder: &Arc<tokio::sync::Mutex<Vec<T>>>, n: usize) {
    crate::bridge::test_support::wait_for(&format!("the pipeline submits {n} prompts"), || async {
        (recorder.lock().await.len() >= n).then_some(())
    })
    .await;
}

/// `/skill <id> <text>`: the named skill is attached — as its CANONICAL
/// `{id, name}` list entry, not the raw token — and the whole message text,
/// command token and trailing argument included, is submitted unchanged.
#[tokio::test]
async fn skill_command_resolves_the_canonical_entry_and_keeps_the_message_text() {
    let fx = SkillFixture::build().await;

    fx.send("/skill implement-spec 644").await;

    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("/skill implement-spec 644")],
        "the whole original message text is the prompt"
    );
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec")]],
        "the attached name is the canonical list name, not the typed id"
    );
    assert_ne!(
        fx.prompt_skills.lock().await[0][0].name,
        "implement-spec",
        "the raw token is never the attached name"
    );
}

/// Repeating the token loads every skill, ids collected in order; the trailing
/// text after the tokens still reaches the model.
#[tokio::test]
async fn repeated_skill_tokens_load_every_skill_in_order() {
    let fx = SkillFixture::build().await;

    let text = "/skill implement-spec /skill foreman 644";
    fx.send(text).await;

    assert_eq!(*fx.prompt_calls.lock().await, vec![with_platform_context(text)]);
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec"), resolved("foreman")]]
    );
}

/// A resolved `/skill <id>` no longer replies a separate loaded-skill card:
/// the Turn's own card carries one folded panel per loaded skill, with its
/// body readable under the fold title (#1272).
#[tokio::test]
async fn a_resolved_skill_folds_into_the_turn_card_without_a_separate_card() {
    let fx = SkillFixture::build().await;

    fx.send("/skill implement-spec 644").await;

    assert_eq!(
        card_posts(&fx.platform).await,
        1,
        "only the Turn's reply card is posted — no dedicated loaded-skill card"
    );
    let card = turn_card(&fx).await;
    assert_eq!(skill_fold_titles(&card), ["🧩 已加载技能：Implement Spec"]);
    let body = skill_fold_body(skill_folds(&card)[0]);
    assert!(
        body.contains("Drive it."),
        "the fold carries the skill body: {body}"
    );
    assert!(
        card.to_string().len() <= crate::feishu::card::FEISHU_CARD_LIMIT_BYTES,
        "the card stays under Feishu's byte ceiling: {} bytes",
        card.to_string().len()
    );
    // The initial Loading reply already carries the same fold, before the
    // first streaming PATCH.
    let loading = fx
        .platform
        .replied_cards()
        .await
        .pop()
        .expect("the Turn loading reply");
    assert_eq!(skill_fold_titles(&loading), ["🧩 已加载技能：Implement Spec"]);
    assert!(skill_fold_body(skill_folds(&loading)[0]).contains("Drive it."));
    assert_eq!(
        skill_folds(&loading)[0]["element_id"],
        skill_folds(&card)[0]["element_id"],
        "the fold keeps the same element_id from the Loading reply through the first PATCH"
    );
}

/// Repeated ids dedupe by id, first-occurrence order preserved: `/skill a
/// /skill a` attaches the skill once and shows ONE fold.
#[tokio::test]
async fn repeated_tokens_dedupe_to_one_fold_and_one_attachment() {
    let fx = SkillFixture::build().await;

    fx.send("/skill implement-spec /skill implement-spec").await;

    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec")]],
        "the server dedupes injection; cola must dedupe the attachment too"
    );
    let card = turn_card(&fx).await;
    assert_eq!(
        skill_fold_titles(&card),
        ["🧩 已加载技能：Implement Spec"],
        "one fold per distinct skill: {card}"
    );
}

/// A multi-skill dispatch folds every DISTINCT loaded skill, one panel each,
/// in first-occurrence order.
#[tokio::test]
async fn a_multi_skill_dispatch_folds_one_panel_per_distinct_skill() {
    let fx = SkillFixture::build().await;

    fx.send("/skill foreman /skill implement-spec /skill foreman")
        .await;

    let card = turn_card(&fx).await;
    assert_eq!(
        skill_fold_titles(&card),
        ["🧩 已加载技能：Foreman", "🧩 已加载技能：Implement Spec"],
        "distinct skills, first-occurrence order: {card}"
    );
    assert!(skill_fold_body(skill_folds(&card)[0]).contains("Run the batch."));
    assert!(skill_fold_body(skill_folds(&card)[1]).contains("Drive it."));
}

/// Five skills with 3,000-character bodies each stay under Feishu's byte
/// ceiling: the Turn card carries all five clipped folds and every PATCH fits
/// (#1272).
#[tokio::test]
async fn a_multi_skill_dispatch_with_large_bodies_keeps_the_turn_card_valid() {
    let ids = ["alpha", "beta", "gamma", "delta", "epsilon"];
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_skills(
        ids.iter()
            .map(|id| SkillInfo {
                id: (*id).into(),
                name: format!("Skill {id}"),
                description: None,
                content: Some("x".repeat(3_000)),
            })
            .collect(),
    );
    let fx = SkillFixture::with(backend).await;

    fx.send("#alpha #beta #gamma #delta #epsilon 644").await;

    let card = turn_card(&fx).await;
    assert_eq!(
        skill_fold_titles(&card),
        [
            "🧩 已加载技能：Skill alpha",
            "🧩 已加载技能：Skill beta",
            "🧩 已加载技能：Skill gamma",
            "🧩 已加载技能：Skill delta",
            "🧩 已加载技能：Skill epsilon",
        ]
    );
    for panel in skill_folds(&card) {
        let body = skill_fold_body(panel);
        assert_eq!(body.chars().count(), 3_000, "each body keeps its 3,000-char cap");
    }
    for patch in fx.platform.updated_cards().await {
        assert!(
            patch.to_string().len() <= crate::feishu::card::FEISHU_CARD_LIMIT_BYTES,
            "a Turn PATCH exceeded Feishu's ceiling: {} bytes",
            patch.to_string().len()
        );
    }
    assert!(
        card.to_string().len() <= crate::feishu::card::FEISHU_CARD_LIMIT_BYTES,
        "the Turn card stays under Feishu's byte ceiling: {} bytes",
        card.to_string().len()
    );
}

/// Five 3,000-character CJK bodies also stay under Feishu's limit: the shared
/// 24 KB budget keeps the first two bodies in full and renders the rest with
/// the bounded omission marker.
#[tokio::test]
async fn a_multi_skill_cjk_dispatch_stays_within_budget_and_card_limit() {
    let ids = ["a1", "a2", "a3", "a4", "a5"];
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_skills(
        ids.iter()
            .map(|id| SkillInfo {
                id: (*id).into(),
                name: format!("Skill {id}"),
                description: None,
                content: Some("字".repeat(3_000)),
            })
            .collect(),
    );
    let fx = SkillFixture::with(backend).await;

    fx.send("#a1 #a2 #a3 #a4 #a5 644").await;

    let card = turn_card(&fx).await;
    let folds = skill_folds(&card);
    assert_eq!(folds.len(), 5);
    assert_eq!(skill_fold_body(folds[0]).chars().count(), 3_000);
    assert_eq!(skill_fold_body(folds[1]).chars().count(), 3_000);
    assert_eq!(skill_fold_body(folds[2]), "（内容过长，已省略）");
    for patch in fx.platform.updated_cards().await {
        assert!(
            patch.to_string().len() <= crate::feishu::card::FEISHU_CARD_LIMIT_BYTES,
            "a CJK Turn PATCH exceeded Feishu's ceiling: {} bytes",
            patch.to_string().len()
        );
    }
    assert!(
        card.to_string().len() <= crate::feishu::card::FEISHU_CARD_LIMIT_BYTES,
        "the CJK Turn card stays under Feishu's byte ceiling: {} bytes",
        card.to_string().len()
    );
}

/// A skill the list read carried no `content` for still renders its titled
/// fold; the empty body degrades to a marker, never an empty panel.
#[tokio::test]
async fn an_empty_content_skill_still_renders_a_titled_fold() {
    let fx = SkillFixture::build().await;

    fx.send("/skill hidden-tool").await;

    let card = turn_card(&fx).await;
    assert_eq!(skill_fold_titles(&card), ["🧩 已加载技能：Hidden Tool"]);
    assert_eq!(skill_fold_body(skill_folds(&card)[0]), "（无说明）");
}

/// A bare `/skill <id>` — no text after the token — is accepted and still loads
/// the skill.
#[tokio::test]
async fn bare_skill_id_with_no_text_is_accepted() {
    let fx = SkillFixture::build().await;

    fx.send("/skill foreman").await;

    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("/skill foreman")]
    );
    assert_eq!(*fx.prompt_skills.lock().await, vec![vec![resolved("foreman")]]);
}

/// The `#<id>` form (spec #662): a message that does not lead with `/` still
/// loads the named skill — the canonical entry, not the raw token — and the
/// whole message is submitted verbatim.
#[tokio::test]
async fn hash_skill_token_loads_the_skill_and_keeps_the_message_text() {
    let fx = SkillFixture::build().await;

    fx.send("#implement-spec 644").await;

    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("#implement-spec 644")],
        "the whole original message text is the prompt"
    );
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec")]],
        "the #<id> token attaches the canonical list entry"
    );
    // The same folded panel on the Turn card a typed dispatch carries.
    let card = turn_card(&fx).await;
    assert_eq!(skill_fold_titles(&card), ["🧩 已加载技能：Implement Spec"]);
    assert!(skill_fold_body(skill_folds(&card)[0]).contains("Drive it."));
}

/// Two `#<id>` tokens load both skills, in order, from one list read.
#[tokio::test]
async fn two_hash_tokens_load_both_skills() {
    let fx = SkillFixture::build().await;

    let text = "#implement-spec #foreman 644";
    fx.send(text).await;

    assert_eq!(*fx.prompt_calls.lock().await, vec![with_platform_context(text)]);
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec"), resolved("foreman")]]
    );
    assert_eq!(
        fx.list_skills_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "one list read resolves both ids"
    );
}

/// The id run ends at a non-id character, so trailing punctuation (or CJK text
/// run straight into the token) still names the skill — an adversarial-review
/// finding (spec #662).
#[tokio::test]
async fn a_hash_token_with_trailing_punctuation_still_loads() {
    let fx = SkillFixture::build().await;

    fx.send("see #implement-spec, then 644").await;

    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("see #implement-spec, then 644")]
    );
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec")]],
        "the run stops at the comma; the skill still loads"
    );
}

/// A `#<id>` message whose id resolves NOTHING is ordinary prose: the message
/// still submits as a plain prompt — no attachment, and NO picker card (the `#`
/// form owns no picker; `/skill` does).
#[tokio::test]
async fn an_unresolved_hash_token_is_a_plain_prompt() {
    let fx = SkillFixture::build().await;

    fx.send("#no-such-skill 644").await;

    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("#no-such-skill 644")],
        "the message still reaches the model verbatim"
    );
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![Vec::<PromptSkill>::new()],
        "nothing resolved, nothing attached"
    );
    let cards = fx.platform.replied_cards().await;
    assert!(
        cards.iter().all(|card| !card.to_string().contains("选择技能")),
        "an unresolved # token never opens the picker: {cards:?}"
    );
    assert_eq!(
        card_posts(&fx.platform).await,
        1,
        "no extra receipt card is posted for an unresolved # token"
    );
    let text = card_text(&turn_card(&fx).await);
    assert!(
        !text.contains("已加载技能") && !text.contains("未找到技能"),
        "an unresolved # token adds no skill receipt: {text}"
    );
}

/// Resolution is case-insensitive (spec #662): a hand-typed `#Implement-Spec`
/// still attaches the list's canonical entry. The typed casing never reaches the
/// attachment, so the server's own exact-match lookup is unaffected.
#[tokio::test]
async fn a_hash_token_resolves_case_insensitively() {
    let fx = SkillFixture::build().await;

    fx.send("#Implement-Spec 644").await;

    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("#Implement-Spec 644")],
        "the message keeps the typed casing"
    );
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec")]],
        "the canonical (lowercase) id is what rides the prompt"
    );
}

/// A `#` dispatch that resolves SOME ids and not others submits the resolved
/// ones and names the unknown ones on the Turn card — the same partial policy
/// as `/skill <id>` (Q19). Only an ALL-unresolved `#` message is silent prose,
/// so a lone typo beside a real load is never dropped silently.
#[tokio::test]
async fn a_partly_unknown_hash_dispatch_names_the_unknown_id() {
    let fx = SkillFixture::build().await;

    fx.send("#implement-spec #no-such-skill 644").await;

    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("#implement-spec #no-such-skill 644")]
    );
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec")]],
        "only the resolved id is attached"
    );
    let cards = fx.platform.replied_cards().await;
    assert!(
        cards.iter().all(|card| !card.to_string().contains("选择技能")),
        "a partly-resolved # dispatch submits, it does not show the picker: {cards:?}"
    );
    let card = turn_card(&fx).await;
    let warning = receipt_line(&card, "⚠️ 未找到技能：");
    assert!(
        warning.contains("no-such-skill"),
        "the unknown id is named: {warning}"
    );
    assert_eq!(skill_fold_titles(&card), ["🧩 已加载技能：Implement Spec"]);
    assert!(skill_fold_body(skill_folds(&card)[0]).contains("Drive it."));
}

/// A `#` wedged inside a word is prose, not a skill token (spec #662):
/// `C#caveman` and the second `#` of `##foreman` never enter the skill path, so
/// the list is not even read.
#[tokio::test]
async fn a_hash_inside_a_word_is_not_a_skill_token() {
    let fx = SkillFixture::build().await;

    fx.send("C#caveman and ##foreman").await;

    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("C#caveman and ##foreman")]
    );
    assert_eq!(
        fx.list_skills_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no boundary-opening # token, so the skill list is never read"
    );
}

/// A case-insensitive match is only a FALLBACK (spec #662): an exact id always
/// wins, and two registered ids that differ only by case (`Foo` / `foo` — the
/// server's `Skill.ID` is unconstrained) never make a typed spelling silently
/// attach one of them. `#FOO` matches neither exactly and both loosely, so it
/// resolves nothing and the message submits as a plain prompt.
#[tokio::test]
async fn a_case_insensitive_match_must_be_unambiguous() {
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_skills(vec![
        SkillInfo {
            id: "foo".into(),
            name: "foo".into(),
            description: None,
            content: None,
        },
        SkillInfo {
            id: "Foo".into(),
            name: "Foo".into(),
            description: None,
            content: None,
        },
    ]);
    let fx = SkillFixture::with(backend).await;
    seed_session(&fx.app, "ses_test", &fixture_dir("work")).await;

    // Each exact spelling still resolves to its OWN entry, despite the other
    // one matching case-insensitively.
    fx.send("#Foo #foo 644").await;
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![
            PromptSkill {
                id: "Foo".into(),
                name: "Foo".into()
            },
            PromptSkill {
                id: "foo".into(),
                name: "foo".into()
            },
        ]],
        "the exact id wins over the case-insensitive neighbour"
    );
    // A spelling matching NEITHER exactly but BOTH loosely is ambiguous:
    // nothing resolves, so the message is a plain prompt with no attachment.
    fx.send("#FOO 644").await;
    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("#Foo #foo 644"), "#FOO 644".to_string()]
    );
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![
            vec![
                PromptSkill {
                    id: "Foo".into(),
                    name: "Foo".into()
                },
                PromptSkill {
                    id: "foo".into(),
                    name: "foo".into()
                },
            ],
            Vec::<PromptSkill>::new(),
        ],
        "an ambiguous case-insensitive match must not pick one"
    );
}

/// A message with `#` but no `#<letter…>` token is an ordinary prompt — no
/// skill path at all, so the skill list is never even read. This is what keeps
/// `#644` (an issue reference) and markdown headings off the hot path.
#[tokio::test]
async fn prose_hash_tokens_never_read_the_skill_list() {
    let fx = SkillFixture::build().await;

    fx.send("fix #644 and # 标题").await;

    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("fix #644 and # 标题")]
    );
    assert_eq!(
        fx.list_skills_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no #<letter…> token, so the skill list is never read"
    );
}

/// A `/skill` dispatch reads the list from the CHAT/TOPIC's project
/// directory — the location the eventual prompt runs in — so a session's own
/// project skills are the ones listed and resolved, not the server default's.
#[tokio::test]
async fn a_skill_read_is_scoped_to_the_chat_or_topics_directory() {
    let fx = SkillFixture::build().await;
    let custom = fixture_dir("work/custom");
    seed_session(&fx.app, "ses_test", &custom).await;

    // A bare `/skill` lists that directory's skills.
    fx.send("/skill").await;
    assert_eq!(
        fx.picker_buttons().await.len(),
        3,
        "the picker lists the directory's skills"
    );
    // Resolving a typed id reads the same directory.
    fx.send("/skill implement-spec").await;
    assert_eq!(
        *fx.list_skills_directories.lock().await,
        vec![Some(custom.clone()), Some(custom.clone())],
        "every skill read must be scoped to the session's directory"
    );
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec")]]
    );
}

/// A bare `/skill` (no id) names nothing to load: it shows the picker card
/// listing EVERY registered skill — hidden ones included — with a description
/// where present, and never reaches the model as a literal `/skill` prompt.
#[tokio::test]
async fn a_bare_skill_command_shows_the_picker_and_never_reaches_the_model() {
    let fx = SkillFixture::build().await;

    fx.send("/skill").await;

    assert!(
        fx.prompt_calls.lock().await.is_empty(),
        "a bare /skill must not be forwarded to the model"
    );
    let buttons = fx.picker_buttons().await;
    assert_eq!(
        buttons.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>(),
        ["implement-spec", "foreman", "hidden-tool"],
        "every registered skill — the hidden one included — is a row"
    );
    assert!(
        buttons
            .iter()
            .any(|(label, _)| label.contains("Implement Spec") && label.contains("Drive a spec")),
        "a row shows the name and its description: {buttons:?}"
    );
    assert!(
        buttons.iter().any(|(label, _)| label.contains("Hidden Tool")),
        "the hidden skill still appears: {buttons:?}"
    );
    assert_eq!(
        fx.list_skills_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a dispatch reads the skill list exactly once"
    );
}

/// An unknown id sends an error line plus the SAME list, and never reaches the
/// model as a prompt.
#[tokio::test]
async fn an_unknown_skill_id_shows_an_error_and_the_list_without_reaching_the_model() {
    let fx = SkillFixture::build().await;

    fx.send("/skill no-such-skill").await;

    assert!(
        fx.prompt_calls.lock().await.is_empty(),
        "an unknown id must not reach the model"
    );
    let intro = fx.picker_intro().await;
    assert!(
        intro.contains("未找到技能") && intro.contains("no-such-skill"),
        "the error names the unknown id: {intro:?}"
    );
    let buttons = fx.picker_buttons().await;
    assert_eq!(buttons.len(), 3, "the same list follows the error: {buttons:?}");
}

/// A rejected picker card must not leave the command dead: the send degrades
/// to a plain-text listing of the same skills (mirroring `send_help_card`'s
/// `help_text()` fallback), and still never reaches the model.
#[tokio::test]
async fn a_failed_picker_card_falls_back_to_a_text_list() {
    let fx = SkillFixture::build().await;
    fx.platform.given_reply_card_outcomes(ReplyOutcome::Failed, 1);

    fx.send("/skill").await;

    assert!(fx.prompt_calls.lock().await.is_empty());
    assert!(
        fx.platform.replied_cards().await.is_empty(),
        "the failed card must not have landed"
    );
    let texts = fx.platform.texts().await;
    assert!(
        texts
            .iter()
            .any(|t| t.contains("implement-spec") && t.contains("Hidden Tool") && t.contains("#<id>")),
        "a text listing is the fallback: {texts:?}"
    );
}

/// An empty skill list renders a clear "no skills" card — the picker's
/// degraded state — and still never reaches the model.
#[tokio::test]
async fn an_empty_skill_list_renders_a_no_skills_card() {
    let fx = SkillFixture::with_skills(Vec::new()).await;

    fx.send("/skill").await;

    assert!(fx.prompt_calls.lock().await.is_empty());
    let intro = fx.picker_intro().await;
    assert!(
        intro.contains("没有可用技能"),
        "a clear no-skills state is expected: {intro:?}"
    );
    assert!(fx.picker_buttons().await.is_empty(), "no rows without skills");
}

/// A tap on a picker row submits `#<id>` through the same pipeline a typed
/// message takes: feed the row's OWN callback payload back in (the exact value
/// Feishu echoes), and wait for the spawned submission off the ack.
#[tokio::test]
async fn a_picker_row_tap_submits_the_skill_command() {
    let fx = SkillFixture::build().await;
    fx.send("/skill").await;

    // The row's own callback value, exactly as the picker card carries it.
    let cards = fx.platform.replied_cards().await;
    let value = cards[0]["body"]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| element::is(element, ElementTag::Button))
        .expect("a picker row")["value"]
        .clone();
    // The picker row carries the ORIGINAL user message the picker was sent
    // under (`msg_skill`, the `send` fixture's id) — not the picker card — so a
    // tap's reply lands under it, exactly like a typed dispatch (spec #652).
    assert_eq!(
        value["reply_message_id"].as_str(),
        Some("msg_skill"),
        "the row carries the original user message id: {value}"
    );

    let result = fx.app.host_action(value).await;
    let result = result.expect("the tap must ack");
    assert_eq!(
        result.toast.as_deref(),
        Some("正在加载技能 implement-spec…"),
        "the tap toasts"
    );

    wait_for(&fx.prompt_calls, 1).await;
    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("#implement-spec")],
        "a row sends `#<id>` with no text"
    );
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec")]]
    );
    // The tap path's Turn card carries the same folded panel as a typed
    // command, and replies under the ORIGINAL user message (spec #652).
    let replied = fx.platform.replied_cards_with_targets().await;
    let (target, card) = replied
        .iter()
        .find(|(_, card)| {
            !skill_folds(card).is_empty() && skill_fold_titles(card) == ["🧩 已加载技能：Implement Spec"]
        })
        .expect("the Turn card carries the loaded-skill fold");
    assert_eq!(
        target, "msg_skill",
        "the Turn card replies under the user's message, not the picker card"
    );
    assert!(skill_fold_body(skill_folds(card)[0]).contains("Drive it."));
}

/// A dispatch that resolves at least one id keeps the ids that resolve and
/// submits — the spec's "keeps the ids that resolve" — so a typo alongside a
/// valid id does not block the load. The Turn card opens with a
/// `⚠️ 未找到技能：…` line naming the unknown ids (Q19): nothing is dropped
/// silently. Only a dispatch that resolves NOTHING (a lone unknown id included)
/// shows the error-plus-picker card.
#[tokio::test]
async fn a_partly_unknown_dispatch_submits_the_resolved_skills() {
    let fx = SkillFixture::build().await;

    let text = "/skill implement-spec /skill nope 644";
    fx.send(text).await;

    assert_eq!(*fx.prompt_calls.lock().await, vec![with_platform_context(text)]);
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec")]],
        "the unknown id is dropped from the prompt, the resolved one is attached"
    );
    let cards = fx.platform.replied_cards().await;
    assert!(
        cards.iter().all(|card| !card.to_string().contains("选择技能")),
        "a partly-resolved dispatch submits, it does not show the picker"
    );
    let card = turn_card(&fx).await;
    let warning = receipt_line(&card, "⚠️ 未找到技能：");
    assert!(
        warning.contains("nope"),
        "the Turn card names the unknown id: {warning}"
    );
    assert_eq!(skill_fold_titles(&card), ["🧩 已加载技能：Implement Spec"]);
    assert!(skill_fold_body(skill_folds(&card)[0]).contains("Drive it."));
}

/// A mixed dispatch with a very long unknown id must not bloat the card: the
/// `⚠️ 未找到技能：…` line is bounded by itself, so the card stays under
/// Feishu's byte ceiling.
#[tokio::test]
async fn a_mixed_dispatch_bounds_the_unknown_id_error_line() {
    let fx = SkillFixture::build().await;

    let long = "x".repeat(20_000);
    fx.send(&format!("/skill implement-spec /skill {long}")).await;

    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec")]],
        "the resolvable id still submits"
    );
    let card = turn_card(&fx).await;
    let warning = receipt_line(&card, "⚠️ 未找到技能：");
    assert!(
        warning.chars().count() <= 520,
        "the error line is bounded, not 20k chars: {} chars",
        warning.chars().count()
    );
    assert!(
        card.to_string().len() <= crate::feishu::card::FEISHU_CARD_LIMIT_BYTES,
        "the card stays under Feishu's byte ceiling: {} bytes",
        card.to_string().len()
    );
}

/// The picker fallback is bounded as a whole (spec #652, ticket #655): a server
/// listing hundreds of skills with long names/descriptions degrades to a
/// clipped, capped listing, never an unbounded message.
#[tokio::test]
async fn a_large_picker_fallback_stays_bounded() {
    let many: Vec<SkillInfo> = (0..300)
        .map(|i| SkillInfo {
            id: format!("skill-{i}-{}", "i".repeat(200)),
            name: "名".repeat(500),
            description: Some("描".repeat(500)),
            content: Some("body".into()),
        })
        .collect();
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_skills(many);
    let fx = SkillFixture::with(backend).await;
    // Fail the first picker card so the bare `/skill` degrades to text.
    fx.platform.given_reply_card_outcomes(ReplyOutcome::Failed, 1);

    fx.send("/skill").await;

    let texts = fx.platform.texts().await;
    let fallback = texts
        .iter()
        .find(|t| t.contains("可用技能"))
        .expect("a text fallback is sent");
    assert!(
        fallback.chars().count() <= crate::feishu::card::skill::FALLBACK_TEXT_CHARS + 1,
        "the picker fallback is bounded: {} chars",
        fallback.chars().count()
    );
}

/// A long unknown id degrades to a bounded picker fallback too (spec #652,
/// ticket #655): the error line is clipped and the whole message is capped.
#[tokio::test]
async fn a_long_unknown_id_picker_fallback_is_bounded() {
    let fx = SkillFixture::build().await;
    fx.platform.given_reply_card_outcomes(ReplyOutcome::Failed, 1);

    let long = "z".repeat(20_000);
    fx.send(&format!("/skill {long}")).await;

    let texts = fx.platform.texts().await;
    let fallback = texts
        .iter()
        .find(|t| t.contains("未找到技能"))
        .expect("a text fallback is sent");
    assert!(
        fallback.chars().count() <= crate::feishu::card::skill::FALLBACK_TEXT_CHARS + 1,
        "the picker fallback is bounded: {} chars",
        fallback.chars().count()
    );
}

/// A skill with an over-long name is clipped in its fold title: an unbounded
/// name could alone push the card past Feishu's 30 KB limit. The clip matches
/// the picker's row-label budget.
#[tokio::test]
async fn an_overlong_skill_name_is_clipped_in_the_fold_title() {
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_skills(vec![SkillInfo {
        id: "long".into(),
        name: "名".repeat(500),
        description: None,
        content: Some("body".into()),
    }]);
    let fx = SkillFixture::with(backend).await;

    fx.send("/skill long").await;

    let card = turn_card(&fx).await;
    let title = skill_fold_titles(&card).remove(0);
    assert!(
        title.chars().count() <= crate::feishu::card::picker::SKILL_ROW_LABEL_CHARS + 20,
        "the fold title is bounded: {} chars",
        title.chars().count()
    );
    assert!(title.ends_with('…'), "a clipped name carries the marker: {title}");
    assert!(
        card.to_string().len() <= crate::feishu::card::FEISHU_CARD_LIMIT_BYTES,
        "the card stays under Feishu's byte ceiling"
    );
}

/// An ordinary message still submits with no skills attached — the parser does
/// not treat a `/skill` token that is not the command as one.
#[tokio::test]
async fn an_ordinary_message_carries_no_skills() {
    let fx = SkillFixture::build().await;

    fx.send("解释一下 /skill 这个命令").await;

    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("解释一下 /skill 这个命令")]
    );
    assert_eq!(*fx.prompt_skills.lock().await, vec![Vec::<PromptSkill>::new()]);
}

/// A picker row whose id contains whitespace still loads (spec #652, ticket
/// #656): V1's id IS the skill name (`Implement Spec`), and the tap dispatches
/// the callback's id DIRECTLY — round-tripping `#Implement Spec` through the
/// command text parser would split it into two ids and resolve neither.
#[tokio::test]
async fn a_picker_row_with_a_whitespace_id_still_loads() {
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_skills(vec![SkillInfo {
        id: "Implement Spec".into(),
        name: "Implement Spec".into(),
        description: None,
        content: None,
    }]);
    let fx = SkillFixture::with(backend).await;
    fx.send("/skill").await;

    let cards = fx.platform.replied_cards().await;
    let value = cards[0]["body"]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| element::is(element, ElementTag::Button))
        .expect("a picker row")["value"]
        .clone();

    let result = fx.app.host_action(value).await;
    assert!(result.is_some(), "the tap must ack");

    wait_for(&fx.prompt_calls, 1).await;
    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("#Implement Spec")],
        "the whitespace id reaches the prompt intact"
    );
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![PromptSkill {
            id: "Implement Spec".into(),
            name: "Implement Spec".into()
        }]],
        "the row's exact id resolves, not the split tokens"
    );
}

/// A `/skill` message received while a turn is already live takes the Supplement
/// (steer) route, and its skills ride that submit too (spec #652, ticket #654).
/// The live turn is seeded exactly as the ownership read sees it — the inflight
/// guard held plus a live card — so the second message merges instead of
/// starting a Turn.
#[tokio::test]
async fn a_skill_command_during_a_live_turn_carries_its_skills_to_the_supplement() {
    let fx = SkillFixture::build().await;
    seed_live_card(&fx.app, "ses_test", "om_live").await;
    fx.app.inflight.lock().await.insert("ses_test".to_string());

    fx.send("/skill implement-spec 644").await;

    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec!["/skill implement-spec 644".to_string()]
    );
    assert_eq!(
        *fx.prompt_skills.lock().await,
        vec![vec![resolved("implement-spec")]],
        "the supplement submit must carry the requested skill"
    );
    let card = supplement_continuation(&fx.platform, "msg_skill").await;
    assert_eq!(
        skill_fold_titles(&card),
        ["🧩 已加载技能：Implement Spec"],
        "the supplement continuation carries the loaded-skill fold: {card}"
    );
    assert!(skill_fold_body(skill_folds(&card)[0]).contains("Drive it."));
}

/// `/skill <id>` on a serverless cola runs Lazy Start BEFORE the skill-list read
/// (spec #652): with no server and `start_server = "never"`, the user gets the
/// SAME NoServer message a prompt does, and the list is never read — so a typed
/// id is never falsely reported as unknown against an empty serverless list
/// (the bug this guards). The backend must be able to self-start for the check
/// to be reached at all (the default attached mock makes `ensure_server` a
/// no-op).
#[tokio::test]
async fn a_skill_command_on_a_serverless_cola_ensures_the_server_first() {
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_skills(fixture_skills());
    backend.serverless = true;
    let fx = SkillFixture::with_policy(backend, crate::config::ServerStartPolicy::Never).await;

    fx.send("/skill implement-spec").await;

    assert!(
        fx.prompt_calls.lock().await.is_empty(),
        "a serverless /skill must not submit a prompt"
    );
    assert_eq!(
        fx.list_skills_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the list read must not run before Lazy Start: a serverless read is empty, \
         so a typed id would read as unknown and never reach the prompt"
    );
    let texts = fx.platform.texts().await;
    assert!(
        texts.iter().any(|t| t.contains("没有可用的 OpenCode server")),
        "the same NoServer message a prompt shows: {texts:?}"
    );
    assert!(
        fx.platform.replied_cards().await.is_empty(),
        "no picker on a serverless cola: {texts:?}"
    );
}

/// #664: past a page, a `/skill` search callback rebuilds the picker card in
/// place — the skill list is re-read from the server, the rows narrow to the
/// keyword, and the header names the filter. The rebuilt card is the ack's
/// replacement.
#[tokio::test]
async fn a_skill_search_rebuilds_the_picker_card_in_place() {
    let fx = SkillFixture::with_skills(paged_skills(crate::feishu::card::picker::SKILL_PAGE_ROWS + 5)).await;
    fx.send("/skill").await;

    // The card's own search submit, plus the keyword the extractor would attach
    // from `form_value.search` (the unit tests cover that extraction).
    let cards = fx.platform.replied_cards().await;
    let mut submit = cards[0]["body"]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| element::is(e, ElementTag::Form))
        .expect("a >page list shows the search box")["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| element::is(e, ElementTag::Button))
        .expect("the search submit")["value"]
        .clone();
    assert_eq!(
        submit["chat_type"], "p2p",
        "the submit carries the picker's extras"
    );
    submit["keyword"] = serde_json::json!("skill-3");

    let result = fx.app.host_action(submit).await.expect("the search must ack");
    let card = result.card.expect("the search replaces the card in place");
    let text = card.to_string();
    assert!(
        text.contains("匹配 `skill-3` 的技能"),
        "the header names the filter: {text}"
    );
    let ids: Vec<String> = row_buttons(&card)
        .iter()
        .map(|row| row["value"]["value"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, ["skill-3"], "only the matching row survives: {text}");
    assert_eq!(
        fx.list_skills_calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the rebuild re-reads the skill list"
    );
}

/// #664: a page flip rebuilds the card with the next window and keeps the
/// picker's routing, so a later row tap still replies the Turn card under the
/// ORIGINAL user message.
#[tokio::test]
async fn a_skill_page_flip_rebuilds_the_next_window_and_keeps_the_reply_target() {
    let fx = SkillFixture::with_skills(paged_skills(crate::feishu::card::picker::SKILL_PAGE_ROWS + 5)).await;
    fx.send("/skill").await;

    let cards = fx.platform.replied_cards().await;
    let next = pager_next_value(&cards[0]).expect("a >page list shows the pager");

    let result = fx.app.host_action(next).await.expect("the flip must ack");
    let card = result.card.expect("the flip replaces the card in place");
    let rows = row_buttons(&card);
    assert_eq!(rows.len(), 5, "page 2 holds the remainder");
    assert_eq!(rows[0]["value"]["value"].as_str(), Some("skill-21"));
    assert_eq!(rows[0]["value"]["chat_type"].as_str(), Some("p2p"));
    assert_eq!(
        rows[0]["value"]["reply_message_id"].as_str(),
        Some("msg_skill"),
        "the rebuilt rows keep the original user message for the tap's reply"
    );
}

/// #664: the WS name-only form-submit fallback carries chat/thread but not the
/// picker's `chat_type`/`reply_message_id`; a rebuild on that fallback must
/// still route and load correctly (the defaulted chat type cannot change the
/// derived thread key), degrading only the tap's reply target.
#[tokio::test]
async fn a_skill_search_from_the_name_only_fallback_still_loads_a_skill() {
    let fx = SkillFixture::with_skills(paged_skills(crate::feishu::card::picker::SKILL_PAGE_ROWS + 5)).await;
    fx.send("/skill").await;

    // Exactly what `extract_card_action_value` rebuilds from the button name:
    // no chat_type, no reply_message_id.
    let submit = serde_json::json!({
        "action": "skill",
        "op": "search",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "keyword": "skill-3",
    });
    let card = fx
        .app
        .host_action(submit)
        .await
        .expect("the fallback search must ack")
        .card
        .expect("the fallback search replaces the card in place");
    let rows = row_buttons(&card);
    assert_eq!(rows.len(), 1, "the fallback search still narrows: {card}");
    let row = rows[0]["value"].clone();

    fx.app.host_action(row).await.expect("the tap must ack");
    wait_for(&fx.prompt_calls, 1).await;
    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("#skill-3")],
        "a row tapped after a fallback search still loads its skill"
    );
}

/// `n` short, description-less skills (`skill-1`…`skill-n`) so a list past
/// [`crate::feishu::card::picker::SKILL_PAGE_ROWS`] paginates.
fn paged_skills(n: usize) -> Vec<SkillInfo> {
    (1..=n)
        .map(|i| SkillInfo {
            id: format!("skill-{i}"),
            name: format!("Skill {i}"),
            description: None,
            content: None,
        })
        .collect()
}

/// The skill ROW buttons of a card (top-level buttons without an `op`).
fn row_buttons(card: &serde_json::Value) -> Vec<&serde_json::Value> {
    card["body"]["elements"]
        .as_array()
        .expect("card body elements")
        .iter()
        .filter(|e| element::is(e, ElementTag::Button) && e["value"].get("op").is_none())
        .collect()
}

/// The 下一页 button's callback value (the pager's third column), if any.
fn pager_next_value(card: &serde_json::Value) -> Option<serde_json::Value> {
    card["body"]["elements"].as_array()?.iter().find_map(|e| {
        (element::is(e, ElementTag::ColumnSet)
            && e["columns"]
                .as_array()
                .is_some_and(|cols| cols.iter().any(|c| c["elements"][0]["value"]["op"] == "page")))
        .then(|| e["columns"][2]["elements"][0]["value"].clone())
    })
}

// ---------------------------------------------------------------------------
// #1124 — the `/skill` picker behind the CardAction seam. The row tap is what
// the seam's `skill` entry handles; its payload keys and its exact
// `CardActionResult` are pinned so moving the body out of `handler.rs` cannot
// change either. The search/page rebuilds are the same entry's other branch and
// are pinned here too.
// ---------------------------------------------------------------------------

/// A picker row carries exactly the six routing keys, and a tap on it answers
/// the loading toast with no card: the picker stays put while the spawned
/// `#<id>` submission replies its own card under the original user message.
#[tokio::test]
async fn the_skill_row_click_pins_its_payload_keys_and_exact_result() {
    let fx = SkillFixture::build().await;
    fx.send("/skill").await;

    let cards = fx.platform.replied_cards().await;
    let row = crate::bridge::test_support::card_buttons(&cards[0])
        .into_iter()
        .find(|button| button["value"]["action"] == "skill")
        .expect("the picker renders a skill row")
        .clone();
    let value = row["value"].clone();
    assert_eq!(
        value_keys(&value),
        [
            "action",
            "chat_id",
            "chat_type",
            "reply_message_id",
            "thread_id",
            "value"
        ],
        "the row click carries exactly these keys: {value}"
    );
    assert_eq!(value["action"], "skill");
    assert_eq!(value["chat_id"], "chat_1");
    assert_eq!(value["thread_id"], "chat_1");
    assert_eq!(value["chat_type"], "p2p");
    assert_eq!(value["reply_message_id"], "msg_skill");
    assert_eq!(value["value"], "implement-spec");

    let ack = fx.app.host_action(value).await.expect("the tap must ack");
    assert!(ack.card.is_none(), "the picker does not replace itself on a pick");
    assert_eq!(ack.toast.as_deref(), Some("正在加载技能 implement-spec…"));

    // The spawned submission is the row's payload, re-entering the typed path.
    wait_for(&fx.prompt_calls, 1).await;
    assert_eq!(
        *fx.prompt_calls.lock().await,
        vec![with_platform_context("#implement-spec")]
    );
}

/// The picker's page and search buttons carry exactly their routing keys; both
/// rebuild the card in place (a card, no toast), the same result an `op:
/// "search"` / `op: "page"` click returns.
#[tokio::test]
async fn the_skill_page_and_search_clicks_pin_their_payload_keys_and_results() {
    let fx = SkillFixture::with_skills(paged_skills(crate::feishu::card::picker::SKILL_PAGE_ROWS + 5)).await;
    fx.send("/skill").await;

    let cards = fx.platform.replied_cards().await;
    let next = crate::bridge::test_support::card_buttons(&cards[0])
        .into_iter()
        .find(|button| button["value"]["op"] == "page" && button["value"]["page"] == 2)
        .expect("a >page list renders 下一页")
        .clone();
    let page = next["value"].clone();
    assert_eq!(
        value_keys(&page),
        [
            "action",
            "chat_id",
            "chat_type",
            "keyword",
            "op",
            "page",
            "reply_message_id",
            "thread_id"
        ],
        "the page click carries exactly these keys: {page}"
    );
    assert_eq!(page["action"], "skill");
    assert_eq!(page["op"], "page");
    assert_eq!(page["page"], 2);

    let flipped = fx.app.host_action(page).await.expect("the page flip must ack");
    assert!(flipped.toast.is_none(), "a rebuild answers no toast");
    let card = flipped.card.expect("the page flip rebuilds the card in place");

    let submit = crate::bridge::test_support::card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["op"] == "search")
        .expect("a >page list renders the search form")
        .clone();
    let search = submit["value"].clone();
    assert_eq!(
        value_keys(&search),
        [
            "action",
            "chat_id",
            "chat_type",
            "op",
            "reply_message_id",
            "thread_id"
        ],
        "the search submit carries exactly these keys: {search}"
    );
    assert_eq!(search["action"], "skill");
    assert_eq!(search["op"], "search");

    // The extractor attaches the typed keyword before dispatch (the unit tests
    // cover that extraction), so dispatch the shape the handler actually sees.
    let mut search = search;
    search["keyword"] = serde_json::json!("skill-3");
    let rebuilt = fx.app.host_action(search).await.expect("the search must ack");
    assert!(rebuilt.toast.is_none(), "a rebuild answers no toast");
    let card = rebuilt.card.expect("the search rebuilds the card in place");
    assert!(
        card.to_string().contains("匹配 `skill-3` 的技能"),
        "the searched card names the filter: {card}"
    );
}
