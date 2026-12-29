-- 日汇总以账本保存的 IANA 时区在同一迁移事务内回填；小时桶固定使用 UTC。
ALTER TABLE daily_rollup ADD COLUMN timed_first_token_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE daily_rollup ADD COLUMN first_token_requests INTEGER NOT NULL DEFAULT 0;
ALTER TABLE session_hours ADD COLUMN timed_first_token_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE session_hours ADD COLUMN first_token_requests INTEGER NOT NULL DEFAULT 0;
ALTER TABLE model_hours ADD COLUMN timed_first_token_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE model_hours ADD COLUMN first_token_requests INTEGER NOT NULL DEFAULT 0;

WITH totals AS (
    SELECT ts - ((ts % 3600000 + 3600000) % 3600000) AS k0,
           plugin_id AS k1,
           session IS NOT NULL AS k2,
           ifnull(session,'') AS k3,
           model AS k4,
           status <> 0 AS k5,
           ifnull(currency,'') AS k6,
           SUM(first_token_ms) AS ms, COUNT(*) AS n
    FROM usage_events WHERE first_token_ms IS NOT NULL
    GROUP BY 1,2,3,4,5,6,7
)
UPDATE session_hours SET timed_first_token_ms = totals.ms, first_token_requests = totals.n
FROM totals WHERE session_hours.bucket = totals.k0
  AND session_hours.plugin_id = totals.k1
  AND session_hours.known = totals.k2
  AND session_hours.session = totals.k3
  AND session_hours.model = totals.k4
  AND session_hours.unpriced = totals.k5
  AND session_hours.currency = totals.k6;

WITH totals AS (
    SELECT ts - ((ts % 3600000 + 3600000) % 3600000) AS k0,
           plugin_id AS k1,
           provider IS NOT NULL AS k2,
           ifnull(provider,'') AS k3,
           model AS k4,
           ifnull(effort,'') AS k5,
           status <> 0 AS k6,
           ifnull(currency,'') AS k7,
           SUM(first_token_ms) AS ms, COUNT(*) AS n
    FROM usage_events WHERE first_token_ms IS NOT NULL
    GROUP BY 1,2,3,4,5,6,7,8
)
UPDATE model_hours SET timed_first_token_ms = totals.ms, first_token_requests = totals.n
FROM totals WHERE model_hours.bucket = totals.k0
  AND model_hours.plugin_id = totals.k1
  AND model_hours.provider_known = totals.k2
  AND model_hours.provider = totals.k3
  AND model_hours.model = totals.k4
  AND model_hours.effort = totals.k5
  AND model_hours.unpriced = totals.k6
  AND model_hours.currency = totals.k7;

DROP TRIGGER session_hours_insert;
DROP TRIGGER session_hours_delete;
DROP TRIGGER session_hours_update;

CREATE TRIGGER session_hours_insert AFTER INSERT ON usage_events BEGIN
    INSERT INTO session_hours(bucket, plugin_id, known, session, model, unpriced, currency, requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, last_ts, timed_output, timed_duration_ms, timed_first_token_ms, first_token_requests)
    VALUES ((NEW.ts - ((NEW.ts % 3600000 + 3600000) % 3600000)), NEW.plugin_id, NEW.session IS NOT NULL, ifnull(NEW.session, ''), NEW.model, NEW.status <> 0, ifnull(NEW.currency, ''), 1, NEW.input, NEW.cache_read, NEW.cache_write_5m, NEW.cache_write_1h, NEW.output, NEW.reasoning, ifnull(NEW.cost, 0), NEW.ts, CASE WHEN NEW.duration_ms > 0 THEN NEW.output ELSE 0 END, CASE WHEN NEW.duration_ms > 0 THEN NEW.duration_ms ELSE 0 END,
        ifnull(NEW.first_token_ms,0), NEW.first_token_ms IS NOT NULL)
    ON CONFLICT DO UPDATE SET requests = requests + excluded.requests, input = input + excluded.input, cache_read = cache_read + excluded.cache_read, cache_write_5m = cache_write_5m + excluded.cache_write_5m, cache_write_1h = cache_write_1h + excluded.cache_write_1h, output = output + excluded.output, reasoning = reasoning + excluded.reasoning, cost = cost + excluded.cost, last_ts = MAX(last_ts, excluded.last_ts), timed_output = timed_output + excluded.timed_output, timed_duration_ms = timed_duration_ms + excluded.timed_duration_ms,
        timed_first_token_ms = timed_first_token_ms + excluded.timed_first_token_ms,
        first_token_requests = first_token_requests + excluded.first_token_requests;
