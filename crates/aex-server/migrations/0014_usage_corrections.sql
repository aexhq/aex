ALTER TABLE brain_model_usage RENAME TO model_usage_opening_brain;
ALTER INDEX brain_model_usage_pkey RENAME TO model_usage_opening_brain_pkey;
ALTER INDEX brain_model_usage_account RENAME TO model_usage_opening_brain_account;
CREATE TRIGGER model_usage_opening_brain_immutable BEFORE UPDATE OR DELETE ON model_usage_opening_brain
    FOR EACH ROW EXECUTE FUNCTION immutable_billing_record();
CREATE TRIGGER model_usage_opening_immutable BEFORE UPDATE OR DELETE ON model_usage
    FOR EACH ROW EXECUTE FUNCTION immutable_billing_record();

CREATE TABLE brain_model_usage (
    session TEXT NOT NULL REFERENCES sessions(id),
    request_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    account TEXT NOT NULL REFERENCES accounts(id),
    pricebook TEXT REFERENCES pricebooks(id),
    started_ms BIGINT NOT NULL,
    input_id TEXT,
    terminal BOOLEAN NOT NULL DEFAULT FALSE,
    complete BOOLEAN NOT NULL DEFAULT FALSE,
    evidence TEXT NOT NULL,
    input_tokens BIGINT CHECK (input_tokens >= 0),
    output_tokens BIGINT CHECK (output_tokens >= 0),
    PRIMARY KEY (session,request_id,attempt_id)
);
CREATE INDEX brain_model_usage_account ON brain_model_usage(account);

CREATE VIEW model_usage_effective AS
    SELECT account,session,pricebook,started_ms,terminal,complete,input_tokens,output_tokens,
           NULL::TEXT AS evidence
    FROM model_usage
    UNION ALL
    SELECT account,session,pricebook,started_ms,terminal,complete,input_tokens,output_tokens,evidence
    FROM brain_model_usage u
    WHERE u.attempt_id<>'' OR NOT EXISTS (
        SELECT 1 FROM brain_model_usage a
        WHERE a.session=u.session AND a.request_id=u.request_id AND a.attempt_id<>''
    );

ALTER TABLE model_usage_totals ADD COLUMN charged BIGINT NOT NULL DEFAULT 0;
UPDATE model_usage_totals t SET charged=(
    SELECT coalesce(sum(charged),0)::bigint FROM (
        SELECT account,pricebook,charged FROM model_usage
        UNION ALL SELECT account,pricebook,charged FROM model_usage_opening_brain
    ) opening WHERE opening.account=t.account AND opening.pricebook=t.pricebook
);
ALTER TABLE model_usage_totals ADD CONSTRAINT model_usage_totals_nonnegative
    CHECK (tokens >= 0 AND rated >= 0 AND charged >= 0 AND charged <= rated);

CREATE TABLE model_usage_receipts (
    session TEXT NOT NULL REFERENCES sessions(id),
    event_id TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (session,event_id)
);
CREATE TRIGGER model_usage_receipts_immutable BEFORE UPDATE OR DELETE ON model_usage_receipts
    FOR EACH ROW EXECUTE FUNCTION immutable_billing_record();

CREATE TABLE model_usage_cutovers (
    account TEXT PRIMARY KEY REFERENCES accounts(id),
    version BIGINT NOT NULL DEFAULT 0,
    accepted_fingerprint TEXT,
    accepted_report TEXT,
    CHECK ((accepted_fingerprint IS NULL) = (accepted_report IS NULL))
);
CREATE FUNCTION preserve_model_usage_cutover() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP='DELETE' OR OLD.accepted_fingerprint IS NOT NULL THEN
        RAISE EXCEPTION 'accepted model usage cutovers are immutable';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER model_usage_cutovers_preserved BEFORE UPDATE OR DELETE ON model_usage_cutovers
    FOR EACH ROW EXECUTE FUNCTION preserve_model_usage_cutover();
INSERT INTO model_usage_cutovers(account)
    SELECT account FROM model_usage_opening_brain
    UNION SELECT account FROM model_usage
    UNION SELECT account FROM model_usage_totals
    UNION SELECT account FROM credit_ledger
        WHERE kind='usage' AND (reference LIKE 'brain:%' OR reference LIKE 'model:%');
CREATE TABLE model_usage_replay (
    session TEXT PRIMARY KEY REFERENCES sessions(id),
    account TEXT NOT NULL REFERENCES model_usage_cutovers(account),
    cursor TEXT NOT NULL DEFAULT '',
    prior_cursor TEXT NOT NULL,
    reached_prior BOOLEAN NOT NULL,
    complete BOOLEAN NOT NULL DEFAULT FALSE,
    closed BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE INDEX model_usage_replay_pending ON model_usage_replay(account,session) WHERE NOT complete;
INSERT INTO model_usage_replay(session,account,prior_cursor,reached_prior)
    SELECT s.id,s.account,s.brain_cursor,s.brain_cursor=''
    FROM sessions s WHERE EXISTS (SELECT 1 FROM model_usage_opening_brain u WHERE u.session=s.id);
