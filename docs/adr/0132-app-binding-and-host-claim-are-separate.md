# App Binding and Host Claim are separate acts; the machine reissues the Host

> **Amends ADR-0035**: the Claim is still the one act that writes the Host into the Access List, but it is no longer a single lifetime act — machine-local authority may reissue it, and a Feishu **App Binding** is not a Claim.

Feishu's Device Flow can create or update a bot and return the scanning user's `open_id` in one go, so the obvious setup flow makes the scanner the Host. But scanning proves control of the Feishu app, while being the Host means operating this machine and everything cola can reach on it. Those are different powers, often held by different people, and the Host must be replaceable later without transferring app ownership. We make the two facts independent: **App Binding** handles credentials; **Claim** handles the Host and is always authorized from the machine.

## Context

- ADR-0035 defines the Host as the single admitted Principal in the machine-local Access List, named by a one-time claim code printed at startup and redeemed in a Feishu p2p `/claim <code>`. ADR-0081 rejects a CLI `/claim` because the terminal does not know the Feishu `open_id`; the open_id must come from a Feishu action.
- A Feishu app can have developers and admins who never touch the machine cola runs on. Conversely, the person operating the machine may not be able to administer the app. The issue #1248 proposal would collapse both into the Device Flow scanner.
- The machine-local filesystem is already the root of trust for cola: whoever can edit the config or Access List can change what cola runs. A machine-local reset therefore adds no new boundary; the Feishu action (code redemption or explicit local-TTY confirmation) is how a Principal's `open_id` enters the Access List.

## Decision

1. **App Binding is its own act.** Creating or updating the Feishu app and writing its credentials into cola's config is App Binding. Creating a new app needs the scanning account's app-creation ability; updating an existing app requires the scanner to be the app's **Owner or Admin** (Developer and Operator are refused). It writes no Host to the Access List. The Device Flow scanner's `open_id` may be displayed to confirm who scanned a local flow, but it grants nothing by itself.
2. **Host authority is machine-local.** The Host is named only by a Claim authorized from the machine. A Claim takes one of two forms: a one-time code minted on the machine and redeemed in a Feishu p2p `/claim <code>`, or — after an App Binding in an interactive local TTY when cola is unclaimed — an explicit local confirmation naming the scanner identity Feishu returned to that flow. Non-interactive flows never auto-claim, and declining leaves cola unclaimed with the normal claim-code path; no arbitrary `open_id` copied by hand is accepted.
3. **The machine reissues the Host.** A machine-local reset returns the Access List to unclaimed (still refusing a file whose declared version this build does not support) and makes a fresh claim code available — restarting a running cola or printing it at the next start. Any Feishu Principal who redeems that code becomes Host, with no ownership or admin rights over the bot; the previous Host loses access. Implementation is split from the Device Flow setup work in #1248.
4. **Existing unclaimed installs use `/claim`.** An install that already has `[feishu]` but no Host needs no app update or Device Flow just to claim; its existing claim code is enough. `/claim` remains the fallback for all setups.

## Consequences

- App credentials and Host identity are stored in different places and can change independently: replacing the Host never rewrites app credentials, and changing app developers/admins never changes the Host.
- A QR link or shared terminal that lets someone bind an app cannot silently take over the machine; the local operator must confirm a Host Claim.
- The Device Flow scanner `open_id` is display/confirmation input, not authority by itself; it becomes Host only through an explicit local Claim and is not persisted otherwise.
- The Access List still holds exactly one Host; no multi-Host, roles, or sharing are added (ADR-0036 stays deferred).
- A local reset command reuses the existing claim-code redemption rather than writing an `open_id` directly, preserving ADR-0081's rule that the Feishu identity enters from Feishu.

## Alternatives considered

- **Device Flow scanner becomes Host automatically**: rejected — app admin access would grant machine operation, and a shared/forwarded QR would bind the machine to whoever scanned; it also locks the Host to the app's administrators.
- **Local CLI writes the Host's `open_id` directly**: rejected by ADR-0081 — the terminal does not have the Feishu identity; code redemption captures it from the user's Feishu action.
- **Only the current Host may transfer in Feishu**: rejected as the primary path — a lost or replaced Host could not hand over; a local reset also covers that case. A Feishu-side transfer could be added later on top of the same model.
- **Re-running Device Flow to change the Host**: rejected — it couples machine ownership to app administration again.