END;

CREATE TRIGGER session_hours_delete AFTER DELETE ON usage_events BEGIN
    UPDATE session_hours SET requests = requests - 1,
        input = input - OLD.input, cache_read = cache_read - OLD.cache_read, cache_write_5m = cache_write_5m - OLD.cache_write_5m, cache_write_1h = cache_write_1h - OLD.cache_write_1h, output = output - OLD.output, reasoning = reasoning - OLD.reasoning, cost = cost - ifnull(OLD.cost, 0),
        timed_output = timed_output - CASE WHEN OLD.duration_ms > 0 THEN OLD.output ELSE 0 END,
        timed_duration_ms = timed_duration_ms - CASE WHEN OLD.duration_ms > 0 THEN OLD.duration_ms ELSE 0 END,
        timed_first_token_ms = timed_first_token_ms - ifnull(OLD.first_token_ms,0),
        first_token_requests = first_token_requests - (OLD.first_token_ms IS NOT NULL),
        last_ts = CASE WHEN last_ts = OLD.ts AND requests > 1 THEN COALESCE((
            SELECT MAX(ts) FROM usage_events WHERE session IS OLD.session AND plugin_id = OLD.plugin_id
              AND model = OLD.model AND ts >= bucket AND ts < bucket + 3600000
              AND (status <> 0) = unpriced AND IFNULL(usage_events.currency, '') = session_hours.currency
        ), last_ts) ELSE last_ts END
    WHERE bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
    DELETE FROM session_hours WHERE requests = 0 AND bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
END;

CREATE TRIGGER session_hours_update AFTER UPDATE OF ts, plugin_id, session, model, status, currency, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, duration_ms, first_token_ms ON usage_events BEGIN
    UPDATE session_hours SET requests = requests - 1,
        input = input - OLD.input, cache_read = cache_read - OLD.cache_read, cache_write_5m = cache_write_5m - OLD.cache_write_5m, cache_write_1h = cache_write_1h - OLD.cache_write_1h, output = output - OLD.output, reasoning = reasoning - OLD.reasoning, cost = cost - ifnull(OLD.cost, 0),
        timed_output = timed_output - CASE WHEN OLD.duration_ms > 0 THEN OLD.output ELSE 0 END,
        timed_duration_ms = timed_duration_ms - CASE WHEN OLD.duration_ms > 0 THEN OLD.duration_ms ELSE 0 END,
        timed_first_token_ms = timed_first_token_ms - ifnull(OLD.first_token_ms,0),
        first_token_requests = first_token_requests - (OLD.first_token_ms IS NOT NULL),
        last_ts = CASE WHEN last_ts = OLD.ts AND requests > 1 THEN COALESCE((
            SELECT MAX(ts) FROM usage_events WHERE session IS OLD.session AND plugin_id = OLD.plugin_id
              AND model = OLD.model AND ts >= bucket AND ts < bucket + 3600000
              AND (status <> 0) = unpriced AND IFNULL(usage_events.currency, '') = session_hours.currency
        ), last_ts) ELSE last_ts END
    WHERE bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
    DELETE FROM session_hours WHERE requests = 0 AND bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
    INSERT INTO session_hours(bucket, plugin_id, known, session, model, unpriced, currency, requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, last_ts, timed_output, timed_duration_ms, timed_first_token_ms, first_token_requests)
    VALUES ((NEW.ts - ((NEW.ts % 3600000 + 3600000) % 3600000)), NEW.plugin_id, NEW.session IS NOT NULL, ifnull(NEW.session, ''), NEW.model, NEW.status <> 0, ifnull(NEW.currency, ''), 1, NEW.input, NEW.cache_read, NEW.cache_write_5m, NEW.cache_write_1h, NEW.output, NEW.reasoning, ifnull(NEW.cost, 0), NEW.ts, CASE WHEN NEW.duration_ms > 0 THEN NEW.output ELSE 0 END, CASE WHEN NEW.duration_ms > 0 THEN NEW.duration_ms ELSE 0 END,
        ifnull(NEW.first_token_ms,0), NEW.first_token_ms IS NOT NULL)
    ON CONFLICT DO UPDATE SET requests = requests + excluded.requests, input = input + excluded.input, cache_read = cache_read + excluded.cache_read, cache_write_5m = cache_write_5m + excluded.cache_write_5m, cache_write_1h = cache_write_1h + excluded.cache_write_1h, output = output + excluded.output, reasoning = reasoning + excluded.reasoning, cost = cost + excluded.cost, last_ts = MAX(last_ts, excluded.last_ts), timed_output = timed_output + excluded.timed_output, timed_duration_ms = timed_duration_ms + excluded.timed_duration_ms,
        timed_first_token_ms = timed_first_token_ms + excluded.timed_first_token_ms,
        first_token_requests = first_token_requests + excluded.first_token_requests;
