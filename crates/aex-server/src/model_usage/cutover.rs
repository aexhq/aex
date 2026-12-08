use super::{Adjustment, adjustments, commit_adjustments, project};
use crate::{
    App, billing,
    error::{Error, Result},
    identity,
    store::Store,
};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use std::collections::BTreeMap;

const MAX_PRICEBOOKS: usize = 256;

#[derive(Serialize)]
struct Review {
    account: String,
    version: i64,
    month: String,
    balance: Option<i64>,
    reserved: Option<i64>,
    spend_limit: Option<i64>,
    suspended: Option<bool>,
    net_monthly_spend: i64,
    adjustments: Vec<Adjustment>,
}

async fn review_in(tx: &mut Transaction<'_, Postgres>, account: &str) -> Result<Review> {
    let version: i64 = sqlx::query_scalar(
        "SELECT version FROM model_usage_cutovers WHERE account=$1 AND accepted_fingerprint IS NULL",
    ).bind(account).fetch_optional(&mut **tx).await?.ok_or_else(Error::missing)?;
    let unfinished: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM model_usage_replay WHERE account=$1 AND NOT complete)",
    )
    .bind(account)
    .fetch_one(&mut **tx)
    .await?;
    if unfinished {
        return Err(Error::conflict(
            "finish retained usage replay before reviewing the cutover",
        ));
    }
    let missing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM model_usage_opening_brain o WHERE o.account=$1 AND NOT EXISTS
        (SELECT 1 FROM brain_model_usage n WHERE n.session=o.session AND n.request_id=o.request_id AND n.attempt_id=o.attempt_id))",
    ).bind(account).fetch_one(&mut **tx).await?;
    if missing {
        return Err(Error::conflict(
            "retained history does not cover the previous usage evidence",
        ));
    }
    // Zero-value ledger receipts distinguish historically rated snapshots from
    // logical aggregates ignored after physical attempts were observed.
    let mismatch: bool = sqlx::query_scalar(
        "WITH opening AS (
            SELECT account,pricebook,rated,charged,terminal,input_tokens,output_tokens,
            'model:'||session||':'||sequence AS reference,TRUE AS receipt_required
            FROM model_usage WHERE account=$1
            UNION ALL
            SELECT b.account,b.pricebook,b.rated,b.charged,b.terminal,b.input_tokens,b.output_tokens,
            'brain:'||b.session||':'||b.request_id||':'||b.attempt_id,
            b.attempt_id<>'' OR NOT EXISTS(SELECT 1 FROM model_usage_opening_brain p
                WHERE p.session=b.session AND p.request_id=b.request_id AND p.attempt_id<>'')
            FROM model_usage_opening_brain b WHERE b.account=$1
        ), receipts AS (
            SELECT o.*,l.delta,
            CASE WHEN o.terminal AND l.delta IS NOT NULL
                THEN coalesce(o.input_tokens,0)::numeric+coalesce(o.output_tokens,0)::numeric ELSE 0 END AS tokens
            FROM opening o LEFT JOIN credit_ledger l ON l.account=o.account AND l.kind='usage' AND l.reference=o.reference
        ), totals AS (SELECT pricebook,sum(tokens) AS tokens,sum(rated) AS rated,sum(charged) AS charged
            FROM receipts WHERE pricebook IS NOT NULL GROUP BY pricebook)
        SELECT EXISTS(
            SELECT 1 FROM receipts o
            WHERE o.input_tokens<0 OR o.output_tokens<0 OR o.rated<0 OR o.charged<0 OR o.charged>o.rated
            OR o.charged<>-coalesce(o.delta,0)
            OR (o.pricebook IS NULL AND (o.rated<>0 OR o.charged<>0))
            OR (o.delta IS NOT NULL AND (NOT o.terminal OR o.pricebook IS NULL))
            OR (o.delta IS NULL AND (o.rated<>0 OR (o.terminal AND o.pricebook IS NOT NULL AND o.receipt_required)))
        ) OR EXISTS(
            SELECT 1 FROM credit_ledger l WHERE l.account=$1 AND l.kind='usage'
            AND (l.reference LIKE 'model:%' OR l.reference LIKE 'brain:%')
            AND NOT EXISTS(SELECT 1 FROM opening o WHERE o.reference=l.reference)
        ) OR EXISTS(
            SELECT 1 FROM wallets w WHERE w.account=$1
            AND w.balance<>(SELECT coalesce(sum(delta),0) FROM credit_ledger WHERE account=$1)
        ) OR EXISTS(
            SELECT 1 FROM totals o FULL JOIN (SELECT * FROM model_usage_totals WHERE account=$1) t ON t.pricebook=o.pricebook
            WHERE coalesce(o.tokens,0)<>coalesce(t.tokens,0) OR coalesce(o.rated,0)<>coalesce(t.rated,0)
            OR coalesce(o.charged,0)<>coalesce(t.charged,0)
        )",
    ).bind(account).fetch_one(&mut **tx).await?;
    if mismatch {
        return Err(Error::conflict(
            "opening model quantities or wallet do not reconcile with immutable history",
        ));
    }
    let rows = sqlx::query(
        "WITH effective AS (
            SELECT pricebook,sum(coalesce(input_tokens,0)::numeric+coalesce(output_tokens,0)::numeric)::bigint AS tokens
            FROM model_usage_effective WHERE account=$1 AND terminal AND pricebook IS NOT NULL GROUP BY pricebook
        ), opening AS (SELECT pricebook,tokens FROM model_usage_totals WHERE account=$1)
        SELECT coalesce(e.pricebook,o.pricebook) AS pricebook,coalesce(e.tokens,0)-coalesce(o.tokens,0) AS delta
        FROM effective e FULL JOIN opening o ON e.pricebook=o.pricebook ORDER BY pricebook LIMIT $2",
    ).bind(account).bind((MAX_PRICEBOOKS + 1) as i64).fetch_all(&mut **tx).await?;
    if rows.len() > MAX_PRICEBOOKS {
        return Err(Error::conflict(
            "usage cutover exceeds the bounded review size; reconcile offline",
        ));
    }
    let changes: BTreeMap<String, i64> = rows
        .into_iter()
        .map(|row| (row.get("pricebook"), row.get("delta")))
        .collect();
    let adjustments = adjustments(tx, account, &changes).await?;
    let wallet =
        sqlx::query("SELECT balance,reserved,spend_limit,suspended FROM wallets WHERE account=$1")
            .bind(account)
            .fetch_optional(&mut **tx)
            .await?;
    let month =
        sqlx::query_scalar("SELECT to_char(transaction_timestamp() AT TIME ZONE 'UTC','YYYY-MM')")
            .fetch_one(&mut **tx)
            .await?;
    Ok(Review {
        account: account.into(),
        version,
        month,
        balance: wallet.as_ref().map(|row| row.get("balance")),
        reserved: wallet.as_ref().map(|row| row.get("reserved")),
        spend_limit: wallet.as_ref().map(|row| row.get("spend_limit")),
        suspended: wallet.as_ref().map(|row| row.get("suspended")),
        net_monthly_spend: billing::spent(tx, account).await?,
        adjustments,
    })
}

