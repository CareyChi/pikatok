-- The bucket expression matches session_hours, including instants before the epoch.
CREATE TABLE model_hours (
    bucket INTEGER NOT NULL, plugin_id TEXT NOT NULL, provider_known INTEGER NOT NULL,
    provider TEXT NOT NULL, model TEXT NOT NULL, effort TEXT NOT NULL,
    unpriced INTEGER NOT NULL, currency TEXT NOT NULL,
    requests INTEGER NOT NULL, input INTEGER NOT NULL, cache_read INTEGER NOT NULL,
    cache_write_5m INTEGER NOT NULL, cache_write_1h INTEGER NOT NULL,
    output INTEGER NOT NULL, reasoning INTEGER NOT NULL, cost INTEGER NOT NULL,
    last_ts INTEGER NOT NULL, timed_output INTEGER NOT NULL, timed_duration_ms INTEGER NOT NULL,
    PRIMARY KEY (bucket, plugin_id, provider_known, provider, model, effort, unpriced, currency)
) WITHOUT ROWID;

INSERT INTO model_hours
SELECT ts - ((ts % 3600000 + 3600000) % 3600000), plugin_id, provider IS NOT NULL,
       ifnull(provider,''), model, ifnull(effort,''), status <> 0, ifnull(currency,''),
       COUNT(*), SUM(input), SUM(cache_read), SUM(cache_write_5m), SUM(cache_write_1h),
       SUM(output), SUM(reasoning), SUM(ifnull(cost,0)), MAX(ts),
       SUM(CASE WHEN duration_ms > 0 THEN output ELSE 0 END),
       SUM(CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END)
FROM usage_events GROUP BY 1,2,3,4,5,6,7,8;

CREATE TRIGGER model_hours_insert AFTER INSERT ON usage_events BEGIN
    INSERT INTO model_hours VALUES (
        NEW.ts - ((NEW.ts % 3600000 + 3600000) % 3600000), NEW.plugin_id,
        NEW.provider IS NOT NULL, ifnull(NEW.provider,''), NEW.model, ifnull(NEW.effort,''),
        NEW.status <> 0, ifnull(NEW.currency,''), 1, NEW.input, NEW.cache_read,
        NEW.cache_write_5m, NEW.cache_write_1h, NEW.output, NEW.reasoning, ifnull(NEW.cost,0), NEW.ts,
        CASE WHEN NEW.duration_ms > 0 THEN NEW.output ELSE 0 END,
        CASE WHEN NEW.duration_ms > 0 THEN NEW.duration_ms ELSE 0 END)
    ON CONFLICT DO UPDATE SET requests = requests + 1,
        input = input + excluded.input, cache_read = cache_read + excluded.cache_read,
        cache_write_5m = cache_write_5m + excluded.cache_write_5m,
        cache_write_1h = cache_write_1h + excluded.cache_write_1h,
        output = output + excluded.output, reasoning = reasoning + excluded.reasoning,
        cost = cost + excluded.cost, last_ts = max(last_ts, excluded.last_ts),
        timed_output = timed_output + excluded.timed_output,
        timed_duration_ms = timed_duration_ms + excluded.timed_duration_ms;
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

CREATE TRIGGER model_hours_update AFTER UPDATE OF ts, plugin_id, provider, model, effort, status, currency, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, duration_ms ON usage_events BEGIN
    UPDATE model_hours SET requests = requests - 1,
        input = input - OLD.input, cache_read = cache_read - OLD.cache_read,
        cache_write_5m = cache_write_5m - OLD.cache_write_5m,
        cache_write_1h = cache_write_1h - OLD.cache_write_1h,
        output = output - OLD.output, reasoning = reasoning - OLD.reasoning,
        cost = cost - ifnull(OLD.cost,0),
        timed_output = timed_output - CASE WHEN OLD.duration_ms > 0 THEN OLD.output ELSE 0 END,
        timed_duration_ms = timed_duration_ms - CASE WHEN OLD.duration_ms > 0 THEN OLD.duration_ms ELSE 0 END,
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
        CASE WHEN NEW.duration_ms > 0 THEN NEW.duration_ms ELSE 0 END)
    ON CONFLICT DO UPDATE SET requests = requests + 1,
        input = input + excluded.input, cache_read = cache_read + excluded.cache_read,
        cache_write_5m = cache_write_5m + excluded.cache_write_5m,
        cache_write_1h = cache_write_1h + excluded.cache_write_1h,
        output = output + excluded.output, reasoning = reasoning + excluded.reasoning,
        cost = cost + excluded.cost, last_ts = max(last_ts, excluded.last_ts),
        timed_output = timed_output + excluded.timed_output,
        timed_duration_ms = timed_duration_ms + excluded.timed_duration_ms;
END;
