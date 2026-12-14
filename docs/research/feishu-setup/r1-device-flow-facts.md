# R1 — Feishu Device Flow (one-click app creation/update): 5 platform facts

- **Ticket**: #1248 · **Research date**: 2026-12-14
- **Scope**: verify the 5 blocking facts for `cola setup` (OAuth 2.0 Device
  Authorization Grant app creation / update via
  `POST https://accounts.feishu.cn/oauth/v1/app/registration`), plus the exact
  protocol details needed by the spec and Rust implementation.
- **Primary sources used** (no secondary blogs):
  - Official docs on `open.feishu.cn` / `open.larksuite.com`; content checked
    from the docs pages and their `.md` mirrors on 2026-12-14.
  - Official Lark Go / Java / Python / Node SDK source, pinned below.
  - Official `larksuite/cli` (`lark-cli`) source at
    `ed1250820a5838b150a94488a8ecde50a0bdf009` (2026-12-11).
  - Official launcher frontend served by
    `https://open.feishu.cn/page/launcher` (HTML meta version `1.0.0.1173`,
    branch `lark_devops_integration_1251122273538`, hash
    `efb1c57ce282a7ed1f8dbc4c74b0460bc0950f9d`), specifically
    `https://lf-package-cn.feishucdn.com/obj/feishu-static/lark/open/pages/js/app-d4cbd696.js`
    (`app-d4cbd696.js`). This is an official frontend asset, but minified;
    byte offsets in the one-line asset are cited so claims can be re-checked.
    It is **implementation evidence, not a documented API contract**.

Evidence tags: **[doc]** official documentation, **[sdk]** official SDK source,
**[cli]** official `lark-cli` source, **[launcher]** official launcher JS,
**[changelog]** official changelog, **[issue]** maintainer statement on an
official GitHub issue.

> **Live corrections (R2, 2026-12-14):** `GET /applications/:app_id` does
> return `callback_info.subscribed_callbacks`; the begin response on the wire
> returns `expires_in=3600` (not `expire_in`), and pending/slow_down arrive as
> HTTP 400 JSON; the launcher's internal `getAppVersion` enum
> (`Audited=2`/`Rejected=3`) is **not** the OpenAPI `app_version.status` enum
> (`1=审核通过`/`2=拒绝`/`3=审核中`) — do not mix the numbers across endpoints.

---

## Verdict (answers to the 5 blocking questions)

| # | Question | Answer | Status / confidence |
|---|---|---|---|
| 1 | Does `preset=false` still enable **bot capability**? | Yes, per the official Java SDK doc: the minimal base template is **"bot capability only, no business scopes"**. The default agent template also lists `Bot` as its capability. `addons` cannot add capabilities, and `preset=false` does not remove the minimal base's bot capability. The launcher's update path additionally calls `switchRobot(enable:true)` when an existing app lacks bot ability; the create path relies on the selected manifest template (`minimal`). Fallback if a live tenant ever contradicts this: omit `preset=false` (use default template) or enable 机器人能力 in the console. | **Partially verified** — explicit in official Java SDK doc; not tenant-tested in this research; Go/Python/Node docs only say "minimal base template". |
| 2 | On `clientID=<app_id>` update, is returned `client_secret` original or rotated? | Official launcher reads the existing app's secret through the internal **read** endpoint `GET /v1/secret/:clientId` before submit, never calls `resetAppSecret` (`/v1/secret/reset/:clientId`) in the create/update flow, and after finish displays that same value. No primary SDK/doc sentence states rotation; the device-flow protocol returns whatever `client_secret` the poll response carries. Expect **original secret, not rotated**. | **Partially verified / 未验证 for tenant runtime** — strong official-frontend evidence; docs do not explicitly promise no rotation. Live test: record secret, update via `clientID`, compare after. |
| 3 | Which role is required to scan in update-existing-app mode? | **App owner (roleType 1) or app admin (roleType 2)** only. App developer (4) and operator (8) are rejected (`NoPermission`). The direct `clientID` link checks `getAppRolePermission`; both unknown role (`-1`/AppNotExist) and non-owner/non-admin (`NoPermission`) render the generic "该应用不存在" / "App doesn't exist" page. The existing-app picker itself only lists apps where the user is Owner/Admin. No public protocol error code for insufficient role is documented; the launcher's role-failure path does not call `finishAppRegistration(Denied)`, so polling likely stays `authorization_pending` until expiry. | **Partially verified** — role rule verified in official launcher JS; error-code mapping is **未验证 / needs live tenant test**. Cannot reliably map a poll error to "ask someone with permission" except by explicit pre-link instruction + mapping `access_denied` / `expired_token`. |
| 4 | Personal vs enterprise Feishu publish/approval semantics; how to check "ready"? | **Personal Feishu**: official changelog says self-built apps created by personal users are all **免审发布** and permissions take effect immediately after applying. **Enterprise Feishu**: self-built app release requires tenant admin approval by default; admin may set review-free per app or by policy. One-click flow creates app + version and submits release; launcher polls version status for up to 5 s (1 s interval): `Audited` → Published, `Rejected` → Rejected, otherwise `AuditPending`; it still calls finish registration and returns credentials in Published **and** AuditPending, showing "创建成功，正在审核中" / "等待应用审核通过后，即可前往 CLI 使用". Test enterprises cannot use one-click creation. Readiness: poll app info (`online_version_id`, `unaudit_version_id`, `status`) + app version info (`status`, `ability.bot`, `scopes`, `events`) + scope grant status (`/application/v6/scopes`, `grant_status`). | **Partially verified** — semantics verified from docs/changelog/launcher; exact API fields/timing in a live tenant need testing. |
| 5 | Does default template scope list drift; can cola read back actual scopes? | **Yes, it can drift.** Launcher fetches manifest templates dynamically from `/v1/manifest/templates` and keeps static fallbacks; the docs appendix snapshot (updated 2026-07-16) already differs from the launcher JS fallback list. **Readback is possible**: `GET /open-apis/application/v6/applications/:app_id` returns `data.app.scopes[] {scope, description, level, token_types}` (needs `application:application:self_manage` or `admin:app.info:readonly`); app version info returns `scopes[]`, `events[]`, `event_infos[]`, `ability.bot`, `status` (needs `self_manage` or `application:application.app_version:readonly`); `GET /open-apis/application/v6/scopes` returns actual tenant `grant_status` per scope with **no permission required** (tenant token, error `212100` if app not installed). Default template includes `self_manage`, so default-template apps can self-read. Callbacks are **not** in the public app/version response readback. | **Verified** for drift + readback endpoints/permissions; **未验证 / needs live tenant test** for callbacks readback and exact runtime values. |

