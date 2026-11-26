# Multi-tenancy and self-serve billing — plan

Goal: Steve becomes a commercial service. A stranger signs in, creates an
organization, starts a 7-day trial, gets a dedicated phone number and calls
their own assistant, all without anyone on our side doing anything. After the
trial the organization pays 100 USD/month through Stripe.

## What is single-tenant today

- **Auth** — `require_auth` (`src/handlers/auth.rs`) checks a Google token
  against `ALLOWED_EMAILS`. There is no user record; every login sees everything.
- **Data** — all nine Firestore collections are global (`src/services/db.rs`).
  `callers/{phone}` and `calendar_tokens/{label}` collide across customers.
- **Telephony** — one Twilio number and one `AGENT_PROFILE_ID` from env.
  `/incoming-call` ignores the dialed `To` number.
- **Trust** — Twilio webhooks are not signature-checked and `/media-stream`
  trusts the custom parameters it is sent. With several tenants, anyone who can
  open a WebSocket could claim any org and talk to its memories.
- **Calendar** — OAuth is gated by a shared setup secret, `state` is the bare
  label, and booking hardcodes `"personal"` (`calendar_tools.rs:409`).

## Target data model

```
users/{google_sub}            email, name
invites/{token}               org_id, email, role, expires_at
phone_numbers/{e164}          org_id, twilio_sid, profile_id, state     ← inbound routing table
stripe_customers/{cus_id}     org_id                                     ← webhook → org lookup
stripe_events/{evt_id}        processed_at                               ← webhook idempotency
orgs/{org_id}                 name, timezone, created_by, onboarding_step,
                              billing { stripe_customer_id, stripe_subscription_id,
                                        status, trial_end, current_period_end, exempt }
  members/{google_sub}        role: owner | member
  agent_profiles, callers, call_sessions/{sid}/messages,
  memories, assignments, calendar_tokens, bookings, bot_call_groups
```

- Tenant data lives in subcollections under the org, not in top-level
  collections with an `org_id` field. Every `db::` function takes an org scope,
  so a forgotten filter cannot leak data.
- The API moves to `/api/orgs/:org_id/...`. An Axum extractor resolves the
  user, checks membership and yields an `OrgContext`; handlers get an
  org-scoped DB handle only through it.
- A number maps to one org and one agent profile. An org can later hold several
  numbers with a different agent on each; the subscription includes one.
- The Stripe Customer belongs to the org, not to a user, so billing survives
  the owner leaving.

## The self-serve path

| Step | User sees | Server does |
|---|---|---|
| 1. Sign in | Google button, open to anyone | Upsert `users/{sub}` |
| 2. Create org | Company name, time zone | Create org, owner membership, Stripe Customer, template agent profile |
| 3. Start trial | Redirect to Stripe Checkout, card entered, nothing charged | Checkout Session, `mode=subscription`, 7-day trial |
| 4. Get number | Pick an area code, see the number | On the `checkout.session.completed` webhook: buy a Twilio number, point its voice webhook at us, write `phone_numbers/{e164}` |
| 5. Shape the agent | Agent name, voice, two lines about the business | Fill the template profile |
| 6. First call | "Call +1… now", transcript appears live | Normal inbound call, routed by `To` |

`orgs.onboarding_step` records progress so a closed tab resumes where it left
off. An invited user skips steps 2–6 and lands in the existing org.

## Billing design (Stripe)

**Catalog** — one Product ("Steve Assist") with one recurring Price of
100 USD/month. The price id comes from env (`STRIPE_PRICE_ID`).

**Trial** — Stripe Checkout in subscription mode with
`subscription_data.trial_period_days = 7`. The card is collected up front and
first charged on day 8. Card-first is the default because every trial costs
real money (a number, minutes, LLM and TTS) and an anonymous trial with
outbound calling invites toll fraud. `payment_method_types` is never sent, so
payment methods stay dashboard-configured.

**Trial guard rails** — during `trialing`: at most 60 call minutes, and
outbound assignments only to numbers the owner has verified. Both lift on the
first paid invoice.

**Self-service after signup** — the Stripe Customer Portal handles card
updates, invoices and cancellation. The dashboard only links to it.

**Webhook** — `POST /stripe/webhook`, signature verified against the raw body
with a timestamp tolerance, deduplicated through `stripe_events`. On every
subscription event the handler re-fetches the subscription from Stripe and
writes its current state, so out-of-order delivery is harmless. The org is
found through the event's customer id, not through metadata.

| Event | Effect |
|---|---|
| `checkout.session.completed` | Store subscription id, start number provisioning |
| `customer.subscription.created` / `updated` / `deleted` | Sync `billing.status`, `trial_end`, `current_period_end` |
| `customer.subscription.trial_will_end` | Dashboard banner (Stripe sends the email) |
| `invoice.paid` | Lift trial guard rails |
| `invoice.payment_failed` | Dashboard banner; Stripe retries on its own schedule |
| `charge.dispute.created`, `radar.early_fraud_warning.created` | Suspend outbound calling, alert us |
| `charge.refunded` | Record for reconciliation |

**Entitlement** — one function, `org.entitlement()`, read in three places:

| `billing.status` | Inbound calls | Outbound assignments | Dashboard |
|---|---|---|---|
| `trialing` | yes, within the minute cap | verified numbers only | full |
| `active` | yes, within the 500-minute cap | yes, within the cap | full |
| `past_due` | yes (Stripe is still retrying) | paused | full, with a banner |
| `canceled`, `unpaid`, none | short "not in service" message | paused | read-only, with a resubscribe button |

