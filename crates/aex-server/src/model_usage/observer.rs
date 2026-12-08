use super::*;
use futures_util::{Stream, TryStreamExt};
use std::{collections::HashMap, sync::Mutex, time::Duration};
use tokio_util::sync::CancellationToken;

const POLL_INTERVAL: Duration = Duration::from_millis(500);
type Decisions = Mutex<HashMap<String, (tokio::time::Instant, bool)>>;

pub async fn run(app: App, stop: CancellationToken) {
    tokio::select! {
        _ = stop.cancelled() => {}
        _ = observe(&app, false) => {}
        _ = observe(&app, true) => {}
    }
}

fn sessions(app: &App, enforcement: bool) -> impl Stream<Item = Result<(String, String)>> + '_ {
    async_stream::try_stream! {
        let Some(until) = sqlx::query_scalar::<_, Option<String>>("SELECT max(id) FROM sessions")
            .fetch_one(&app.store.0).await? else { return; };
        let query = if enforcement {
            "SELECT s.id,s.account FROM sessions s JOIN wallets w ON w.account=s.account JOIN pricebooks p ON p.id=w.pricebook WHERE s.id>$1 AND s.id<=$2 AND s.runtime='brain' AND s.state='owned' AND NOT s.model_complete AND p.document::jsonb->'rates' ? 'model_tokens' AND NOT EXISTS(SELECT 1 FROM model_usage_cutovers c WHERE c.account=s.account AND c.accepted_fingerprint IS NULL) ORDER BY s.id LIMIT 32"
        } else {
            "SELECT s.id,s.account FROM sessions s WHERE s.id>$1 AND s.id<=$2 AND s.runtime='brain' AND s.state!='deleted' AND NOT s.model_complete AND NOT EXISTS(SELECT 1 FROM model_usage_cutovers c WHERE c.account=s.account AND c.accepted_fingerprint IS NULL) ORDER BY s.id LIMIT 32"
        };
        let mut after = String::new();
        loop {
            let rows: Vec<(String, String)> = sqlx::query_as(query)
                .bind(&after).bind(&until).fetch_all(&app.store.0).await?;
            let Some((last, _)) = rows.last() else { break; };
            after = last.clone();
            for row in rows {
                yield row;
            }
        }
    }
}

async fn observe(app: &App, enforcement: bool) {
    // Keep at most six operations active against the eight-connection pool.
    let concurrency = if enforcement { 2 } else { 4 };
    let operation = if enforcement {
        "enforcement"
    } else {
        "observation"
    };
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let decisions = Decisions::default();
        let decisions = &decisions;
        let result = sessions(app, enforcement).try_for_each_concurrent(concurrency, |(id, account)| async move {
            let result = tokio::time::timeout(Duration::from_millis(MAX_OBSERVATION_AGE_MS as u64), async {
                if enforcement {
                    enforce(app, &account, &id, decisions).await
                } else {
                    reconcile(app, &id).await
                }
            }).await.unwrap_or_else(|_| Err(Error::ambiguous()));
            if let Err(error) = result {
                tracing::warn!(operation, account=%account, session=%id, code=%error.1.code, "model accounting awaits recovery");
            }
            Ok(())
        }).await;
        if let Err(error) = result {
            tracing::warn!(operation, code=%error.1.code, "model accounting discovery failed");
        }
    }
}

async fn enforce(app: &App, account: &str, session: &str, decisions: &Decisions) -> Result<()> {
    // Session isolation must not multiply wallet-lock traffic for one tenant.
    // Only best-effort interruption shares pass-local decisions; admission does not.
    let cached = decisions
        .lock()
        .map_err(|_| Error::internal())?
        .get(account)
        .filter(|(checked, _)| checked.elapsed() < POLL_INTERVAL)
        .map(|(_, denied)| *denied);
    let denied = if let Some(denied) = cached {
        denied
    } else {
        let mut tx = app.store.maintenance_transaction().await?;
        Store::lock_account(&mut tx, account).await?;
        let denied = match admit_in(&mut tx, account).await {
            Ok(_) => false,
            Err(error) if error.0 == axum::http::StatusCode::PAYMENT_REQUIRED => true,
            Err(error) => return Err(error),
        };
        let checked = tokio::time::Instant::now();
        tx.commit().await?;
        let mut decisions = decisions.lock().map_err(|_| Error::internal())?;
        decisions.retain(|_, (checked, _)| checked.elapsed() < POLL_INTERVAL);
        if checked.elapsed() < POLL_INTERVAL && decisions.len() < 64 {
            decisions.entry(account.into()).or_insert((checked, denied));
        }
        denied
    };
    if !denied || app.brain.summary(account, session).await?.status != "running" {
        return Ok(());
    }
    let response = app
        .brain
        .request(
            Method::POST,
            &format!("/sessions/{session}/events"),
            &HeaderMap::new(),
            Bytes::from_static(br#"{"type":"user.interrupt"}"#),
            account,
            None,
        )
        .await?;
    if !response.status().is_success() {
        return Err(Error::ambiguous());
    }
    app.brain.bytes(response).await?;
    Ok(())
}