END;

DROP TRIGGER model_hours_insert;
DROP TRIGGER model_hours_delete;
DROP TRIGGER model_hours_update;

CREATE TRIGGER model_hours_insert AFTER INSERT ON usage_events BEGIN
    INSERT INTO model_hours VALUES (
        NEW.ts - ((NEW.ts % 3600000 + 3600000) % 3600000), NEW.plugin_id,
        NEW.provider IS NOT NULL, ifnull(NEW.provider,''), NEW.model, ifnull(NEW.effort,''),
        NEW.status <> 0, ifnull(NEW.currency,''), 1, NEW.input, NEW.cache_read,
        NEW.cache_write_5m, NEW.cache_write_1h, NEW.output, NEW.reasoning, ifnull(NEW.cost,0), NEW.ts,
        CASE WHEN NEW.duration_ms > 0 THEN NEW.output ELSE 0 END,
        CASE WHEN NEW.duration_ms > 0 THEN NEW.duration_ms ELSE 0 END,
        ifnull(NEW.first_token_ms,0), NEW.first_token_ms IS NOT NULL)
    ON CONFLICT DO UPDATE SET requests = requests + 1,
        input = input + excluded.input, cache_read = cache_read + excluded.cache_read,
        cache_write_5m = cache_write_5m + excluded.cache_write_5m,
        cache_write_1h = cache_write_1h + excluded.cache_write_1h,
        output = output + excluded.output, reasoning = reasoning + excluded.reasoning,
        cost = cost + excluded.cost, last_ts = max(last_ts, excluded.last_ts),
        timed_output = timed_output + excluded.timed_output,
        timed_duration_ms = timed_duration_ms + excluded.timed_duration_ms,
        timed_first_token_ms = timed_first_token_ms + excluded.timed_first_token_ms,
        first_token_requests = first_token_requests + excluded.first_token_requests;
END;

CREATE TRIGGER model_hours_delete AFTER DELETE ON usage_events BEGIN
    UPDATE model_hours SET requests = requests - 1,
        input = input - OLD.input, cache_read = cache_read - OLD.cache_read,
        cache_write_5m = cache_write_5m - OLD.cache_write_5m,
        cache_write_1h = cache_write_1h - OLD.cache_write_1h,
        output = output - OLD.output, reasoning = reasoning - OLD.reasoning,
        cost = cost - ifnull(OLD.cost,0),
        timed_output = timed_output - CASE WHEN OLD.duration_ms > 0 THEN OLD.output ELSE 0 END,
        timed_duration_ms = timed_duration_ms - CASE WHEN OLD.duration_ms > 0 THEN OLD.duration_ms ELSE 0 END,
        timed_first_token_ms = timed_first_token_ms - ifnull(OLD.first_token_ms,0),
        first_token_requests = first_token_requests - (OLD.first_token_ms IS NOT NULL),
        last_ts = CASE WHEN last_ts = OLD.ts AND requests > 1 THEN (
            SELECT max(u.ts) FROM usage_events u
            WHERE u.model = OLD.model AND u.ts >= model_hours.bucket AND u.ts < model_hours.bucket + 3600000
              AND u.plugin_id = OLD.plugin_id AND +u.provider IS OLD.provider AND ifnull(u.effort,'') = model_hours.effort
              AND (u.status <> 0) = model_hours.unpriced AND ifnull(u.currency,'') = model_hours.currency
        ) ELSE last_ts END
    WHERE bucket = OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000)
      AND plugin_id = OLD.plugin_id AND provider_known = (OLD.provider IS NOT NULL)
      AND provider = ifnull(OLD.provider,'') AND model = OLD.model AND effort = ifnull(OLD.effort,'')
      AND unpriced = (OLD.status <> 0) AND currency = ifnull(OLD.currency,'');
    DELETE FROM model_hours WHERE requests = 0 AND bucket = OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000)
      AND plugin_id = OLD.plugin_id AND provider_known = (OLD.provider IS NOT NULL)
      AND provider = ifnull(OLD.provider,'') AND model = OLD.model AND effort = ifnull(OLD.effort,'')
      AND unpriced = (OLD.status <> 0) AND currency = ifnull(OLD.currency,'');