fn fingerprint(review: &Review) -> Result<String> {
    Ok(identity::digest(&serde_json::to_vec(review)?))
}

/// Replays one bounded history page without changing money or the live cursor.
pub async fn review(app: &App, account: &str) -> Result<Value> {
    let state = sqlx::query(
        "SELECT accepted_fingerprint,accepted_report FROM model_usage_cutovers WHERE account=$1",
    )
    .bind(account)
    .fetch_optional(&app.store.0)
    .await?
    .ok_or_else(Error::missing)?;
    if let Some(saved) = state.get::<Option<String>, _>("accepted_report") {
        return Ok(
            json!({"state":"accepted","report":serde_json::from_str::<Value>(&saved)?,
            "fingerprint":state.get::<Option<String>,_>("accepted_fingerprint")}),
        );
    }
    if let Some(row) = sqlx::query(
        "SELECT session,cursor FROM model_usage_replay WHERE account=$1 AND NOT complete ORDER BY session LIMIT 1",
    ).bind(account).fetch_optional(&app.store.0).await? {
        let session: String = row.get("session");
        let after: String = row.get("cursor");
        let page = app.brain.history_page(account, &session, &after, 100).await?;
        if page.events.len() > 100 {
            return Err(Error::capacity());
        }
        let mut tx = app.store.maintenance_transaction().await?;
        Store::lock_account(&mut tx, account).await?;
        let pending: bool = sqlx::query_scalar(
            "SELECT accepted_fingerprint IS NULL FROM model_usage_cutovers WHERE account=$1",
        ).bind(account).fetch_one(&mut *tx).await?;
        let row = sqlx::query(
            "SELECT cursor,prior_cursor,reached_prior,complete,closed FROM model_usage_replay WHERE session=$1",
        ).bind(&session).fetch_one(&mut *tx).await?;
        if !pending || row.get::<bool, _>("complete") || row.get::<String, _>("cursor") != after {
            return Err(Error::conflict("usage replay advanced; review its current state"));
        }
        let prior: String = row.get("prior_cursor");
        let mut reached: bool = row.get("reached_prior");
        let mut closed: bool = row.get("closed");
        let complete = page.events.is_empty();
        let mut cursor = after;
        for event in page.events {
            let next = event.cursor.as_deref().ok_or_else(Error::internal)?;
            if next.is_empty() || next == cursor {
                return Err(Error::conflict("usage replay cursor did not advance"));
            }
            project(&mut tx, account, &session, &event).await?;
            reached |= next == prior;
            closed |= event.r#type == "session.status" && event.data["status"] == "closed";
            cursor = next.to_owned();
        }
        if complete && !reached {
            return Err(Error::conflict("retained history is missing the previous accounting cursor"));
        }
        sqlx::query("UPDATE model_usage_replay SET cursor=$1,reached_prior=$2,complete=$3,closed=$4 WHERE session=$5")
            .bind(&cursor).bind(reached).bind(complete).bind(closed).bind(&session).execute(&mut *tx).await?;
        sqlx::query("UPDATE model_usage_cutovers SET version=version+1 WHERE account=$1")
            .bind(account).execute(&mut *tx).await?;
        tx.commit().await?;
        return Ok(json!({"state":"replaying","account":account,"session":session,"cursor":cursor,"complete":complete}));
    }
    let mut tx = app.store.maintenance_transaction().await?;
    Store::lock_account(&mut tx, account).await?;
    let report = review_in(&mut tx, account).await?;
    let fingerprint = fingerprint(&report)?;
    tx.commit().await?;
    Ok(json!({"state":"review","report":report,"fingerprint":fingerprint}))
}

