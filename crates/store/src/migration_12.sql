-- 短名属于来源元数据；不清账本摘要、去重断点、用量或文件游标。
-- v11 的截断预览是 12 个 Unicode 标量加省略号。普通文本即使恰好同形也要由原文证实。
CREATE TABLE prompt_backfill_v12 (
    source_seq INTEGER PRIMARY KEY REFERENCES session_info_sources(seq) ON DELETE CASCADE,
    file_key TEXT NOT NULL,
    old_prompt TEXT NOT NULL,
    failed_size INTEGER,
    failed_mtime TEXT
);
INSERT INTO prompt_backfill_v12(source_seq,file_key,old_prompt)
SELECT s.seq,f.file_key,s.prompt FROM session_info_sources s JOIN files f ON f.id=s.file_id
-- SQLite length(TEXT) 在内嵌 U+0000 处停止；此类少见字符串在写端再按标量判断。
WHERE (length(s.prompt)=13 OR instr(s.prompt,char(0))>0)
  AND substr(CAST(s.prompt AS BLOB),-3)=x'e280a6';
