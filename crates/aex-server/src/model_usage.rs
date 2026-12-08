pub mod cutover;
mod observer;
pub use observer::run;

use crate::brain_contract::{Event, ModelRequest, ModelUsage};
use crate::{
    App,
    billing::{self, Meter, Pricebook},
    error::{Error, Result},
    store::Store,
};
use axum::{
    body::Bytes,
    http::{HeaderMap, Method},
};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{Postgres, Row, Transaction};
use std::collections::{BTreeMap, HashSet};

const MAX_OBSERVATION_AGE_MS: i64 = 5_000;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock before epoch")
        .as_millis() as i64
}

#[derive(Default, Serialize, JsonSchema)]
pub struct TokenUsage {
    pub reported_input_tokens: i64,
    pub reported_output_tokens: i64,
    pub unmeasured_calls: i64,
    pub rated_micro_usd: i64,
    pub charged_micro_usd: i64,
    pub pending_estimate_micro_usd: i64,
}

#[derive(Default, Serialize, JsonSchema)]
pub struct TokenEvidence {
    pub reported_input_tokens: i64,
    pub reported_output_tokens: i64,
    pub unmeasured_calls: i64,
    pub pending_estimate_micro_usd: i64,
}

pub async fn totals(store: &Store, account: &str) -> Result<TokenUsage> {
    let row = usage_row(store, account, None).await?;
    Ok(TokenUsage {
        reported_input_tokens: row.get("input"),
        reported_output_tokens: row.get("output"),
        unmeasured_calls: row.get("unknown"),
        rated_micro_usd: row.get("rated"),
        charged_micro_usd: row.get("charged"),
        pending_estimate_micro_usd: row.get("pending"),
    })
}

pub async fn totals_for(store: &Store, account: &str, session: &str) -> Result<TokenEvidence> {
    let row = usage_row(store, account, Some(session)).await?;
    Ok(TokenEvidence {
        reported_input_tokens: row.get("input"),
        reported_output_tokens: row.get("output"),
        unmeasured_calls: row.get("unknown"),
        pending_estimate_micro_usd: row.get("pending"),
    })
}

async fn usage_row(
    store: &Store,
    account: &str,
    session: Option<&str>,
) -> Result<sqlx::postgres::PgRow> {
    let row = sqlx::query(
        "SELECT coalesce(sum(input_tokens),0)::bigint AS input,coalesce(sum(output_tokens),0)::bigint AS output,
        count(*) FILTER (WHERE terminal AND (NOT complete OR input_tokens IS NULL OR output_tokens IS NULL)) AS unknown,
        (SELECT coalesce(sum(rated),0)::bigint FROM model_usage_totals WHERE account=$1) AS rated,
        (SELECT coalesce(sum(charged),0)::bigint FROM model_usage_totals WHERE account=$1) AS charged,
        (SELECT coalesce(sum(model_pending),0)::bigint FROM sessions WHERE account=$1 AND NOT model_complete AND state!='deleted' AND ($2::text IS NULL OR id=$2)) AS pending,
        EXISTS(SELECT 1 FROM model_usage_cutovers WHERE account=$1 AND accepted_fingerprint IS NULL) AS blocked
        FROM model_usage_effective WHERE account=$1 AND ($2::text IS NULL OR session=$2)",
    ).bind(account).bind(session).fetch_one(&store.0).await?;
    if row.get::<bool, _>("blocked") {
        return Err(Error::conflict(
            "model usage requires a reviewed accounting cutover",
        ));
    }
    Ok(row)
}

pub(crate) async fn require_ready(tx: &mut Transaction<'_, Postgres>, account: &str) -> Result<()> {
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM model_usage_cutovers WHERE account=$1 AND accepted_fingerprint IS NULL)",
    ).bind(account).fetch_one(&mut **tx).await?;
    if pending {
        return Err(Error::conflict(
            "model usage requires a reviewed accounting cutover",
        ));
    }
    Ok(())
}

pub(crate) async fn pending_in(tx: &mut Transaction<'_, Postgres>, account: &str) -> Result<i64> {
    Ok(sqlx::query_scalar("SELECT coalesce(sum(model_pending),0)::bigint FROM sessions WHERE account=$1 AND NOT model_complete AND state!='deleted'")
        .bind(account).fetch_one(&mut **tx).await?)
}

