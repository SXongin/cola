# R2 — Live tenant check results for Feishu Device Flow

- **Ticket**: #1248 · **Date**: 2026-12-14
- **Environment**: one real Feishu account that can create bots, personal account + personal enterprise available. The app creation confirmation page worked with a prefilled app name; created apps were immediately online (published) with all requested scopes granted, so the environment behaved as a review-free/personal tenant. The developer console screenshot shows the organization name **"用户902645的组织"** (account owner/creator, role 所有者), with the banner that self-built apps are internal-only and publishing normally requires enterprise administrator review; created test apps show 已启用/已发布. The Feishu admin console confirms this is an **unverified** organization on **飞书基础免费版**: organization name "用户902645的组织" (未认证), enterprise id `FM4A6L71GG`, 1 total member, 0 departments, 1 super admin and 1 sub-admin (the account creator is the administrator). It is therefore an unverified personal/free organization (enterprise-shaped tenant without verification or a second admin), not a verified enterprise; no separate formal-enterprise tenant with independent admin review was available. The release-approval path with an independent administrator therefore remains untested; the immediate publish seen here happened in a single-member admin-owned free organization.
- **Method**: temporary local script (`/tmp/opencode/feishu_live_check.py`, not committed) called `POST /oauth/v1/app/registration` (`action=begin` / `action=poll`) and queried the app with the returned tenant token. All created apps are disposable test apps. No cola config or Access List was touched. Secrets stayed in 0600 files under `/tmp/opencode/feishu-check/` and are not reproduced here.

## Summary

| Test | Result | Status |
|---|---|---|
| 1. `preset=false` minimal base + bot capability | Created `cola-live-minimal` with `preset=false`, exact tenant scopes (including `application:application:self_manage`), `im.message.receive_v1` event and `card.action.trigger` callback. Poll returned `client_id`, `client_secret`, `user_info.open_id` and `user_info.tenant_brand=feishu`. App info showed `online_version_id` set, `status=1`, `ability.bot={}`, 8 scopes, version `status=1`, event `im.message.receive_v1`; `GET /application/v6/scopes` returned `code=0` with 8/8 `grant_status=1`; `GET /bot/v3/info` returned `code=0`. | **Verified in this tenant** |
| 2. Update mode secret rotation | Second Device Flow with `clientID=<app_id>` and only `application:bot.menu:write` added to `addons`. Returned `app_id` unchanged, returned `client_secret` byte-identical to the original (32 chars), both old and new secret obtained `tenant_access_token` (`code=0`). App scopes 8→9, new online version, still `status=1` / `ability.bot={}` / 9/9 granted. | **Verified in this tenant: no rotation** |
| 3. Update-mode role matrix | Only one account (the app Owner) was available; Admin / Developer / Operator / non-member scans were not run. | **Not tested** |
| 4. Publish / admin approval | Both created apps (new and updated) were immediately online (`status=1`, `online_version_id` set, `unaudit_version_id` null, version `status=1`, all scopes granted). The pending → admin-approved transition was not observed because this tenant did not require review. | **Ready/immediate path verified; enterprise review path still untested** |
| 5. Template drift / scope & event / callback readback | Created `cola-live-default` without `addons`/`preset=false`. It came back with 36 scopes (including `offline_access`, `cardkit:card:write/read`, `im:message:send_multi_users`, `application:bot.menu:write`, etc.), 6 events, `ability.bot={}`, all 36 granted. This differs from the static docs snapshot/launcher fallback -> template drift confirmed. App info also returned `callback_info: {callback_type: "websocket", subscribed_callbacks: ["card.action.trigger"]}` for both apps, so **callbacks are readable via `GET /applications/:app_id`** in this tenant (corrects R1's "not found in public docs"). | **Verified in this tenant** |

## Protocol observations (live, corrects/extends R1)

- **Begin response**: `interval=5`, **`expires_in=3600`** (1 hour; the field returned by the server was `expires_in`, not `expire_in`). `verification_uri_complete` contained `https://open.feishu.cn/page/launcher?user_code=...`.
- **Prefill query params worked**: `name` prefilled the app display name on the confirmation page; `createOnly=true`, `addons=<gzip+base64url>`, `clientID=<app_id>`, `from`/`tp`/`source` were accepted.
- **`request_user_info=open_id tenant_brand`** returned both `user_info.open_id` and `user_info.tenant_brand="feishu"`.
- **Polling before confirmation**: HTTP **400** JSON `{"error":"authorization_pending","error_description":"","code":20094}`.
- **Polling too frequently**: HTTP **400** JSON `{"error":"slow_down","error_description":"The client is polling too frequently. Please slow down and retry later.","code":20095}`.
- **Poll success**: HTTP **200** with `client_id`, `client_secret`, `user_info`.
- **Update with `preset=false` + incremental addons**: accepted; existing scopes/events were preserved and the new scope was added; secret unchanged.
- **Default template with no `addons` query**: accepted; created a full-template app (36 scopes, 6 events).
- **`GET /open-apis/tenant/v2/tenant/query`**: returned HTTP 400 `code=99991672` requiring `tenant:tenant:readonly`, which is not in the minimal manifest. If cola ever wants tenant metadata, that scope must be added explicitly; it is not needed for setup/readback.
- **App info fields observed**: `online_version_id`, `unaudit_version_id`, `status`, `scopes[]`, `callback_info.callback_type`, `callback_info.subscribed_callbacks[]`; version info fields: `status`, `ability.bot`, `scopes[]`, `events[]`, `event_infos[]`.

## What remains unverified

1. Role matrix and wrong-role error surface (Admin vs Developer vs Operator vs non-member; whether poll stays `authorization_pending` or maps to `access_denied`).
2. Enterprise tenant with admin review enabled: `unaudit_version_id`/version `status=3` while pending, app/version API readability during review, admin approval transition, and update-while-under-review behavior.
3. Lark tenant (`tenant_brand=lark` domain switch and Lark launcher page).
4. `access_denied` / `expired_token` terminal error shapes (not triggered; the protocol fields are from R1).
5. Whether callback readback is always present for older/other apps (observed for these new apps).
