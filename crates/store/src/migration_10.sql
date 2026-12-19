ALTER TABLE usage_events ADD COLUMN duration_ms INTEGER;
ALTER TABLE usage_events ADD COLUMN first_token_ms INTEGER;
ALTER TABLE daily_rollup ADD COLUMN timed_output INTEGER NOT NULL DEFAULT 0;
ALTER TABLE daily_rollup ADD COLUMN timed_duration_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE session_hours ADD COLUMN timed_output INTEGER NOT NULL DEFAULT 0;
ALTER TABLE session_hours ADD COLUMN timed_duration_ms INTEGER NOT NULL DEFAULT 0;

DROP TRIGGER session_hours_insert;
DROP TRIGGER session_hours_delete;
DROP TRIGGER session_hours_update;

CREATE TRIGGER session_hours_insert AFTER INSERT ON usage_events BEGIN
    INSERT INTO session_hours(bucket, plugin_id, known, session, model, unpriced, currency, requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, last_ts, timed_output, timed_duration_ms)
    VALUES ((NEW.ts - ((NEW.ts % 3600000 + 3600000) % 3600000)), NEW.plugin_id, NEW.session IS NOT NULL, ifnull(NEW.session, ''), NEW.model, NEW.status <> 0, ifnull(NEW.currency, ''), 1, NEW.input, NEW.cache_read, NEW.cache_write_5m, NEW.cache_write_1h, NEW.output, NEW.reasoning, ifnull(NEW.cost, 0), NEW.ts, CASE WHEN NEW.duration_ms > 0 THEN NEW.output ELSE 0 END, CASE WHEN NEW.duration_ms > 0 THEN NEW.duration_ms ELSE 0 END)
    ON CONFLICT DO UPDATE SET requests = requests + excluded.requests, input = input + excluded.input, cache_read = cache_read + excluded.cache_read, cache_write_5m = cache_write_5m + excluded.cache_write_5m, cache_write_1h = cache_write_1h + excluded.cache_write_1h, output = output + excluded.output, reasoning = reasoning + excluded.reasoning, cost = cost + excluded.cost, last_ts = MAX(last_ts, excluded.last_ts), timed_output = timed_output + excluded.timed_output, timed_duration_ms = timed_duration_ms + excluded.timed_duration_ms;
END;

CREATE TRIGGER session_hours_delete AFTER DELETE ON usage_events BEGIN
    UPDATE session_hours SET requests = requests - 1,
        input = input - OLD.input, cache_read = cache_read - OLD.cache_read, cache_write_5m = cache_write_5m - OLD.cache_write_5m, cache_write_1h = cache_write_1h - OLD.cache_write_1h, output = output - OLD.output, reasoning = reasoning - OLD.reasoning, cost = cost - ifnull(OLD.cost, 0),
        timed_output = timed_output - CASE WHEN OLD.duration_ms > 0 THEN OLD.output ELSE 0 END,
        timed_duration_ms = timed_duration_ms - CASE WHEN OLD.duration_ms > 0 THEN OLD.duration_ms ELSE 0 END,
        last_ts = CASE WHEN last_ts = OLD.ts AND requests > 1 THEN COALESCE((
            SELECT MAX(ts) FROM usage_events WHERE session IS OLD.session AND plugin_id = OLD.plugin_id
              AND model = OLD.model AND ts >= bucket AND ts < bucket + 3600000
              AND (status <> 0) = unpriced AND IFNULL(usage_events.currency, '') = session_hours.currency
        ), last_ts) ELSE last_ts END
    WHERE bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
    DELETE FROM session_hours WHERE requests = 0 AND bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
END;

CREATE TRIGGER session_hours_update AFTER UPDATE OF ts, plugin_id, session, model, status, currency, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, duration_ms ON usage_events BEGIN
    UPDATE session_hours SET requests = requests - 1,
        input = input - OLD.input, cache_read = cache_read - OLD.cache_read, cache_write_5m = cache_write_5m - OLD.cache_write_5m, cache_write_1h = cache_write_1h - OLD.cache_write_1h, output = output - OLD.output, reasoning = reasoning - OLD.reasoning, cost = cost - ifnull(OLD.cost, 0),
        timed_output = timed_output - CASE WHEN OLD.duration_ms > 0 THEN OLD.output ELSE 0 END,
        timed_duration_ms = timed_duration_ms - CASE WHEN OLD.duration_ms > 0 THEN OLD.duration_ms ELSE 0 END,
        last_ts = CASE WHEN last_ts = OLD.ts AND requests > 1 THEN COALESCE((
            SELECT MAX(ts) FROM usage_events WHERE session IS OLD.session AND plugin_id = OLD.plugin_id
              AND model = OLD.model AND ts >= bucket AND ts < bucket + 3600000
              AND (status <> 0) = unpriced AND IFNULL(usage_events.currency, '') = session_hours.currency
        ), last_ts) ELSE last_ts END
    WHERE bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
    DELETE FROM session_hours WHERE requests = 0 AND bucket = ((OLD.ts - ((OLD.ts % 3600000 + 3600000) % 3600000))) AND plugin_id = (OLD.plugin_id) AND known = (OLD.session IS NOT NULL) AND session = (ifnull(OLD.session, '')) AND model = (OLD.model) AND unpriced = (OLD.status <> 0) AND currency = (ifnull(OLD.currency, ''));
    INSERT INTO session_hours(bucket, plugin_id, known, session, model, unpriced, currency, requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, last_ts, timed_output, timed_duration_ms)
    VALUES ((NEW.ts - ((NEW.ts % 3600000 + 3600000) % 3600000)), NEW.plugin_id, NEW.session IS NOT NULL, ifnull(NEW.session, ''), NEW.model, NEW.status <> 0, ifnull(NEW.currency, ''), 1, NEW.input, NEW.cache_read, NEW.cache_write_5m, NEW.cache_write_1h, NEW.output, NEW.reasoning, ifnull(NEW.cost, 0), NEW.ts, CASE WHEN NEW.duration_ms > 0 THEN NEW.output ELSE 0 END, CASE WHEN NEW.duration_ms > 0 THEN NEW.duration_ms ELSE 0 END)
    ON CONFLICT DO UPDATE SET requests = requests + excluded.requests, input = input + excluded.input, cache_read = cache_read + excluded.cache_read, cache_write_5m = cache_write_5m + excluded.cache_write_5m, cache_write_1h = cache_write_1h + excluded.cache_write_1h, output = output + excluded.output, reasoning = reasoning + excluded.reasoning, cost = cost + excluded.cost, last_ts = MAX(last_ts, excluded.last_ts), timed_output = timed_output + excluded.timed_output, timed_duration_ms = timed_duration_ms + excluded.timed_duration_ms;
END;
