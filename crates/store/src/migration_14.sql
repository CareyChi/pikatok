CREATE TABLE quota_group_visibility (
    account_id INTEGER NOT NULL REFERENCES quota_accounts(id) ON DELETE CASCADE,
    group_name TEXT NOT NULL,
    visible INTEGER NOT NULL CHECK(visible IN (0,1)),
    PRIMARY KEY (account_id, group_name)
);