/// An exact reviewed report authorizes one atomic, append-only reconciliation.
pub async fn accept(app: &App, account: &str, expected: &str) -> Result<Value> {
    let mut tx = app.store.maintenance_transaction().await?;
    Store::lock_account(&mut tx, account).await?;
    let saved = sqlx::query(
        "SELECT accepted_fingerprint,accepted_report FROM model_usage_cutovers WHERE account=$1",
    )
    .bind(account)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(Error::missing)?;
    if let Some(accepted) = saved.get::<Option<String>, _>("accepted_fingerprint") {
        if accepted != expected {
            return Err(Error::conflict(
                "usage cutover was accepted with a different report",
            ));
        }
        return Ok(json!({"state":"accepted","fingerprint":accepted,
            "report":serde_json::from_str::<Value>(saved.get("accepted_report"))?}));
    }
    let report = review_in(&mut tx, account).await?;
    let actual = fingerprint(&report)?;
    if actual != expected {
        return Err(Error::conflict(
            "usage cutover report changed; review it before accepting",
        ));
    }
    commit_adjustments(
        &mut tx,
        account,
        &format!("model-cutover:{actual}"),
        &report.adjustments,
    )
    .await?;
    sqlx::query(
        "UPDATE sessions s SET brain_cursor=r.cursor,model_complete=s.model_complete OR r.closed,
        model_pending=CASE WHEN s.model_complete OR r.closed THEN 0 ELSE s.model_pending END,
        model_observed_at=0 FROM model_usage_replay r WHERE r.session=s.id AND r.account=$1",
    )
    .bind(account)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE model_usage_cutovers SET accepted_fingerprint=$1,accepted_report=$2 WHERE account=$3",
    ).bind(&actual).bind(serde_json::to_string(&report)?).bind(account).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(json!({"state":"accepted","fingerprint":actual,"report":report}))
}