END;

CREATE TRIGGER model_hours_update AFTER UPDATE OF ts, plugin_id, provider, model, effort, status, currency, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, duration_ms, first_token_ms ON usage_events BEGIN
    UPDATE model_hours SET requests = requests - 1,
        input = input - OLD.input, cache_read = cache_read - OLD.cache_read,
        cache_write_5m = cache_write_5m - OLD.cache_write_5m,
        cache_write_1h = cache_write_1h - OLD.cache_write_1h,
        output = output - OLD.output, reasoning = reasoning - OLD.reasoning,
        cost = cost - ifnull(OLD.cost,0),
        timed_output = timed_output - CASE WHEN OLD.duration_ms > 0 THEN OLD.output ELSE 0 END,
        timed_duration_ms = timed_duration_ms - CASE WHEN OLD.duration_ms > 0 THEN OLD.duration_ms ELSE 0 END,
        timed_first_token_ms = timed_first_token_ms - ifnull(OLD.first_token_ms,0),
        first_token_requests = first_token_requests - (OLD.first_token_ms IS NOT NULL),
        last_ts = CASE WHEN last_ts = OLD.ts AND requests > 1 THEN (
            SELECT max(u.ts) FROM usage_events u
            WHERE u.model = OLD.model AND u.ts >= model_hours.bucket AND u.ts < model_hours.bucket + 3600000
              AND u.plugin_id = OLD.plugin_id AND +u.provider IS OLD.provider AND ifnull(u.effort,'') = model_hours.effort
              AND (u.status <> 0) = model_hours.unpriced AND ifnull(u.currency,'') = model_hours.currency
        ) ELSE last_ts END
    WHERE bucket = OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000)
      AND plugin_id = OLD.plugin_id AND provider_known = (OLD.provider IS NOT NULL)
      AND provider = ifnull(OLD.provider,'') AND model = OLD.model AND effort = ifnull(OLD.effort,'')
      AND unpriced = (OLD.status <> 0) AND currency = ifnull(OLD.currency,'');
    DELETE FROM model_hours WHERE requests = 0 AND bucket = OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000)
      AND plugin_id = OLD.plugin_id AND provider_known = (OLD.provider IS NOT NULL)
      AND provider = ifnull(OLD.provider,'') AND model = OLD.model AND effort = ifnull(OLD.effort,'')
      AND unpriced = (OLD.status <> 0) AND currency = ifnull(OLD.currency,'');
    INSERT INTO model_hours VALUES (
        NEW.ts - ((NEW.ts % 3600000 + 3600000) % 3600000), NEW.plugin_id,
        NEW.provider IS NOT NULL, ifnull(NEW.provider,''), NEW.model, ifnull(NEW.effort,''),
        NEW.status <> 0, ifnull(NEW.currency,''), 1, NEW.input, NEW.cache_read,
        NEW.cache_write_5m, NEW.cache_write_1h, NEW.output, NEW.reasoning, ifnull(NEW.cost,0), NEW.ts,
        CASE WHEN NEW.duration_ms > 0 THEN NEW.output ELSE 0 END,
        CASE WHEN NEW.duration_ms > 0 THEN NEW.duration_ms ELSE 0 END,
        ifnull(NEW.first_token_ms,0), NEW.first_token_ms IS NOT NULL)
    ON CONFLICT DO UPDATE SET requests = requests + 1,
        input = input + excluded.input, cache_read = cache_read + excluded.cache_read,
        cache_write_5m = cache_write_5m + excluded.cache_write_5m,
        cache_write_1h = cache_write_1h + excluded.cache_write_1h,
        output = output + excluded.output, reasoning = reasoning + excluded.reasoning,
        cost = cost + excluded.cost, last_ts = max(last_ts, excluded.last_ts),
        timed_output = timed_output + excluded.timed_output,
        timed_duration_ms = timed_duration_ms + excluded.timed_duration_ms,
        timed_first_token_ms = timed_first_token_ms + excluded.timed_first_token_ms,
        first_token_requests = first_token_requests + excluded.first_token_requests;
END;
