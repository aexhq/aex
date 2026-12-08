# Credits and hosting costs

Aex charges for hosting your agents and the resources they use. Bring your model-provider key;
your provider bills model calls separately. Your application's own user pricing is up to you.

## Check your prices and usage

Open **Account / Billing / Usage** in the [dashboard](https://aex.dev/dashboard), or run
`aex billing` and `aex usage` in the [CLI](../clients/cli/README.md). The dashboard shows
your offered prices, accepted prices, available credits and spending limit.

Existing preview accounts remain in preview until you accept an offered pricebook. To enable
prepaid services, accept the prices and set your monthly limit, then add credits through Checkout
where offered. There are no automatic topups. You can request a refund of unused credits.

Model hosting charges count reported input and output tokens, including background work.
Managed compute, attachment storage and downloads have separate rates. Pending estimates are
shown separately from settled charges. Aex may interrupt work near a credit or spending limit;
these controls do not cap your model-provider bill.

The sections below describe units, SDK/API operations and recovery for applications that manage
billing programmatically. Server billing configuration belongs to [operations](operations.md).

## Amounts, prices and limits

Amounts use integer micro-USD: 1 USD is 1,000,000 micro-USD. Checkout and refund amounts use integer
USD cents. A published pricebook has an immutable ID and rational rates `{micro_usd, units}` for
`model_tokens`, `sandbox_ms`, `attachment_byte_secs` and `egress_bytes`. Legacy offers can
use `turn_ms` instead of `model_tokens`; an offer cannot charge both. To change prices,
publish a new ID and obtain account acceptance. Existing work retains its accepted price.
Settle outstanding legacy turns before accepting a token offer, preventing overlapping
duration and token charges during that transition.

Rating computes `floor(cumulative_units * micro_usd / units)`. Token quantities accumulate per
account and pricebook; other meters accumulate per resource. The account lock serializes capacity, credits, refunds and
admission. The append-only ledger is the balance history; reservations account for held funds.
Available credits equal balance minus reserved credits and estimated pending token charges.
Estimates are labelled separately and are not settled charges. Disputes may leave a negative balance.

Token offers charge reported inclusive input plus output once, including foreground,
background and compaction calls. Cached input and reasoning subtotals are not added again.
No-model activations have no token charge. Missing usage remains unknown; predictions are
never settled as actual consumption. Known partial usage can be charged after interruption.
Rating is cumulative per account and pricebook, so small calls retain fractional charges.

The latest valid snapshot replaces earlier evidence, even after a request finishes. Once a
physical attempt is observed, only physical attempts count for that request; its logical
aggregate is not added. Each basis keeps its captured start-time prices, including an
unpriced preview basis. Started attempts contribute estimates, not settled consumption.
Missing or withdrawn quantities remain unknown rather than being treated as measured zero.

Corrections append ledger entries. An upward rating change can collect only that increment
within current headroom. A downward change first removes uncollected excess, then returns any
net paid amount above the corrected rating. A bucket rated at 10 with 4 paid returns nothing
when corrected to 7, and returns 1 when corrected to 3. Credits go to the Aex wallet; they are
not automatic cash refunds. Topups, unchanged evidence and replay never collect an absorbed
tail. A later genuine upward correction can collect its new increment.

The monthly limit caps **signed net usage charges**, not gross debits. Usage credits and
debits post in the processing UTC month without rewriting an earlier month's ledger.
`spent_this_month_micro_usd` can therefore be negative. A $100 usage credit in a month with
a $10 net limit permits up to $110 of new debits, still subject to available funds and holds.
Limit checks and ledger entries use the same PostgreSQL transaction timestamp.

Aex observes Brain's public Events asynchronously and requests interruption near the wallet
or monthly UTC spending limit. It estimates unfinished work using request size, recent
receipts and output observations, with headroom for concurrent work and stopping delay.
This is best effort, not exact token prediction. Brain never waits for billing. Background
Tools use their ordinary timeouts; no session or Tool token budget is required.

Token settlement charges at most the remaining wallet/monthly headroom after resource
holds. Aex absorbs any larger tail and retains both rated and charged amounts. This does
not cap the customer's separate provider bill. Reconnect and restart replay committed
receipts without repeating charges. Account spending decisions cover background work
after a submitted turn finishes.

`x-aex-max-cost-micro-usd`, set by the SDK's `maxCostMicroUsd`, remains the per-operation
ceiling for reserved resources and legacy duration offers. It is not a token budget.
Legacy turns reserve their configured duration and settle journaled elapsed time up to
that cap. Execution deadlines remain independent of pricing.

For attachments, also provide `x-aex-download-budget-bytes` (`downloadBudgetBytes` in the SDK).
The upload ceiling covers both the retained byte-seconds and the entire download allowance.
Concurrent downloads cannot exceed that allowance. HEAD is free. Bytes read from S3 for delivery
are metered cumulatively, including a partial transfer before disconnection. A transfer's unused
byte claim expires at its finite deadline. Storage starts at publication; unpublished objects are
cleaned without charging storage. Confirmed object deletion closes both holds and releases their
remaining credits. Failed deletion retains the holds. The approved storage charge is capped even
if infrastructure cleanup completes late.

## Account API

| Method | Route | Credential |
| --- | --- | --- |
| GET | `/v1/billing` | Account session or workload key |
| GET | `/v1/usage`, `/v1/usage/{session}` | Account session or workload key; owned usage only |
| PUT | `/v1/billing` | Account session; `{pricebook, spend_limit_micro_usd}` |
| GET | `/v1/billing/ledger?before=ID` | Account session or workload key; 100 entries per page |
| GET | `/v1/billing/topups`, `/v1/billing/refunds` | Account session or workload key; latest 100 |
| POST | `/v1/billing/topups` | Account session, operation key, `{amount_cents}` |
| POST | `/v1/billing/refunds` | Account session, operation key, `{topup, amount_cents}` |
| POST | `/v1/billing/sync` | Account session; retrieve and reconcile an existing Stripe object |
| POST | `/v1/webhooks/stripe` | Stripe signature over the raw body |

`(await aex.account.usage()).model` includes current cumulative reported quantities, rated amounts,
net paid charges, pending estimates and calls with incomplete usage. These quantities and
amounts can decrease after a correction. The immutable ledger retains all posted changes.
`aex.account.modelUsage(sessionId)` returns `TokenEvidence`: reported quantities,
incompleteness and pending estimates for one owned session, including after deletion.
It has no `rated_micro_usd` or `charged_micro_usd`: account-level rounding and credits cannot
be attributed independently to one session. Use `aex usage` for authoritative account money
and `aex usage SESSION_ID` for session evidence. Billing responses include accepted rates
as well as the current offer.

The SDK exposes billing operations under `aex.billing`. CLI equivalents include `aex billing`,
`aex billing ledger`, `aex billing set PRICEBOOK MICRO_USD`, `aex billing topup CENTS KEY`, and
`aex billing refund TOPUP CENTS KEY`. New payments require an account credential; workload keys
cannot accept prices, change spend limits, top up or refund.

Topup and refund keys identify durable payment intents. A repeated key with different input conflicts.
An uncertain creation stays unresolved and is not resent, including after Stripe's idempotency
retention window. Sync accepts `{kind: "topup", id, checkout_id?}` or
`{kind: "refund", id, refund_id?}`. A supplied provider reference must match the intent's metadata,
account, amount and any already recorded reference. Sync never creates a payment. It also refreshes
receipt links after checkout. The browser's return URL is not proof of payment.

## Stripe and recovery

Configure `STRIPE_SECRET_KEY` and `STRIPE_WEBHOOK_SECRET` outside source control. Subscribe to
`checkout.session.completed`, `checkout.session.async_payment_succeeded`,
`checkout.session.async_payment_failed`, `checkout.session.expired`, `refund.created`,
`refund.updated`, `refund.failed`, `charge.dispute.funds_withdrawn`, and
`charge.dispute.funds_reinstated`. The webhook remains available while customer admission is drained.
Use the Checkout API version pinned in `payments.rs` for snapshot events.

Credit is issued only for a matching paid USD Checkout, once per topup. Pending refunds retain
their credit hold. Success debits the wallet once; failure or cancellation releases the hold.
Out-of-order nonterminal callbacks cannot reverse a terminal refund. Disputed withdrawals suspend
new billing admission; reinstated funds restore the balance once. Money mutations have their own
stable identities, so a crash before recording webhook completion does not duplicate them.

`record_metered_usage` is a private operator command; customer keys cannot submit costs or quantities.
`adjust_credits` appends a referenced correction with a required reason. Never edit ledger rows.
Preserve the product database with Brain's matching journals during backup and restore. Reconcile
Stripe payments, refunds, disputes and later adjustments before reopening a restored wallet.

Relevant provider contracts: [Checkout fulfillment](https://docs.stripe.com/checkout/fulfillment),
[webhook signatures](https://docs.stripe.com/webhooks),
[refund states](https://docs.stripe.com/api/refunds/object), and
[idempotent requests](https://docs.stripe.com/api/idempotent_requests).
