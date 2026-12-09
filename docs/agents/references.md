# Reference materials

For any work touching the OpenCode server API, Feishu card/WS integration, or
the bridge protocol, consult these first. They are the primary sources; the code
in `src/` follows them. `AGENTS.md` points here.

## Source trees (upstream repos; a local checkout is a snapshot)

The authoritative source is upstream. A sibling checkout on this host is a
snapshot that may lag; where this repo pins a version (OpenCode), read that
version rather than the checkout.

- **OpenCode source** (HTTP Server API, SSE, permissions, SDK): <https://github.com/anomalyco/opencode>
  - The pin is the live suite's, not a checkout: read the `version` default in
    `.github/actions/install-opencode-v1/action.yml` and `install-opencode-v2/action.yml`
    (V1 and V2 are separate pins), then fetch that tag in a scratch clone.
  - The two generations have different trees. V1 (`1.18.x`) keeps the server and
    session code in `packages/opencode/src/` (`server/`, `session/`); V2 (`2.0.x`)
    drops that package and splits the same code into `protocol` (route groups, API
    schema), `server` (handlers, route assembly) and `core` (session prompt, runner,
    message state, projections), with wire types in `schema` and generated types
    in `client`. `ls packages/` at the pinned tag is the check; this file keeps no
    per-file list.
  - An existing checkout is fine for browsing; check `git describe --tags` against
    the pin before trusting a version-dependent claim.
- **cc-connect source** (Go, Feishu bot integration reference): `/root/workspace/dev/cc-connect`
  - Feishu platform + card building: `platform/feishu/`, `core/card.go`, `core/engine.go`
- **OpenChamber source** (web client that works end-to-end): `/root/workspace/dev/openchamber`
  - OpenCode proxy: `packages/web/server/lib/opencode/proxy.js`
  - Prompt dispatch: `packages/web/server/lib/openchamber-sessions/routes.js`
  - Event reducer (what UI renders): `packages/ui/src/sync/event-reducer.ts`
- **Lark Go SDK** (Feishu WS pbbp2 binary protocol reference): `/root/go/pkg/mod/github.com/larksuite/oapi-sdk-go/v3@v3.5.3/ws/`

## Feishu / Lark official docs

- Feishu card callback: https://open.feishu.cn/document/feishu-cards/card-callback-communication
- Feishu message card overview: https://open.feishu.cn/document/server-docs/im-v1/message-card/overview
- Feishu card JSON 2.0 component catalog: https://open.feishu.cn/document/feishu-cards/card-json-v2-components/component-json-v2-overview (what a card can hold — no file picker, no tree, no cascading/dynamic options)
- Feishu card JSON 2.0 structure: https://open.feishu.cn/document/feishu-cards/card-json-v2-structure
- Feishu embed web app in workbench: https://open.feishu.cn/document/embed-web-app-into-feishu-workbench/introduction

## OpenCode official docs

- OpenCode HTTP server API (canonical endpoints, paths, payloads): https://opencode.ai/docs/zh-cn/server/
- OpenCode SDK: https://opencode.ai/docs/sdk/