---

## 1. Q1 — `preset=false`: what the minimal base contains and bot capability

### Evidence

- **[doc]** Official Java SDK doc, "Create an app in one click (Java)":
  > `addons.preset` selects the base template: unset or `true` keeps the
  > platform default template (with its default scopes/events/callbacks);
  > `false` switches to the **minimal base template (bot capability only, no
  > business scopes)**, so the final config is fully declared by `addons`.
  > With `preset(false)`, `addons` may contain no incremental items at all.
  — <https://open.feishu.cn/document/mcp_open_tools/integrating-agents-with-feishu/create-an-app-in-one-click-java>
  (same sentence in `larksuite/oapi-sdk-java` README:
  <https://github.com/larksuite/oapi-sdk-java/blob/472fa94f4aaebc5e877705ff6ac9dc91d267a93d/README.md#L120-L136>).
- **[doc]** Default agent template (appendix) lists **App capabilities
  (Feature): Bot**; and its default scopes/events/callbacks.
  — <https://open.feishu.cn/document/mcp_open_tools/integrating-agents-with-feishu/overview>
  (Appendix: agent app configuration checklist; `.md` mirror:
  <https://open.feishu.cn/document/mcp_open_tools/integrating-agents-with-feishu/overview.md>).
- **[doc]** Go / Python / Node docs say `preset=false` switches to the
  "minimal base template" and "only shows configs explicitly declared in
  `addons`", but do not enumerate capabilities:
  - Go: <https://open.feishu.cn/document/mcp_open_tools/integrating-agents-with-feishu/create-an-app-in-one-click-go>
  - Python: <https://open.feishu.cn/document/mcp_open_tools/scan-to-create-an-app-in-one-click>
  - Node: <https://open.feishu.cn/document/mcp_open_tools/integrating-agents-with-feishu/scan-to-create-an-app-in-one-click-nodejs>
- **[sdk]** Go `AppAddons` documents `Preset=false` as "the minimal base
  template; the confirmation page shows only the scopes, events and callbacks
  declared in this AppAddons" and says capabilities are not a field; only
  public scopes/events/callbacks are supported, sensitive config must go
  through the application-config OpenAPI:
  `oapi-sdk-go/scene/registration/types.go:39-65`.
  <https://github.com/larksuite/oapi-sdk-go/blob/9e68d3ffc14d3703c910add4e06cb06b790f60a2/scene/registration/types.go#L39-L65>
- **[launcher]** Selecting `preset:false` selects manifest template id
  `minimal` (`ot="minimal"`, `app-d4cbd696.js` ~171.7 KB; selection at
  ~452.6 KB). The create path creates via
  `upsertManifestAppByTemplate({appManifestTemplateID, addons})` (~433.9 KB)
  and does not separately enable bot; the update path checks
  `appInfo.ability.includes("bot")` and calls `postEnableBot` (`switchRobot`)
  if missing (~430.8 KB).
- **[sdk]** `addons` shape has no `abilities`/capabilities field — only
  `preset`, `scopes`, `events`, `callbacks`:
  `oapi-sdk-go/scene/registration/types.go:43-92`.
- **[issue]** Maintainer explanation of the old behavior and the `preset`
  release:
  <https://github.com/larksuite/cli/issues/1651#issuecomment-4833008076>
  and <https://github.com/larksuite/cli/issues/1651#issuecomment-4893035944>
  ("Setting `preset: false` skips the default template, so the launcher shows
  only the scopes/events/callbacks you explicitly declare"; released
  2026-07-06).

### Conclusion for cola

- `preset=false` is **not** "no bot"; per the official Java doc the minimal
  base is **bot capability only, no business scopes**. So cola can keep
  `preset=false` + exact `addons` and does not need the default template for
  bot capability — **subject to live verification** (only one SDK doc states
  this explicitly).
- In update-existing-app mode, the launcher explicitly enables bot if the app
  lacks it; create mode relies on the `minimal` manifest template.
- Fallback if a live tenant returns no bot capability: drop `preset=false`
  (use default template, at cost of its full scope set) or toggle 机器人能力
  in the developer console. Cola can detect this after creation using the
  version info `ability.bot` field (§5 / §4).

---

## 2. Q2 — `clientID=<app_id>` update: is `client_secret` rotated?

### What primary sources say

- **Official docs/SDKs do not state whether update rotates the secret.** They
  document the poll success fields `client_id`, `client_secret`,
  `user_info.open_id`, `user_info.tenant_brand`:
  - Java doc return table:
    <https://open.feishu.cn/document/mcp_open_tools/integrating-agents-with-feishu/create-an-app-in-one-click-java>
  - Go `pollResponse` / `RegisterAppResult`:
    `oapi-sdk-go/scene/registration/types.go:99-137`;
    `registration.go:113-119`.
  - SDK tests only mock `client_secret` values (`registration_test.go:48,435,
    794`), they do not describe rotation.
- **Official launcher frontend evidence** (`app-d4cbd696.js`):
  - API map includes both read and reset endpoints: `getAppSecret:
    "/v1/secret/:clientId"` (~359.9 KB) and `resetAppSecret:
    "/v1/secret/reset/:clientId"` (~368.4 KB).
  - Loading an app (`getInfo`, ~427-429 KB) for both create/update calls
    `fetchAppSecret(e)` → `Kn().getAppSecret({clientId:e})` → `{secret}`
    (~438.2 KB). There is no `resetAppSecret` call anywhere in the launcher
    asset.
  - Create flow: `postCreateApp` → `fetchAppSecret(a)` → `publishVersion`
    (~429.9-430.3 KB).
  - Update flow: `getInfo` loads the existing secret; on submit
    `updateAndPublish` calls `configureApp` → `publishVersion` (withdrawing
    an in-review version first if needed), **never resets the secret**
    (~430.4 KB).
  - After `finishAppRegistration` succeeds, the success card displays the
    `appSecret` loaded earlier in `getInfo`; it does not refetch or rotate
    (~473-474 KB).
- **Open official CLI PR (not merged, corroborating semantics only)**:
  `larksuite/cli#2322` "restore client-secret app credentials" says it
  re-registers an existing app using its App ID and "writes back the newly
  issued client secret"/"recover a lost app secret" — consistent with the
  registration flow returning the existing server-held secret, not requiring
  a local copy:
  <https://github.com/larksuite/cli/pull/2322> (state: open, created
  2026-08-12; do not treat as a shipped contract).
- **Restriction**: launcher has a `secretRestricted` gate for feature flag
  `openplatform.developer_panel.doubao_c_official_app_restriction`; when an
  app is flagged restricted, selecting it fails with "暂不支持选择该应用 /
  App unavailable" ("Due to platform security restrictions...") before
  update (~420.5, 456.6, 525 KB). This is separate from rotation.

### Conclusion

Primary docs do not mention rotation; the official frontend reads the
existing secret through a **read** endpoint and never calls reset. Expected
behaviour: **the returned `client_secret` equals the original secret** (no
rotation; other integrations using the same app should not be broken).
Because the backend contract is not documented, treat this as **partially
verified** and confirm in a live tenant test by comparing the stored secret
before and after an update (`clientID`) flow. If live testing ever shows
rotation, cola must warn loudly (and/or disable update mode) because other
integrations using the same app would be interrupted.

---

## 3. Q3 — Required role for update-existing-app and error mapping

### Evidence from official launcher (`app-d4cbd696.js`)

- Role enum (~349.9 KB):
  `Owner=1, Admin=2, Developer=4, Operation=8`.
- Direct `clientID` update path (both `/page/launcher` and `/page/cli`):
  1. Calls `getAppRolePermission({clientId})` (~462.8 KB / ~762.7 KB).
  2. `role -1` → `AppNotExist`; `roleType !== Owner && roleType !== Admin`
     → `NoPermission`; only Owner/Admin proceed to `getInfo` (~454.7 KB,
     ~754.8 KB).
  3. Existing-app picker list queries `filterAppRoleList: [Owner, Admin]`
     (~402.1 KB), so Developer/Operator apps are not listed.
- UI on role failure:
  - Both `AppNotExist` and `NoPermission` map to the same component
    `gr` / `Yr`, whose title/text is `DevConsole_ExternalAppBot_BotNotExist_Error`
    = "该应用不存在" / `DevConsole_Cli_AppNotExist_Error` = "App doesn't exist"
    (~532 KB / ~557 KB / ~786 KB / ~808 KB; strings at ~118.3 KB / ~141 KB).
  - Analytics event records `page_type:"no_permission"` separately from
    `app_not_exist`, so internally distinct but not user-visible.
  - Scope-related helper flows have a different "无法开通权限 / Only app
    developers can configure this app. Please contact them to grant
    permissions." string (`DevConsole_CliAuth_NoAppPermContactDev_Desc`), but
    that is the **scope authorization** page, not the app-registration role
    check.
- Terminal state on role failure: the update flow's `init` returns at the
  `AppNotExist`/`NoPermission` step **without** calling
  `finishAppRegistration(Status: Denied)` (`Qi`/`qu` is only invoked for
  blocked scopes / public-key blocks, ~438.9 KB / ~746.1 KB). Therefore the
  device-code poll likely keeps returning `authorization_pending` until the
  code expires (10 min default), rather than returning a permission error.
- **[doc]/[sdk]** Documented device-flow error codes are only
  `access_denied`, `expired_token`, `invalid_response`, plus intermediate
  `authorization_pending`/`slow_down`:
  Go doc <https://open.feishu.cn/document/mcp_open_tools/integrating-agents-with-feishu/create-an-app-in-one-click-go#error-handling>;
  Java doc error table:
  <https://open.feishu.cn/document/mcp_open_tools/integrating-agents-with-feishu/create-an-app-in-one-click-java>.
- **[doc]** Related API corroboration: publish application requires the user
  to be **owner and administrator** (Submit Custom Application for Release,
  <https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/application-v7/application-v7/application-publish/create>);
  app-config update allows owner/admin/developer
  (<https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/application-v7/application-v7/application-config/patch>),
  but the one-click launcher is stricter: **Owner or Admin only**.

### Conclusion

- Required role for `clientID` update: **app owner or app admin**; developer
  is not enough.
- No documented public error code exists for insufficient role. The launcher
  UI maps insufficient role to the generic "该应用不存在 / App doesn't exist"
  page; poll likely remains pending until expiry. **未验证 / needs live tenant
  test** — test with a developer-role account and observe UI + poll responses.
- Mapping for cola:
  - Do not rely on a poll error code to detect "wrong role".
  - Before generating an update link/QR, always show: "需由应用所有者或应用管理员扫码；开发者身份不足".
  - Map `access_denied` → user denied; `expired_token` → expired/timed out
    (in update mode, append a hint to use an owner/admin account);
    `authorization_pending` until expiry → show "等待扫码/确认".
  - `invalid_response` / unknown errors → generic failure.

---

## 4. Q4 — Publish and admin-approval semantics; readiness verification

### Personal Feishu vs enterprise Feishu

- **[changelog]** Official changelog entry 2023-09-18:
  > 更新飞书个人用户的应用开发流程，使其创建的自建应用均可免审发布（其中应用权限申请后即可立即开通），帮助飞书个人用户便捷地发布和使用应用。
  — <https://open.feishu.cn/changelog?abilityType=Tool&lang=zh-CN>
  So a self-built app created by a personal Feishu user is **免审发布** and
  applied permissions take effect immediately. Expect the one-click created
  app to be immediately published/usable; exact timing/field state still
  needs live confirmation.
- **[doc]** Enterprise custom apps:
  - Publishing changes requires a version and **enterprise administrator
    approval before taking effect**:
    <https://open.feishu.cn/document/best-practices/intro-to-custom-app-review>
    ("等待企业管理员通过审核后，应用即可发布上线").
  - Administrator can exempt a specific app or set review-free rules/policies:
    same page, "企业管理员设置应用免审发布"; admin review can be in admin
    console or Feishu Approval.
  - Custom-app permissions: 免审权限 (immediate) vs 需审核权限 (requires
    version + admin approval):
    <https://open.feishu.cn/document/server-docs/application-scope/introduction>.
  - Test enterprise / test version:
    <https://open.feishu.cn/document/develop-process/test-and-release-app/testing-enterprise-and-personnel-functions>
    says test-version permission/event/config changes take effect without
    version creation/review, and test version and formal version are
    logically separate apps (different app_id/app_secret). **However** the
    one-click launcher explicitly blocks creating from a test enterprise:
    launcher code checks `window.user.isTestTenant` → `TestTenantBlocked`
    (~452.5 KB / ~753.9 KB), string
    `当前为测试企业，无法一键创建应用，请切换至正式企业后重试` /
    "Currently in a test enterprise..." (~118 KB / ~141 KB).
- **[launcher]** One-click publish flow (`app-d4cbd696.js`):
  - Create path `createAppAndPublish` (~429.9 KB): create app via manifest
    template → fetch secret → `publishVersion`.
  - `publishVersion` (~432.4-433.6 KB): create version (version number
    bumped `x.y.(z+1)` or default `1.0.0`), then `postSubmitApply` →
    `commit` (`/v1/publish/commit/:clientId/:versionId`), then polls
    `getAppVersion` **up to 5 times at 1 s** (`Es=1000`, ~404.3 KB):
    - `versionStatus === Audited (2)` → `Published`
    - `versionStatus === Rejected (3)` → `Rejected`
    - else → `AuditPending`
  - The submit flow calls `finishRegistration(Approved)` after publish;
    `isCreateSuccess` treats **Published or AuditPending** as success
    (~447.3 KB), so **credentials are returned even while admin approval is
    pending**.
  - UI strings: `CreateSuccess_Title` "创建成功" vs
    `CreateSuccessReview_Title` "创建成功，正在审核中"; CLI pending text
    `DevConsole_Cli_CreateSuccessReview_Desc`:
    "你可以先复制 App ID 和 App Secret，继续完成 CLI 的配置。审核通过后，即可使用"
    / "You may now copy the App ID and App Secret to finish the CLI setup.
    Once approved, your ..."; wait text
    `DevConsole_Cli_ExternalAppConfigWaitForApproval_Desc`:
    "等待应用审核通过后，即可前往 CLI 使用" / "Once your app is approved,
    you'll be able to use it in the CLI." (~142-145 KB).
  - `Rejected` page: "未通过企业管理员审核，请前往开发者后台修改应用后，重新提交审核"
    / "Please modify your app in the Developer Console based on the feedback
    and resubmit for review." (~132-145 KB).
  - Update existing app while it is under review: launcher shows a confirm
    popup "该应用正在审核中，确定提交后将撤回已提交申请，自动添加此次新增的权限后重新提交审核"
    / "This app is currently under review. Submitting now will combine all
    updates and restart the approval process." (~132-145 KB); internally it
    may call `cancelCommit` then resubmit (~430.4 KB, `withdrawVersion`).
- **[issue]** Lark international registration failure reports mention the app
  may actually be created and published while the registration finish fails
  (not a semantics answer, but a live operational caveat):
  <https://github.com/larksuite/cli/issues/2873>.

### Readiness verification (what cola can poll after credentials arrive)

All endpoints below use `tenant_access_token` unless noted.

1. **App info** — `GET /open-apis/application/v6/applications/:app_id`
   (or `:app_id = me`), query `lang` required (`zh_cn|en_us|ja_jp`).
   Required scope: any of
   `application:application:self_manage` ("管理应用自身资源") or
   `admin:app.info:readonly` ("获取应用信息", 仅自建应用).
   Response fields useful to cola:
   - `data.app.online_version_id` — published online version, empty if none
   - `data.app.unaudit_version_id` — version under review, empty if none
   - `data.app.status` — 0 停用 / 1 启用 / 2 未启用 / 3 未知
   - `data.app.scopes[] {scope, description, level, token_types}`
   - `data.app.creator_id`, `mobile_default_ability`, `pc_default_ability`
   - `data.app.scene_type` (0 自建应用)
   Docs: <https://open.feishu.cn/document/server-docs/application-v6/application/get>
   (`.md`: <https://open.feishu.cn/document/server-docs/application-v6/application/get.md>).
   Error codes: 210503 invalid app_id, 210504 no such app in tenant,
   210505 target app not a custom app, 210506 no such app, 210508
   insufficient permission level.
2. **App version info** — `GET /open-apis/application/v6/applications/:app_id/app_versions/:version_id`
   (query `lang` required). Required scope: any of
   `application:application:self_manage` or
   `application:application.app_version:readonly`.
   Response fields:
   - `data.app_version.status` — 0 未知 / 1 审核通过 / 2 审核拒绝 /
     3 审核中 / 4 未提交审核 (`app_version.version_id`,
     `publish_time`, `create_time`)
   - `data.app_version.scopes[] {scope, description, level, token_types}`
   - `data.app_version.events[]` and `event_infos[]`
   - `data.app_version.ability.bot` — bot capability object presence
   Docs: <https://open.feishu.cn/document/server-docs/application-v6/application/get-2>
   (`.md`: <https://open.feishu.cn/document/server-docs/application-v6/application/get-2.md>).
   Need `version_id` from `online_version_id`/`unaudit_version_id` or
   `GET /open-apis/application/v6/applications/:app_id/app_versions`
   (<https://open.feishu.cn/document/server-docs/application-v6/application/list>).
3. **Tenant scope grant status** — `GET /open-apis/application/v6/scopes`
   (tenant token, **no permission required**):
   - `data.scopes[].scope_name`
   - `data.scopes[].grant_status`: 1 已授权 / 2 未授权
   - error `212100 app not install` if app not installed.
   Docs: <https://open.feishu.cn/document/application-v6/scope/list>
   (`.md`: <https://open.feishu.cn/document/application-v6/scope/list.md>).
   This gives actual tenant authorization state, unlike app/version scopes
   which list configured/applied scopes.

Suggested readiness state machine for cola (to be validated live):
- **Ready/online**: app info `online_version_id` non-empty, `status == 1`,
  app version for `online_version_id` has `status == 1` and (if requested)
  `ability.bot` present, and all required scopes have `grant_status == 1`.
- **Pending admin approval**: `unaudit_version_id` non-empty or version
  `status == 3` (审核中) / `status == 4`; show "待审批", not "创建失败".
- **Rejected**: version `status == 2`; show console/release guidance.
- **Not installed / transient**: `/scopes` returns `212100`, or app/version
  API itself fails with missing permission/invalid state; retry with backoff
  or wait. (Whether app info is callable before approval is **未验证 / needs
  live tenant test**.)

---

## 5. Q5 — Default template drift and exact scope readback

### Does the default template scope list vary over time?

**Yes.** Evidence:

- **[launcher]** The launcher does not hardcode the active template: it calls
  `getManifestTemplates({appManifestTemplateIDs})` (`/v1/manifest/templates`,
  ~359.9 / ~396.3 KB) and builds its config from the response
  (`manifestInfo` → `ns(...)`); the JS arrays (`nt(scene)` at ~171.5-172 KB)
  are only fallbacks if the fetch fails.
- **[docs]** Official one-click overview Appendix has an "agent app
  configuration checklist" — last updated 2026-07-16 — listing **Bot**
  capability, 35 tenant scopes (including `application:application:self_manage`,
  `application:bot.menu:write`, `application:bot.basic_info:read`,
  `application:app_slash_command:read/write`, `im:chat.members:bot_access`,
  `wiki:node:read`, `docs:document.comment:*`, etc.) and user scope
  `offline_access`:
  <https://open.feishu.cn/document/mcp_open_tools/integrating-agents-with-feishu/overview>
  (`.md` mirror: same path + `.md`).
- **[launcher]** The built-in fallback for the default scene differs from
  the docs snapshot: e.g. fallback tenant scopes include
  `im:message:recall` and `docx:document:create` but not
  `application:bot.basic_info:read`, `wiki:node:read`, or
  `application:app_slash_command:*`; fallback user scopes include
  `contact:user.basic_profile:readonly` in addition to `offline_access`
  (~168.5-171.7 KB). This proves the docs checklist is a snapshot, not a
  stable contract.
- **[issue]** Maintainer comment on default preset template drift and the
  `preset:false` switch:
  <https://github.com/larksuite/cli/issues/1651#issuecomment-4833008076>
  ("The `/page/launcher` flow initializes the app from a default **preset
  template**..."), plus release comment
  <https://github.com/larksuite/cli/issues/1651#issuecomment-4893035944>.

### Exact readback endpoints/fields/permissions

| What you need | Endpoint | Field(s) | Permission (tenant token) |
|---|---|---|---|
| Configured/applied scopes on app | `GET /open-apis/application/v6/applications/:app_id?lang=zh_cn` (or `me`) | `data.app.scopes[]`: `scope`, `description`, `level` (1 normal / 2 advanced / 3 super-sensitive / 0 unknown), `token_types[]` (`tenant`/`user`) | Any of `application:application:self_manage` or `admin:app.info:readonly` |
| Version's scopes, events, bot ability, publish status | `GET /open-apis/application/v6/applications/:app_id/app_versions/:version_id?lang=zh_cn` | `data.app_version.scopes[]`, `events[]`, `event_infos[]`, `ability.bot`, `status` (1 audited / 2 rejected / 3 under audit / 4 unsubmitted), `version`, `publish_time` | Any of `application:application:self_manage` or `application:application.app_version:readonly` |
| Actual tenant grant status per scope | `GET /open-apis/application/v6/scopes` | `data.scopes[]`: `scope_name`, `grant_status` (1 granted / 2 not granted); error `212100` if app not installed | **None** (tenant_access_token only) |
| Callbacks | *(not found in public app/version get response)* | — | **未验证 / needs live tenant test**; launcher uses internal `/v1/callback/:clientId`, not public OpenAPI |

- Note the default agent template includes `application:application:self_manage`
  (docs appendix), so default-template apps can read app/version info using
  their own tenant token. If cola uses `preset=false` + exact `addons`, it
  should include `application:application:self_manage` in its own scope list
  if it wants this self-check; otherwise app/version read fails for missing
  scope (the grant-status `/scopes` endpoint still needs no scope).
- `offline_access` is a user-identity scope; cola's bot flow (tenant token)
  does not need it, but the default template includes it (docs appendix).

---

## 6. Protocol details for spec/implementation

### 6.1 Registration endpoint, domains, request encoding

- **Endpoint**: `POST {accounts_domain}/oauth/v1/app/registration`,
  `Content-Type: application/x-www-form-urlencoded`.
  - Feishu default accounts domain: `https://accounts.feishu.cn`
  - Lark accounts domain: `https://accounts.larksuite.com`
  - Source: `oapi-sdk-go/scene/registration/registration.go:19-22,194-200`
    <https://github.com/larksuite/oapi-sdk-go/blob/9e68d3ffc14d3703c910add4e06cb06b790f60a2/scene/registration/registration.go#L19-L22>
  - SDKs always **bootstrap begin on Feishu** `accounts.feishu.cn` by
    default; Lark is reached by polling domain switch on
    `user_info.tenant_brand == "lark"` (Go `registration.go:49-56,105-111`;
    Node `index.ts:224-259`). The CLI comment says "registration protocol
    always bootstraps on Feishu; brand selects the user-facing verification
    host" (`internal/auth/app_registration.go:84-107`).
- **Begin form** (Go `registration.go:156-163`; Node `index.ts:68-75`;
  Python `__init__.py:273-291`):
  ```
  action=begin
  archetype=PersonalAgent
  auth_method=client_secret
  request_user_info=open_id
  ```
  - Official `lark-cli` sends **`request_user_info=open_id tenant_brand`**
    (`internal/auth/app_registration.go:103-107`), which requests both fields;
    Go/Python/Node only send `open_id`. The poll response carries
    `user_info.open_id` and `user_info.tenant_brand` (`types.go:126-137`).
    Recommendation: request `"open_id tenant_brand"` like the CLI, or at
    minimum tolerate/probe `tenant_brand` from the response; live tenant
    confirm both Feishu and Lark.
- **Optional `action=init`**: Python SDK calls `POST action=init` first and
  expects `supported_auth_methods` to contain `"client_secret"`
  (`lark_oapi/scene/registration/__init__.py:276-283,338-345`). Go/Node/Java
  do not call `init`. Not required by official docs; harmless capability
  probe if desired.
- **HTTP status handling**: `authorization_pending` / `slow_down` etc. can be
  returned with **HTTP 400** (Node comment, `scene/registration/index.ts:59-65`);
  Go/CLI ignore status after JSON decode. Cola must parse the JSON body on
  4xx rather than treating HTTP 400 as a transport failure.

### 6.2 Begin response, interval/expiry, poll states, domain switch

- **Begin response fields** (`oapi-sdk-go/scene/registration/types.go:117-124`):
  `device_code`, `verification_uri_complete`, `verification_uri`, `user_code`,
  `interval` (seconds), `expire_in` (seconds).
  - Protocol spelling is **`expire_in`**; CLI accepts legacy `expires_in`
    fallback (`internal/auth/app_registration.go:144-151`); Python/Node
    actually read `expires_in` (`__init__.py:294-295`, `index.ts:250-258`).
    Recommendation: parse `expire_in` first, fall back to `expires_in`.
  - Defaults when missing/non-positive: `interval = 5`, `expire_in = 600`
    (10 min): Go `registration.go:25-26,227-239`; Node `index.ts:250-258`;
    Python `__init__.py:294-295`; docs overview says link valid 10 minutes,
    single-user single-use.
- **Verification URL**: consume server-returned `verification_uri_complete`
  (currently `https://open.feishu.cn/page/launcher?...` or Lark domain) and
  append query params; SDKs set `from=sdk`, `tp=sdk`,
  `source=sdk-name` or `sdk-name/{source}`:
  - Go `source` default `"go-sdk"` → `go-sdk/{source}` (`registration.go:17,247-254`);
  - Python default `"python-sdk/..."` (`__init__.py:179-187`);
  - Node default `"node-sdk/..."` (`index.ts:228-231`);
  - Java `"java-sdk/..."` and docs.
  Do not hardcode `/page/launcher`; use the returned
  `verification_uri_complete`. Note `lark-cli` currently constructs
  `/page/cli?user_code=...` for its own flow
  (`internal/auth/app_registration.go:158-162`), but the SDK/one-click
  addons/preset/clientID contract is the `/page/launcher` path.
- **Poll form** (`registration.go:182-187`):
  ```
  action=poll
  device_code=<device_code>
  ```
- **Poll success response**: `client_id`, `client_secret`,
  `user_info {open_id, tenant_brand}` (`types.go:126-137`). Success requires
  **both** `client_id` and `client_secret` non-empty; responses with neither
  error nor both credentials keep polling (Go/CLI/Node; Python raises unknown
  error for unexpected shape).
- **Intermediate states**:
  - `authorization_pending` → status `polling`, keep polling.
  - `slow_down` → add **+5 seconds** to interval (`registration.go:124-129`;
    Node `index.ts:191-193`; Python `__init__.py:318-320`), status
    `slow_down` with new interval; CLI caps at 60 s
    (`internal/auth/app_registration.go:34,303-305`).
- **Terminal states/errors**:
  - `access_denied` → `AccessDeniedError` / code `access_denied`.
  - `expired_token` → `ExpiredError` / code `expired_token` (CLI also maps
    `invalid_grant` to expired).
  - Local deadline expiry (`expire_in`) → code `expired_token` / timed out
    (Go `registration.go:72-90`; Node timer `index.ts:147-149`; Python
    `__init__.py:300-324`).
  - Unknown non-empty `error` → `RegisterAppError {code, description}`;
    `error_description` is human text.
  - Empty `error` and no credentials → keep polling (Go comment
    `registration.go:144-146`; Node `default` falls through).
- **Scheduling**: first poll is immediate; wait `interval` before subsequent
  polls (Go `waitBeforePoll` `registration.go:78-95`; Node `poll()` called
  immediately then setTimeout `index.ts:131-136,213`; CLI same). Python waits
  `interval` after each response including the first (`__init__.py:304-322`)
  — minor SDK difference; spec should use first poll immediate.
- **Lark domain switch**:
  - When a poll response contains `user_info.tenant_brand == "lark"` (once),
    switch polling base URL to `https://accounts.larksuite.com` (or configured
    `LarkDomain`), emit `domain_switched`, and poll again **immediately**
    (do not wait another interval). Source: Go `registration.go:105-111`
    (sets `waitBeforePoll=false`), Node `index.ts:167-174` (calls `poll()`
    directly), Python `__init__.py:208-213`, CLI
    `internal/auth/app_registration.go:257-272`.
  - CLI is stricter: final credentials whose `tenant_brand` contradicts the
    issuing domain are treated as protocol violation
    (`cli_app_registration.go:287-294`).
  - `tenant_brand` values: `"feishu"` or `"lark"` (docs return value table).

### 6.3 Verification URL query parameters, `addons` shape & encoding

- **Query params added to `verification_uri_complete`**:
  - `from=sdk`, `tp=sdk`, `source=<sdk>[/<caller-source>]` (Go/Java/Python/Node).
  - `name` / `desc` / `avatar` (app preset prefill):
    - `avatar` repeated query param, 1–6 entries (`avatarMaxCount=6`);
      values must be non-empty URLs; page handles formats/display.
    - `name` and `desc` support `{user}` placeholder, resolved by web page;
      values are raw and URL-encoded in query.
    - Source: `types.go:19-37`; Go `registration.go:241-298`; Python
      `__init__.py:140-165`; Node `index.ts:19-47`.
  - `addons=<gzip-base64url-json>` when `addons` present.
  - `createOnly=true` **only** when literal boolean true; page checks literal
    `"true"` and treats anything else as absent (`registration.go:265-267`;
    Node `index.ts:238-242`).
  - `clientID=<app_id>` when updating an existing app (`registration.go:268-273`;
    Node `index.ts:243-247`). If both `createOnly=true` and `clientID` are
    present, page gives `createOnly` precedence and hides existing-app entry;
    SDKs still pass both through if both set
    (`index.ts:243-247`, Java doc parameters).
- **`addons` JSON shape** (`types.go:43-92`):
  ```json
  {
    "preset": false,
    "scopes": { "tenant": ["im:message:send_as_bot"], "user": ["calendar:calendar:read"] },
    "events": { "items": { "tenant": ["im.message.receive_v1"], "user": [] } },
    "callbacks": { "items": ["card.action.trigger"] }
  }
  ```
  - Top-level allowed keys only: `preset`, `scopes`, `events`, `callbacks`
    (node-sdk addons.ts:13-30, 52-55; Python `__init__.py:41-43`).
  - Only 5 public config types: tenant/user scopes, tenant/user events,
    callbacks. Sensitive config (`security.*`, event request URL, encrypt
    keys) cannot travel through `addons`; use update app config OpenAPI
    (Java doc notes; `types.go:39-42`; Go/Python docs).
  - Additive only: items merge on top of base template; base permissions
    cannot be removed (docs/Java/Python/Node READMEs; `addons` is incremental).
  - Empty increments valid **only** when `preset:false`; otherwise must have
    at least one scope/event/callback item. Each list item must be non-empty
    string; unknown names are ignored by the confirm page (docs Python notes,
    Java doc notes; Go `addons.go:71-74,131-142`).
  - `preset`: omitted/`true` = platform default template (no `preset` key when
    omitted); `false` = minimal base template (bot capability only) and empty
    increments allowed (`types.go:43-55`; `addons.go:43-45,71-81`; Java doc).
- **Encoding pipeline** (fixed by platform; docs/SDK):
  1. Normalize/validate object, drop omitted fields.
  2. Compact JSON UTF-8.
  3. gzip.
  4. base64url **without padding** (`RawURLEncoding`, `+`→`-`, `/`→`_`,
     strip `=`).
  - Go: `json.Marshal(map)` (compact, map keys sorted lexicographically:
    `callbacks`, `events`, `preset`, `scopes`), `gzip.NewWriter` default,
    `base64.RawURLEncoding` — `addons.go:11-33`.
  - Python: `json.dumps(..., ensure_ascii=False, separators=(",", ":"))`,
    `gzip.compress(..., mtime=0)`, `urlsafe_b64encode(...).rstrip("=")` —
    `__init__.py:108-111`.
  - Node: `JSON.stringify`, `gzipSync`, base64 → replace +/ → -_ → strip `=`
    — `scene/registration/addons.ts:120-135`.
  - Go tests assert encoded value contains none of `+ / =` and round-trips
    (`registration_test.go:270-296`). For byte-identical fixtures to Go SDK,
    use Go's sorted-map JSON + default gzip writer + RawURLEncoding; note
    other SDKs produce different compressed bytes (JSON key order/mtime
    differs) while decoding to the same shape.
  - Launcher page side observations (`app-d4cbd696.js` ~450.7-452.4 KB):
    rejects encoded `addons` query > 262144 chars and decoded JSON > 1048576
    chars; invalid shape logs warning and falls back to no-addons; drop
    invalid non-boolean `preset`; filters scopes/events/callbacks against
    platform catalog and template base.

### 6.4 `createOnly` / `clientID` behavior and update semantics

- `createOnly=true` (query literal `"true"`): landing page only allows creating
  a new app and hides existing-app selection; takes precedence if `clientID`
  also supplied (SDK docs Java/Python/Go/Node; launcher `isCreateOnly` at
  ~452.5 KB / ~753.9 KB).
- `clientID=<app_id>`: enters update mode (`mode = Update`) — launcher shows
  existing app config, diffs what `addons` adds, user confirms; update flow:
  - requires scanner role Owner/Admin (§3);
  - if existing app lacks bot ability, launcher enables it (`postEnableBot`);
  - adds missing scopes/events/callbacks (does not remove base or existing
    config);
  - if app has an in-review version, withdraws current commit / warns and
    merges all changes then resubmits review;
  - creates/updates a version and commits it; polls version status five times
    at 1 s; returns credentials regardless of `AuditPending` vs `Published`
    (launcher ~430-433 KB, ~461-462 KB).
- The registration poll response does not include a separate approval status;
  approval status must be checked through app/version APIs (§4).

### 6.5 `POST /open-apis/application/v6/scopes/apply`

- **Endpoint**: `POST https://open.feishu.cn/open-apis/application/v6/scopes/apply`
  with `Authorization: Bearer <tenant_access_token>`.
- **Required scope**: **None** (支持自建应用、商店应用). Frequency: special
  limit. No request body/parameters are documented; Go SDK `Scope.Apply`
  sends empty POST and sample calls `Apply(ctx)` with no args:
  - Docs: <https://open.feishu.cn/document/application-v6/scope/apply>
    (`.md`: <https://open.feishu.cn/document/application-v6/scope/apply.md>).
  - Go `service/application/v6/resource.go:728-757` and sample
    <https://github.com/larksuite/oapi-sdk-go/blob/v3_main/sample/apiall/applicationv6/apply_scope.go>.
- **Eligibility / limits** (docs):
  - Applies to the application's API permissions that require admin review;
    sensitive permissions that cannot be applied for fail with `212001`.
  - Same tenant: other employees' applications for authorization for the
    **same application + same version** cannot exceed **10 times** total
    ("其他员工在一个应用的同一个版本向管理员申请授权的次数不能超过 10 次").
  - High-sensitivity remaining unauthorized permissions cannot be applied
    (`212001 only super scope unauthorized`).
  - Empty unauthorized set (`212002 unauthorized scopes were empty`) means
    tenant already granted all required scopes.
  - Error codes: `212001` only super scope unauthorized; `212002`
    unauthorized scopes were empty; `212003` approval over limit; `212004`
    duplicate apply.
  - The issue's characterization — apply only for permissions already added
    to an app version but not yet authorized, max 10 per tenant/app version,
    high-sensitivity cannot apply — matches these docs/error codes; **the
    public page does not spell out "already in version" in prose**, so treat
    the exact eligibility set as partially inferred / live-test when wiring
    the "待审批" path.
- **Request body**: unlike typical apply APIs, docs currently show no body;
  if later console endpoints need scope list, verify live; do not invent a
  body field.

---

## 7. Evidence status table

| Claim | Status | Evidence |
|---|---|---|
| Registration endpoint/domains `accounts.feishu.cn` / `accounts.larksuite.com` + `/oauth/v1/app/registration` | **Verified** | Go SDK `registration.go:19-22`; docs |
| Begin/poll form fields and success/error response shapes | **Verified** | Go SDK `types.go:117-137`, `registration.go:156-200`; Node/Python |
| `interval` default 5s, `expire_in` default 600s, `slow_down` +5s | **Verified** (field spelling discrepancy: Go `expire_in`, Python/Node read `expires_in`, CLI accepts both) | Go `registration.go:25-26,124-129,227-239`; CLI `app_registration.go:144-151`; Python/Node |
| HTTP 400 still carries RFC 8628 JSON errors | **Verified** | Node `index.ts:59-65` (official SDK comment); Go ignores status |
| `tenant_brand=lark` triggers one-time switch to Lark accounts domain + immediate re-poll | **Verified** | Go `registration.go:105-111`; Node `index.ts:167-174`; Python; CLI |
| `verification_uri_complete` + `from=sdk&tp=sdk&source=...`; `avatar` max 6, `name`/`desc` with `{user}` | **Verified** | Go `registration.go:241-298`; `types.go:19-37`; Python/Node |
| `addons` shape/whitelist; only 5 public config types; additive; preset semantics; empty valid only preset=false | **Verified** | Java doc; Go `types.go:43-92`, `addons.go`; Node/Python |
| `addons` encoding JSON→gzip→base64url(no pad) | **Verified** | Go `addons.go:11-33`; Python `__init__.py:108-111`; Node `addons.ts:120-135` |
| `preset=false` = minimal base template **bot capability only, no business scopes** | **Partially verified** — explicit in official Java doc; not tenant-tested; other SDK docs don't enumerate capability | Java doc/README; launcher `minimal` template + update `postEnableBot` |
| Existing-app update returns **original** secret, no rotation | **Partially verified / 未验证 for runtime** — docs silent; launcher reads secret via `/v1/secret/:clientId` read endpoint and never calls reset; live test compare | Launcher `app-d4cbd696.js` ~359.9, 420.5, 429.3-430.4, 438.2, 473 KB; open PR #2322 |
| Update requires Owner (1) or Admin (2); Developer (4) / Operator (8) rejected | **Verified** in official launcher JS; protocol-level error code **未验证** | Launcher ~349.9, 402.1, 454.7, 462.8, 754.8 KB |
| Insufficient-role error mapping to "ask owner/admin to scan" | **未验证 / needs live tenant test** — no public error code; launcher shows "该应用不存在" for both AppNotExist and NoPermission; role-failure path doesn't call finish Denied so poll likely stays pending | Launcher ~438.9, 454.7, 532, 746.1 KB; SDK error list |
| Personal Feishu self-built apps免审发布 + permissions immediate | **Verified** (changelog); exact one-click runtime timing **needs live test** | <https://open.feishu.cn/changelog?abilityType=Tool&lang=zh-CN> |
| Enterprise custom app release requires tenant admin approval by default; admin can set免审 per app/policy | **Verified** | <https://open.feishu.cn/document/best-practices/intro-to-custom-app-review>; <https://open.feishu.cn/document/server-docs/application-scope/introduction> |
| One-click flow creates version + submits release; returns credentials even when approval pending; page distinguishes Published/AuditPending/Rejected | **Verified** in official launcher JS | Launcher ~400.6, 432.4-433.6, 447.3, 459.4 KB; UI strings ~132-145 KB |
| Test enterprise cannot one-click create | **Verified** in launcher JS/UI strings | Launcher ~452.5, 753.9 KB; strings ~118/141 KB |
| Readiness endpoints/fields: app info `online_version_id`, `unaudit_version_id`, `status`, `scopes[]`; version `status`, `ability.bot`, `events[]`, `scopes[]`; `GET /scopes` `grant_status` | **Verified** for docs/fields/permissions; actual values/availability before approval **needs live test** | docs pages listed §4/§5 |
| Default agent template scope list can drift; launcher fetches server templates; docs appendix vs launcher fallback already differs | **Verified** | Launcher ~171.5-172, 396.3 KB; docs appendix; issue #1651 |
| Callback list readback via public API | **未验证 / needs live tenant test** — not in app get / app version get docs; launcher uses internal `/v1/callback/:clientId` | docs get/get-2; launcher API map |
| `scopes/apply` no required scope; no documented body; max 10 per tenant/app version; errors 212001-212004 | **Verified** for docs/errors; exact post-body/eligibility set **partially inferred** | <https://open.feishu.cn/document/application-v6/scope/apply>; Go SDK resource.go:728-757 |

---

## 8. What remains for a live tenant test

Explicitly **未验证 / needs live tenant test**:

1. **Minimal-base bot capability (Q1)**: create apps with `preset=false` (+
   precise `addons`) in both a personal Feishu tenant and an enterprise
   Feishu tenant, and in Lark; read back version info `ability.bot` and try a
   bot API (send message / tenant token) to confirm bot is enabled. If it is
   not, confirm fallback (default template or console toggle). Also check
   whether `preset=false` permits an app with no scope/event/callback and
   whether bot works before/after admin approval.
2. **Existing-app secret rotation (Q2)**: create an app, record `app_secret`,
   run update flow with `clientID=<app_id>` (adding a harmless item), compare
   poll-returned `client_secret` and old secret; verify old secret still
   authenticates. Also test `secretRestricted` behavior if applicable and an
   app with an in-review version.
3. **Update permission roles and error surface (Q3)**: test scanning with
   app Owner, app Admin, app Developer, app Operator, and non-member; record
   exact page message, whether poll returns `access_denied` / stays
   `authorization_pending`, and what happens on timeout. This decides whether
   cola can map any wire error to "ask someone with permission to scan".
4. **Personal vs enterprise publish/approval + readiness (Q4)**: create an
   app in personal Feishu and confirm it becomes `online_version_id` /
   version `status=1` immediately without admin action; create in enterprise
   with review required and with免审 configured; record `status`,
   `online_version_id`, `unaudit_version_id`, version `status`, and whether
   app info/version APIs are callable while pending; verify
   `GET /application/v6/scopes` `grant_status` transitions and error
   `212100` pre-install; test update while under review (withdraw/resubmit).
   Also check Lark tenant behavior and test-enterprise block.
5. **Default template drift and exact readback (Q5)**: capture the actual
   scopes/events/callbacks returned by the live manifest template / created
   app in both Feishu and Lark and over time; verify `self_manage` readback
   with default template and with `preset=false` + explicit `self_manage`;
   check whether callbacks (`card.action.trigger`) can be read via any public
   API or only functionally tested.
6. **Protocol edge cases**:
   - `request_user_info`: compare `open_id` vs `open_id tenant_brand` on
     Feishu/Lark;
   - begin response field spelling (`expire_in` vs `expires_in`) on real
     server;
   - HTTP status/body for `authorization_pending` / `slow_down` (likely 400
     JSON per Node comment) and exact `error_description` texts;
   - Lark domain switch timing and whether the first Lark poll returns
     `tenant_brand` alongside `authorization_pending`;
   - verification URL host/path on Lark and whether `addons`/`createOnly`/
     `clientID` are honored on `/page/launcher` in both regions;
   - `scopes/apply` empty POST behavior and actual 10-attempt counting.

---

## 9. Spec/implementation implications (short)

- Use `preset=false` + one single scope/event/callback constant list (as issue
  #1248 requires) **and include `application:application:self_manage`** if
  cola wants to self-read configured scopes/events/init; confirm bot
  capability via `ability.bot` after creation; do not silently fall back to
  default template unless live test disproves minimal-base bot.
- Treat update mode as privileged: pre-warn "app owner or admin must scan";
  expect original secret (no rotation per official frontend; still compare in
  live test); no reliable insufficient-role error code exists today.
- After poll success, always persist credentials first, then determine
  readiness via app/version/scopes APIs; treat `unaudit_version_id` /
  version status 3 as **pending approval**, not creation failure, and show
  approval-waiting copy with console/review link.
- Never assume the default template scope list; read back actual
  scopes/events/ability and tenant grant_status after creation.
- Parse all RFC 8628 JSON bodies regardless of HTTP 400; accept both
  `expire_in` and legacy `expires_in`; default interval 5 s / expiry 600 s;
  first poll immediate; `slow_down` adds 5 s; switch accounts domain once on
  `tenant_brand=lark` and re-poll immediately; errors: `access_denied`,
  `expired_token` terminal, unknown error typed.