pub(crate) async fn headroom_in(tx: &mut Transaction<'_, Postgres>, account: &str) -> Result<i64> {
    let row =
        sqlx::query("SELECT balance,reserved,spend_limit,suspended FROM wallets WHERE account=$1")
            .bind(account)
            .fetch_one(&mut **tx)
            .await?;
    if row.get::<bool, _>("suspended") {
        return Ok(0);
    }
    let reserved: i64 = row.get("reserved");
    let available = row.get::<i64, _>("balance").saturating_sub(reserved);
    let monthly = row
        .get::<i64, _>("spend_limit")
        .saturating_sub(billing::spent(tx, account).await?)
        .saturating_sub(reserved);
    Ok(available.min(monthly).max(0))
}

/// Returns whether this account uses tokens; legacy duration offers keep their own admission.
pub(crate) async fn admit_in(tx: &mut Transaction<'_, Postgres>, account: &str) -> Result<bool> {
    require_ready(tx, account).await?;
    let Some(document): Option<String> = sqlx::query_scalar(
        "SELECT p.document FROM wallets w JOIN pricebooks p ON p.id=w.pricebook WHERE account=$1",
    )
    .bind(account)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(false);
    };
    let book: Pricebook = serde_json::from_str(&document)?;
    if !book.rates.contains_key(&Meter::ModelTokens) {
        return Ok(false);
    }
    let stale: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE account=$1 AND NOT model_complete AND state='owned' AND runtime='brain' AND model_observed_at<$2)")
        .bind(account).bind(now_ms()-MAX_OBSERVATION_AGE_MS).fetch_one(&mut **tx).await?;
    if stale || pending_in(tx, account).await? >= headroom_in(tx, account).await? {
        return Err(Error::credits(
            "token spending limit reached or usage observation unavailable",
        ));
    }
    Ok(true)
}

pub(crate) fn timestamp(value: &str) -> Result<i64> {
    let parsed = time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map_err(|_| Error::internal())?;
    i64::try_from(parsed.unix_timestamp_nanos() / 1_000_000).map_err(|_| Error::internal())
}
fn inclusive(
    base: Option<i64>,
    first: Option<i64>,
    second: Option<i64>,
    semantics: &str,
) -> Result<(Option<i64>, bool)> {
    let Some(base) = base else {
        return Ok((None, false));
    };
    if semantics == "included" {
        return Ok((Some(base), true));
    }
    if semantics == "excluded" {
        let value = base
            .checked_add(first.unwrap_or(0))
            .and_then(|value| value.checked_add(second.unwrap_or(0)))
            .ok_or_else(Error::capacity)?;
        return Ok((Some(value), first.is_some() && second.is_some()));
    }
    Ok((Some(base), false))
}
fn normalize(usage: &ModelUsage) -> Result<(Option<i64>, Option<i64>, bool)> {
    if usage.semantics != "snapshot"
        || !matches!(
            usage.availability.as_str(),
            "reported" | "partial" | "unknown"
        )
        || !matches!(
            usage.input_cache.as_str(),
            "included" | "excluded" | "unknown"
        )
        || !matches!(
            usage.output_reasoning.as_str(),
            "included" | "excluded" | "unknown"
        )
        || (usage.availability == "reported"
            && (usage.input_tokens.is_none() || usage.output_tokens.is_none()))
        || [
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
            usage.reasoning_tokens,
        ]
        .into_iter()
        .flatten()
        .any(|value| value < 0 || usage.availability == "unknown")
    {
        return Err(Error::invalid("invalid model usage snapshot"));
    }
    let (input, input_complete) = inclusive(
        usage.input_tokens,
        usage.cache_read_tokens,
        usage.cache_write_tokens,
        &usage.input_cache,
    )?;
    let (output, output_complete) = inclusive(
        usage.output_tokens,
        usage.reasoning_tokens,
        Some(0),
        &usage.output_reasoning,
    )?;
    Ok((
        input,
        output,
        usage.availability == "reported" && input_complete && output_complete,
    ))
}

