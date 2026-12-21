-- 分组属于窗口元数据，不更改稳定的额度项目标识或既有账本。
ALTER TABLE quota_snapshots ADD COLUMN window_group TEXT;
