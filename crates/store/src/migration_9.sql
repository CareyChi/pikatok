-- UTC 整小时会话汇总；不足一小时的范围边缘仍查原始请求。与请求在同一事务增减。
CREATE TABLE session_hours (
    bucket INTEGER NOT NULL, plugin_id TEXT NOT NULL, known INTEGER NOT NULL,
    session TEXT NOT NULL, model TEXT NOT NULL, unpriced INTEGER NOT NULL, currency TEXT NOT NULL,
    requests INTEGER NOT NULL, input INTEGER NOT NULL, cache_read INTEGER NOT NULL,
    cache_write_5m INTEGER NOT NULL, cache_write_1h INTEGER NOT NULL, output INTEGER NOT NULL,
    reasoning INTEGER NOT NULL, cost INTEGER NOT NULL, last_ts INTEGER NOT NULL,
    PRIMARY KEY (bucket, plugin_id, known, session, model, unpriced, currency)
) WITHOUT ROWID;
CREATE INDEX usage_session_model_time ON usage_events(session, plugin_id, model, ts);
CREATE INDEX usage_session_known_title ON usage_events(session, ts DESC, id DESC) WHERE session_title IS NOT NULL;
INSERT INTO session_hours(bucket, plugin_id, known, session, model, unpriced, currency, requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, last_ts)
SELECT (ts - ((ts % 3600000 + 3600000) % 3600000)), plugin_id, session IS NOT NULL, ifnull(session, ''), model, status <> 0, ifnull(currency, ''), COUNT(*), SUM(input), SUM(cache_read), SUM(cache_write_5m), SUM(cache_write_1h), SUM(output), SUM(reasoning), SUM(ifnull(cost, 0)), MAX(ts)
FROM usage_events GROUP BY 1, 2, 3, 4, 5, 6, 7;

CREATE TRIGGER session_hours_insert AFTER INSERT ON usage_events BEGIN
    INSERT INTO session_hours(bucket, plugin_id, known, session, model, unpriced, currency, requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, last_ts)
    VALUES ((NEW.ts - ((NEW.ts % 3600000 + 3600000) % 3600000)), NEW.plugin_id, NEW.session IS NOT NULL, ifnull(NEW.session, ''), NEW.model, NEW.status <> 0, ifnull(NEW.currency, ''), 1, NEW.input, NEW.cache_read, NEW.cache_write_5m, NEW.cache_write_1h, NEW.output, NEW.reasoning, ifnull(NEW.cost, 0), NEW.ts)
    ON CONFLICT DO UPDATE SET requests = requests + excluded.requests, input = input + excluded.input, cache_read = cache_read + excluded.cache_read, cache_write_5m = cache_write_5m + excluded.cache_write_5m, cache_write_1h = cache_write_1h + excluded.cache_write_1h, output = output + excluded.output, reasoning = reasoning + excluded.reasoning, cost = cost + excluded.cost, last_ts = MAX(last_ts, excluded.last_ts);
END;

CREATE TRIGGER session_hours_delete AFTER DELETE ON usage_events BEGIN
    UPDATE session_hours SET requests = requests - 1,
        input = input - OLD.input, cache_read = cache_read - OLD.cache_read, cache_write_5m = cache_write_5m - OLD.cache_write_5m, cache_write_1h = cache_write_1h - OLD.cache_write_1h, output = output - OLD.output, reasoning = reasoning - OLD.reasoning, cost = cost - ifnull(OLD.cost, 0),
        last_ts = CASE WHEN last_ts = OLD.ts AND requests > 1 THEN COALESCE((
            SELECT MAX(ts) FROM usage_events WHERE session IS OLD.session AND plugin_id = OLD.plugin_id
              AND model = OLD.model AND ts >= bucket AND ts < bucket + 3600000
              AND (status <> 0) = unpriced AND IFNULL(usage_events.currency, '') = session_hours.currency
        ), last_ts) ELSE last_ts END
    WHERE bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
    DELETE FROM session_hours WHERE requests = 0 AND bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
END;

CREATE TRIGGER session_hours_update AFTER UPDATE OF ts, plugin_id, session, model, status, currency, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost ON usage_events BEGIN
    UPDATE session_hours SET requests = requests - 1,
        input = input - OLD.input, cache_read = cache_read - OLD.cache_read, cache_write_5m = cache_write_5m - OLD.cache_write_5m, cache_write_1h = cache_write_1h - OLD.cache_write_1h, output = output - OLD.output, reasoning = reasoning - OLD.reasoning, cost = cost - ifnull(OLD.cost, 0),
        last_ts = CASE WHEN last_ts = OLD.ts AND requests > 1 THEN COALESCE((
            SELECT MAX(ts) FROM usage_events WHERE session IS OLD.session AND plugin_id = OLD.plugin_id
              AND model = OLD.model AND ts >= bucket AND ts < bucket + 3600000
              AND (status <> 0) = unpriced AND IFNULL(usage_events.currency, '') = session_hours.currency
        ), last_ts) ELSE last_ts END
    WHERE bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
    DELETE FROM session_hours WHERE requests = 0 AND bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
    INSERT INTO session_hours(bucket, plugin_id, known, session, model, unpriced, currency, requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, last_ts)
    VALUES ((NEW.ts - ((NEW.ts % 3600000 + 3600000) % 3600000)), NEW.plugin_id, NEW.session IS NOT NULL, ifnull(NEW.session, ''), NEW.model, NEW.status <> 0, ifnull(NEW.currency, ''), 1, NEW.input, NEW.cache_read, NEW.cache_write_5m, NEW.cache_write_1h, NEW.output, NEW.reasoning, ifnull(NEW.cost, 0), NEW.ts)
    ON CONFLICT DO UPDATE SET requests = requests + excluded.requests, input = input + excluded.input, cache_read = cache_read + excluded.cache_read, cache_write_5m = cache_write_5m + excluded.cache_write_5m, cache_write_1h = cache_write_1h + excluded.cache_write_1h, output = output + excluded.output, reasoning = reasoning + excluded.reasoning, cost = cost + excluded.cost, last_ts = MAX(last_ts, excluded.last_ts);
END;