fn contribution(row: &sqlx::postgres::PgRow) -> Result<i64> {
    if !row.get::<bool, _>("terminal") {
        return Ok(0);
    }
    row.get::<Option<i64>, _>("input_tokens")
        .unwrap_or(0)
        .checked_add(row.get::<Option<i64>, _>("output_tokens").unwrap_or(0))
        .ok_or_else(Error::capacity)
}

fn change(changes: &mut BTreeMap<String, i64>, book: Option<String>, delta: i64) -> Result<()> {
    if let Some(book) = book {
        let total = changes.entry(book).or_default();
        *total = total.checked_add(delta).ok_or_else(Error::capacity)?;
    }
    Ok(())
}

// Receipts describe immutable events, not their transport cursor. A restored
// stream can repeat an event at another cursor without restoring its old usage.
async fn fresh_receipt(
    tx: &mut Transaction<'_, Postgres>,
    session: &str,
    event: &Event,
) -> Result<bool> {
    let mut payload = serde_json::to_value(event)?;
    payload
        .as_object_mut()
        .ok_or_else(Error::internal)?
        .remove("cursor");
    if let Some(saved) = sqlx::query_scalar::<_, String>(
        "SELECT payload FROM model_usage_receipts WHERE session=$1 AND event_id=$2",
    )
    .bind(session)
    .bind(&event.id)
    .fetch_optional(&mut **tx)
    .await?
    {
        if serde_json::from_str::<serde_json::Value>(&saved)? != payload {
            return Err(Error::conflict("model usage event identity reused"));
        }
        return Ok(false);
    }
    sqlx::query("INSERT INTO model_usage_receipts(session,event_id,payload) VALUES($1,$2,$3)")
        .bind(session)
        .bind(&event.id)
        .bind(serde_json::to_string(&payload)?)
        .execute(&mut **tx)
        .await?;
    Ok(true)
}