**Number lifecycle** — a number is bought only after Checkout completes. After
cancellation it is held for 14 days and then released by the scheduler.
Releasing a Twilio number cannot be undone, so the hold and a warning banner
come first.

**Implementation** — there is no official Stripe SDK for Rust, and we need
only five calls (create customer, create checkout session, create portal
session, retrieve subscription, verify webhook). They go in
`src/services/stripe.rs` as a small client struct over `reqwest`, pinned to
API version `2026-09-30.endive`, the same way Twilio and ElevenLabs are called
today. The key is a restricted key (`rk_…`) limited to those resources, kept
in Secret Manager and the VM `.env`. Development runs against a Stripe sandbox
with `stripe listen` forwarding webhooks.

**Tax** — `automatic_tax` stays off until a Stripe Tax registration is active;
turning it on without one silently collects nothing.

## Phases

Status (2026-11-25): phases 1, 2 and 7 are deployed. Production data was
migrated into the `creative-captains` organization (billing exempt), the
Twilio number routes to it, and an inbound call with retained memories was
verified. A minimal dashboard shell (org creation, switcher, invite
acceptance) was pulled forward from phase 5. The old top-level collections
are still in Firestore, unread; delete them once nothing is missed.

Phase 3 (billing) is implemented but not switched on: no Stripe keys are set
on the VM. It was built against a Stripe sandbox; the Stripe client and the
webhook signature check were verified against the sandbox, the full
Checkout → webhook → Firestore path was not run. Two things moved to phase 4:
minute metering, and limiting trial outbound calls to verified numbers. The
Stripe customer is created at the first Checkout, not with the organization.

Minute metering (from phase 4) is implemented: each media stream's length is
added to `orgs/{org}/usage/{period}`, the period being the subscription's
current Stripe period, and at the cap inbound calls are turned away and
assignments wait. Calls in progress are not cut off. The dashboard banner
shows usage, warns at 80% and explains the block at 100%. Still open in
phase 4: number purchase and release, and trial outbound calls to verified
numbers only.

1. **Close the trust gaps.** Validate `X-Twilio-Signature` on `/incoming-call`,
   `/outbound-call` and `/outbound-call-status`. The TwiML carries a
   short-lived HMAC token over `call_sid + org_id`, verified by `/media-stream`
   on `start`. The Bluetooth bridge and `steve-e2e` get a per-org API token.
2. **Tenancy core.** `users`, `orgs`, `members`, `invites`, the `OrgContext`
   extractor, `GET /api/me`, org and invite endpoints. Re-scope `db.rs` and
   every call site (`api.rs`, `media_stream.rs`, `calendar_tools.rs`,
   `scheduler.rs`). Template profile for new orgs, profile create/delete,
   remove the startup panic on a missing `default` profile. `ALLOWED_EMAILS`
   becomes the platform-admin list.
3. **Billing.** `services/stripe.rs`, the webhook, checkout and portal
   endpoints, `org.entitlement()`.
4. **Telephony.** Number search and purchase, inbound routing by `To`,
   entitlement checks in `/incoming-call` and the scheduler, per-org `From`
   for outbound, collection-group query for due assignments, per-period minute
   metering (60 in trial, 500 paid), number release job.
5. **Dashboard.** Onboarding wizard, org switcher, one shared `apiFetch` in
   place of the six copy-pasted hooks, Members tab, Phone Numbers tab, Billing
   page, trial and payment banners.
6. **Calendar per org.** Tokens under the org, signed `{org, label, nonce}`
   OAuth state, flow started by an authenticated owner, calendar label chosen
   per profile.
7. **Migration.** A one-off idempotent `steve-migrate` binary with a dry run:
   creates the Creative Captains org with `billing.exempt = true`, copies the
   existing collections under it, registers the current Twilio number. Old
   collections stay until the new ones are verified.
8. **Launch.** Live Stripe key and webhook endpoint, Customer Portal and trial
   emails configured in Stripe, terms of service and privacy pages, an
   end-to-end run of the whole self-serve path against the sandbox.

Phases 1–4 and 7 ship as one deploy behind the existing org; 5 opens signup.

## Defaults chosen

| Decision | Default | Alternative |
|---|---|---|
| Signup | Open to any Google account | Waitlist |
| Trial (decided) | Card up front, 7 days, 60 call minutes | — |
| Plan (decided) | 100 USD/month, one number, 500 call minutes per billing period | — |
| Over the cap | Calls blocked until the next period, with a dashboard banner at 80% and 100% | Metered overage later |
| Twilio | One platform account, numbers bought per org through the API | Subaccount per org |
| Numbers | US local, user picks the area code | Toll-free, other countries |
| Invites | Copyable link bound to an email address | Sent by email |
| Roles | Owner (billing, members, numbers) and member | Finer-grained roles |
| LLM / TTS / STT keys | Shared platform keys | Per-org keys |
| Voices | Stock ElevenLabs voices plus a per-org allowlist | Whole account list |

## Cost basis

Measured from call history on 2026-11-25 at list prices: about 6–8 cents per
inbound call minute (ElevenLabs about 60% of it), plus 1.15 USD/month per
number. At 7.5 cents, 500 minutes costs about 39 USD per customer, roughly 58%
gross margin after Stripe fees; a 60-minute trial costs about 5.65 USD.

## Open questions

- Whether overage beyond the cap stays blocked (the default above) or is billed.