async fn project(
    tx: &mut Transaction<'_, Postgres>,
    account: &str,
    session: &str,
    event: &Event,
) -> Result<BTreeMap<String, i64>> {
    let mut changes = BTreeMap::new();
    if event.r#type != "model.request" || !fresh_receipt(tx, session, event).await? {
        return Ok(changes);
    }
    let request: ModelRequest = serde_json::from_value(event.data.clone())?;
    if event.id.is_empty()
        || request.request_id.is_empty()
        || !matches!(
            request.state.as_str(),
            "started" | "completed" | "failed" | "cancelled" | "unknown"
        )
    {
        return Err(Error::invalid("invalid model usage identity or state"));
    }
    let attempt = request.attempt_id.as_deref().unwrap_or("");
    let previous = sqlx::query(
        "SELECT input_id,evidence,terminal,input_tokens,output_tokens,pricebook,started_ms
        FROM brain_model_usage WHERE session=$1 AND request_id=$2 AND attempt_id=$3",
    )
    .bind(session)
    .bind(&request.request_id)
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(row) = &previous {
        let old: ModelRequest = serde_json::from_str(row.get("evidence"))?;
        if row.get::<Option<String>, _>("input_id") != event.input_id
            || old.purpose != request.purpose
            || old.boundary != request.boundary
            || (old.state != "started" && old.state != request.state)
        {
            return Err(Error::conflict("invalid model usage replacement"));
        }
    }
    let terminal = request.state != "started";
    let (input, output, measured) = normalize(&request.usage)?;
    let complete = measured
        && request
            .unmeasured
            .as_deref()
            .is_none_or(<[String]>::is_empty);
    let (pricebook, started) = if let Some(row) = &previous {
        (row.get::<Option<String>, _>("pricebook"), row.get::<i64, _>("started_ms"))
    } else if let Some(row) = sqlx::query(
        "SELECT pricebook,started_ms FROM model_usage_opening_brain WHERE session=$1 AND request_id=$2 AND attempt_id=$3",
    ).bind(session).bind(&request.request_id).bind(attempt).fetch_optional(&mut **tx).await? {
        (row.get::<Option<String>, _>("pricebook"), row.get::<i64, _>("started_ms"))
    } else {
        let started = timestamp(&event.time)?;
        let book = sqlx::query_scalar::<_, String>(
            "SELECT h.pricebook FROM model_price_history h JOIN pricebooks p ON p.id=h.pricebook
            WHERE h.account=$1 AND h.effective_ms<=$2 AND p.document::jsonb->'rates' ? 'model_tokens'
            ORDER BY h.effective_ms DESC,h.id DESC LIMIT 1",
        ).bind(account).bind(started).fetch_optional(&mut **tx).await?;
        (book, started)
    };
    let physical: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM brain_model_usage WHERE session=$1 AND request_id=$2 AND attempt_id<>'')",
    ).bind(session).bind(&request.request_id).fetch_one(&mut **tx).await?;
    if !attempt.is_empty() || !physical {
        if let Some(row) = &previous {
            change(&mut changes, row.get("pricebook"), -contribution(row)?)?;
        } else if !attempt.is_empty()
            && !physical
            && let Some(logical) = sqlx::query(
                "SELECT terminal,input_tokens,output_tokens,pricebook FROM brain_model_usage
                WHERE session=$1 AND request_id=$2 AND attempt_id=''",
            )
            .bind(session)
            .bind(&request.request_id)
            .fetch_optional(&mut **tx)
            .await?
        {
            change(
                &mut changes,
                logical.get("pricebook"),
                -contribution(&logical)?,
            )?;
        }
        if terminal {
            let tokens = input
                .unwrap_or(0)
                .checked_add(output.unwrap_or(0))
                .ok_or_else(Error::capacity)?;
            change(&mut changes, pricebook.clone(), tokens)?;
        }
    }
    sqlx::query(
        "INSERT INTO brain_model_usage(session,request_id,attempt_id,account,pricebook,started_ms,input_id,terminal,complete,evidence,input_tokens,output_tokens)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)
        ON CONFLICT(session,request_id,attempt_id) DO UPDATE SET terminal=$8,complete=$9,evidence=$10,input_tokens=$11,output_tokens=$12",
    ).bind(session).bind(&request.request_id).bind(attempt).bind(account).bind(pricebook)
        .bind(started).bind(&event.input_id).bind(terminal).bind(complete)
        .bind(serde_json::to_string(&request)?).bind(input).bind(output).execute(&mut **tx).await?;
    changes.retain(|_, delta| *delta != 0);
    Ok(changes)
}

#[derive(Clone, Debug, Serialize)]
struct Adjustment {
    pricebook: String,
    tokens_before: i64,
    tokens_after: i64,
    rated_before: i64,
    rated_after: i64,
    charged_before: i64,
    charged_after: i64,
}

async fn adjustments(
    tx: &mut Transaction<'_, Postgres>,
    account: &str,
    changes: &BTreeMap<String, i64>,
) -> Result<Vec<Adjustment>> {
    let mut result = Vec::new();
    for (pricebook, delta) in changes {
        let row = sqlx::query(
            "SELECT p.document,coalesce(t.tokens,0) AS tokens,coalesce(t.rated,0) AS rated,coalesce(t.charged,0) AS charged
            FROM pricebooks p LEFT JOIN model_usage_totals t ON t.pricebook=p.id AND t.account=$1 WHERE p.id=$2",
        ).bind(account).bind(pricebook).fetch_one(&mut **tx).await?;
        let tokens: i64 = row.get("tokens");
        let next = tokens
            .checked_add(*delta)
            .filter(|value| *value >= 0)
            .ok_or_else(Error::capacity)?;
        let book: Pricebook = serde_json::from_str(row.get("document"))?;
        let rate = book
            .rates
            .get(&Meter::ModelTokens)
            .ok_or_else(Error::internal)?;
        if rate.rate(tokens)? != row.get::<i64, _>("rated") {
            return Err(Error::conflict(
                "model rating does not match its cumulative quantity",
            ));
        }
        let rated = rate.rate(next)?;
        let charged: i64 = row.get("charged");
        result.push(Adjustment {
            pricebook: pricebook.clone(),
            tokens_before: tokens,
            tokens_after: next,
            rated_before: row.get("rated"),
            rated_after: rated,
            charged_before: charged,
            charged_after: charged.min(rated),
        });
    }
    // Apply every credit to shared headroom before allocating new debits.
    let credits = result.iter().try_fold(0i64, |sum, item| {
        sum.checked_add(item.charged_before - item.charged_after)
            .ok_or_else(Error::capacity)
    })?;
    let wallet =
        sqlx::query("SELECT balance,reserved,spend_limit,suspended FROM wallets WHERE account=$1")
            .bind(account)
            .fetch_optional(&mut **tx)
            .await?;
    let mut headroom = if let Some(wallet) = wallet {
        if wallet.get::<bool, _>("suspended") {
            0
        } else {
            let balance = i128::from(wallet.get::<i64, _>("balance")) + i128::from(credits);
            let spent = i128::from(billing::spent(tx, account).await?) - i128::from(credits);
            let reserved = i128::from(wallet.get::<i64, _>("reserved"));
            let available = (balance - reserved)
                .min(i128::from(wallet.get::<i64, _>("spend_limit")) - spent - reserved)
                .max(0);
            i64::try_from(available.min(i128::from(i64::MAX))).map_err(|_| Error::capacity())?
        }
    } else {
        0
    };
    for item in &mut result {
        if item.rated_after > item.rated_before {
            let debit = (item.rated_after - item.rated_before).min(headroom);
            item.charged_after = item
                .charged_before
                .checked_add(debit)
                .ok_or_else(Error::capacity)?;
            headroom -= debit;
        }
    }
    Ok(result)
}

async fn commit_adjustments(
    tx: &mut Transaction<'_, Postgres>,
    account: &str,
    reference: &str,
    adjustments: &[Adjustment],
) -> Result<()> {
    for credit in [true, false] {
        for item in adjustments {
            let delta = item.charged_before - item.charged_after;
            if (delta > 0) != credit {
                continue;
            }
            billing::entry(
                tx,
                account,
                "usage",
                &format!("{reference}:{}", item.pricebook),
                delta,
                &format!(
                    "Model tokens {} -> {}; rated {} -> {}; net charged {} -> {} micro-USD",
                    item.tokens_before,
                    item.tokens_after,
                    item.rated_before,
                    item.rated_after,
                    item.charged_before,
                    item.charged_after,
                ),
            )
            .await?;
            sqlx::query(
                "INSERT INTO model_usage_totals(account,pricebook,tokens,rated,charged) VALUES($1,$2,$3,$4,$5)
                ON CONFLICT(account,pricebook) DO UPDATE SET tokens=$3,rated=$4,charged=$5",
            ).bind(account).bind(&item.pricebook).bind(item.tokens_after).bind(item.rated_after)
                .bind(item.charged_after).execute(&mut **tx).await?;
        }
    }
    Ok(())
}

// The projection, immutable receipt, money and opaque cursor share one commit.
pub async fn record(app: &App, session: &str, after: &str, event: &Event) -> Result<bool> {
    let cursor = event.cursor.as_deref().ok_or_else(Error::internal)?;
    let account = app.store.session_account(session).await?;
    let mut tx = app.store.maintenance_transaction().await?;
    Store::lock_account(&mut tx, &account).await?;
    require_ready(&mut tx, &account).await?;
    let cursor_before: String =
        sqlx::query_scalar("SELECT brain_cursor FROM sessions WHERE id=$1 FOR UPDATE")
            .bind(session)
            .fetch_one(&mut *tx)
            .await?;
    if cursor_before != after {
        return Ok(false);
    }
    if cursor.is_empty() || cursor == after {
        return Err(Error::conflict("model usage cursor did not advance"));
    }
    let changes = project(&mut tx, &account, session, event).await?;
    if !changes.is_empty() {
        let adjustments = adjustments(&mut tx, &account, &changes).await?;
        commit_adjustments(
            &mut tx,
            &account,
            &format!("model-correction:{session}:{}", event.id),
            &adjustments,
        )
        .await?;
    }
    let closed = event.r#type == "session.status" && event.data["status"] == "closed";
    sqlx::query(
        "UPDATE sessions SET brain_cursor=$1,model_complete=model_complete OR $2 WHERE id=$3",
    )
    .bind(cursor)
    .bind(closed)
    .bind(session)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

fn passive_advance(event: &Event, after: &str) -> bool {
    !matches!(event.r#type.as_str(), "model.request" | "session.status")
        && event
            .cursor
            .as_deref()
            // PostgreSQL text rejects NUL; preserve that event's failure boundary.
            .is_some_and(|cursor| !cursor.is_empty() && !cursor.contains('\0') && cursor != after)
}

pub async fn reconcile(app: &App, session: &str) -> Result<()> {
    let state = sqlx::query(
        "SELECT s.account,s.model_complete,EXISTS(
            SELECT 1 FROM model_usage_cutovers c WHERE c.account=s.account AND c.accepted_fingerprint IS NULL
        ) AS blocked FROM sessions s WHERE s.id=$1",
    ).bind(session).fetch_one(&app.store.0).await?;
    if state.get::<bool, _>("blocked") {
        return Err(Error::conflict(
            "model usage requires a reviewed accounting cutover",
        ));
    }
    if state.get::<bool, _>("model_complete") {
        return Ok(());
    }
    let account: String = state.get("account");
    let mut visited = HashSet::new();
    loop {
        let after: String = sqlx::query_scalar("SELECT brain_cursor FROM sessions WHERE id=$1")
            .bind(session)
            .fetch_one(&app.store.0)
            .await?;
        if !visited.insert(after.clone()) {
            return Err(Error::conflict("model usage cursor did not advance"));
        }
        let page = app.brain.history(&account, session, &after).await?;
        if page.events.is_empty() {
            break;
        }
        let mut cursor = after;
        let mut events = page.events.into_iter().peekable();
        while let Some(mut event) = events.next() {
            // Keep financial/status commits separate and flush valid passive
            // prefixes before an invalid cursor, without skipping its error.
            if passive_advance(&event, &cursor) {
                while let Some(next) = events.next_if(|next| {
                    event
                        .cursor
                        .as_deref()
                        .is_some_and(|previous| passive_advance(next, previous))
                        && next.cursor.as_deref() != Some(cursor.as_str())
                }) {
                    event = next;
                }
            }
            if !record(app, session, &cursor, &event).await? {
                break;
            }
            cursor = event.cursor.ok_or_else(Error::internal)?;
        }
    }
    estimate(app, session, &account).await
}
async fn estimate(app: &App, session: &str, account: &str) -> Result<()> {
    let mut tx = app.store.maintenance_transaction().await?;
    Store::lock_account(&mut tx, account).await?;
    require_ready(&mut tx, account).await?;
    let calls=sqlx::query("SELECT started_ms,pricebook,evidence FROM model_usage_effective WHERE session=$1 AND NOT terminal")
        .bind(session).fetch_all(&mut *tx).await?;
    let mut pending = 0i64;
    for row in calls {
        if let Some(pricebook) = row.get::<Option<String>, _>("pricebook") {
            let document: String =
                sqlx::query_scalar("SELECT document FROM pricebooks WHERE id=$1")
                    .bind(pricebook)
                    .fetch_one(&mut *tx)
                    .await?;
            let book: Pricebook = serde_json::from_str(&document)?;
            let request: ModelRequest = serde_json::from_str(row.get("evidence"))?;
            let (input, output, _) = normalize(&request.usage)?;
            let elapsed = now_ms().saturating_sub(row.get("started_ms")).max(0);
            let tokens = input
                .unwrap_or(1024)
                .checked_add(output.unwrap_or(0).max(elapsed.saturating_mul(256) / 1000))
                .and_then(|value| value.checked_add(256))
                .ok_or_else(Error::capacity)?;
            pending = pending
                .checked_add(book.rates[&Meter::ModelTokens].rate(tokens)?)
                .ok_or_else(Error::capacity)?;
        }
    }
    // Partial or cancelled catch-up must not renew the admission freshness lease.
    sqlx::query("UPDATE sessions SET model_pending=$1,model_observed_at=$2 WHERE id=$3")
        .bind(pending)
        .bind(now_ms())
        .bind(session)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
