# 内置价格录入备注

本文件记录内置价格表（`crates/pricing/data/prices.json`）各厂商与模型条目的录入依据与取舍；增删改价格条目时同步更新。计价规则见 [pricing.md](pricing.md)。

## Anthropic

**模型条目**

- `claude-fable-5-2`：定价页：Fable 5.2 标准价与 Fast mode 价均明确列出。
- `claude-mythos-5-2`：定价页：标准价与 Fast mode 价明确列出；限量（需组织验证）；发布日见模型页（Released November 9, 2026）。
- `claude-fable-5-1`：定价页：Fable 5.1 标准价明确列出，无 Fast mode 价格。
- `claude-mythos-5-1`：限量（需组织验证）；模型页列价，发布日 2026-09-01（Released September 1, 2026），定价页一致。
- `claude-fable-5`：定价页：Fable 5 标准价明确列出，无 Fast mode 价格。
- `claude-mythos-5`：限量（需组织验证）；模型页列价，发布日 2026-06-09（Released June 9, 2026），定价页一致。
- `claude-opus-5-5`：定价页：Opus 5.5 标准价与 Fast mode 价明确列出。
- `claude-opus-5`：定价页：Opus 5 标准价与研究预览 Fast mode 价格明确列出。
- `claude-opus-4-8`：定价页：Opus 4.8（legacy）标准价明确列出。
- `claude-opus-4-7`：定价页：Opus 4.7（legacy）标准价明确列出。
- `claude-opus-4-6`：定价页：Opus 4.6（legacy）标准价明确列出。
- `claude-opus-4-5-20251101`：定价页：Opus 4.5 明确列价；200K 窗口未列长上下文价，别名与快照精确匹配，Released 使用页面日期而非 ID 日期。
- `claude-opus-4-1-20250805`：定价页列价（页面标注：除 Google Cloud 与 Bedrock 外已退役）；2026-08-05 已退役（停用公告 https://platform.claude.com/docs/en/about-claude/model-deprecations）；发布日 2025-08-05 见 https://www.anthropic.com/news/claude-opus-4-1；200K 窗口无长上下文价。
- `claude-opus-4-20250514`、`claude-sonnet-4-20250514`：定价页列价（页面标注：除 Google Cloud 外已退役）；2026-06-15 已退役（停用公告 https://platform.claude.com/docs/en/about-claude/model-deprecations）；发布日 2025-05-22 见 https://www.anthropic.com/news/claude-4；200K 窗口无长上下文价。
- `claude-sonnet-5-5`：定价页：Sonnet 5.5 标准价明确列出；未列 Fast mode 价格。
- `claude-sonnet-5`：定价页：Sonnet 5 现行价为 $2/$10；脚注明确取消已计划的 $3/$15 调价，不另增价格行。
- `claude-sonnet-4-6`：定价页：Sonnet 4.6（legacy）标准价明确列出。
- `claude-sonnet-4-5-20250929`：定价页列价（页面标注：除 Amazon Bedrock 外已退役）；别名 claude-sonnet-4-5 与快照均列入停用公告的退役范围；2026-11-30 已从 Anthropic 平台退役（停用公告 https://platform.claude.com/docs/en/about-claude/model-deprecations）；发布日 2025-09-29 见 https://www.anthropic.com/news/claude-sonnet-4-5；200K 窗口无长上下文价。
- `claude-haiku-5-5`：定价页：Haiku 5.5 按完整 prompt 长度整单跳档，含缓存读写，100,000 边界属标准档。
- `claude-haiku-4-5-20251001`：Haiku 4.5 价格明确；200K 窗口未列长上下文价，ID 日期不是 Released 日，总览与退役页的状态描述不一致。

## Google

**通用说明**

- 核对日期 2026-12-19，对照 https://aistudio.google.com/docs/pricing 及其缓存页、模型页。除 `gemini-4-argon`（页面已不列）与 `gemini-4-carbon` 的 2026-11-10 优惠价行（页面已不列）外，其余录入的价格行在该页均已核对一致。
- Gemini 4 系列（carbon、neon、hydrogen，以及模型页“All Gemini 4 models”表与缓存页表中列为 Gemini 4 的 helium）：定价页与缓存页写明“所有 Gemini 4 模型”自 2027-01-12 起缓存写入为服务档基础输入价的 1.25 倍。录为 `from` 为 2027-01-12 的新价格组（标准与 Priority），输入、缓存读、输出与现行相同，另写 `cache_write_5m`；旧组不改，2027-01-11 及之前仍按旧组计价（无写入单价）。

**模型条目**

- `gemini-3.1-pro-preview`：200k 阈值两档；按整单跳档录入（页面未说明计档口径）；未录缓存存储费；匹配规则含 `gemini-3.1-pro-preview-customtools`（定价页同一节标注两者同价，Custom Tools 端点注明 Same as Gemini 3.1 Pro Preview）；生效日未标明，按 D30 取 2025-01-01。
- `gemini-3.8-flash`：标准与 Priority 分别分两段，第一段至 2026-12-31、2027-01-01 起第二段，第一段起始生效日未标明，按 D30 取 2025-01-01；长上下文档位未找到；未录缓存存储费。
- `gemini-3.6-flash`：标准与 Priority 两段价与 3.8 Flash 相同（页面 3.6 Flash 节逐行一致）；首段生效日未标明，长上下文档位未找到。
- `gemini-3.5-flash-lite`：文本、图像、视频、音频的输入单价相同；长上下文档位未找到；未录缓存存储费；生效日未标明，按 D30 取 2025-01-01。
- `gemini-3.1-flash-lite`、`gemini-2.5-flash-lite`：只录文本、图像、视频价格，未录音频价格；长上下文档位未找到；生效日未标明，按 D30 取 2025-01-01。
- `gemini-3-flash-preview`：页面标为旧版；只录文本、图像、视频价格，未录音频价格；长上下文档位未找到；生效日未标明，按 D30 取 2025-01-01。
- `gemini-4-carbon`：只有隐式缓存读价；上下文加价档与存储价格未找到；页面未将该模型归入 Pro、Flash 或 Flash-Lite；优惠期至 2026-11-30 结束，优惠价只公布输入与输出（生效日与优惠价来源：https://ai.google.dev/gemini-api/docs/changelog）；2027-01-12 起写入价 5.00（标准）/ 9.00（Priority）。
- `gemini-4-neon`：只有隐式缓存读价；虽列有 1M 上下文窗口但未找到长上下文价格档；未推断模型类别；生效日未标明，按 D30 取 2025-01-01；2027-01-12 起写入价 3.75（标准）/ 6.75（Priority）。
- `gemini-helium`：定价页 Gemini Helium 节：标准 $1.50 / $7.50（缓存读 $0.075），Priority $2.70 / $13.50（缓存读 $0.135）；只有隐式缓存读价；生效日未标明，按 D30 取 2025-01-01。模型页 “All Gemini 4 models” 表列入 Helium，故同样录 2027-01-12 写入组（标准 1.875、Priority 3.375）。
- `gemini-4-hydrogen`：只有隐式缓存读价；长上下文价格档未找到；未录邀请制 Contributor 层级；生效日未标明，按 D30 取 2025-01-01；2027-01-12 起写入价 1.875（标准）/ 3.375（Priority）。
- `gemini-4-argon`：已弃用；2026-12-19 的定价页已不再列出，checked 保持 2026-12-08；模型页称自 2026-12-15 起请求路由到 Carbon（按 Carbon 价计），本表不另录；不录 2027 写入组。
- `gemini-3.6-flash`（层级：priority，生效日：2025-01-01）、`gemini-3.6-flash`（层级：priority，生效日：2027-01-01）、`gemini-4-neon`（层级：priority，生效日：2025-01-01）、`gemini-4-hydrogen`（层级：priority，生效日：2025-01-01）：2026-12-19 对照定价页一致。
- `gemini-4-carbon`（层级：standard，生效日：2026-11-10）：优惠价（2026-11-10 至 2026-11-30），只公布输入与输出；来源：https://ai.google.dev/gemini-api/docs/changelog。2026-12-19 的定价页已不含此优惠价，该行未能在当前页面核对。
- `gemini-4-carbon`（层级：standard，生效日：2026-12-01）：2026-12-19 对照定价页一致；生效日来源：https://ai.google.dev/gemini-api/docs/changelog
- `gemini-4-carbon`（层级：priority，生效日：2026-12-01）：2026-12-19 对照定价页一致；生效日来源：https://ai.google.dev/gemini-api/docs/changelog
- `gemini-4-argon`（层级：standard 与 priority，生效日：2026-12-01）：† 单次抓取，待复核；生效日来源：https://ai.google.dev/gemini-api/docs/changelog

## 小米 MiMo

**通用说明**

- 小米 MiMo 国内人民币价，单位元 / 百万 tokens。
- 来源：https://mimo.mi.com/docs/en-US/price/pay-as-you-go（查阅 2026-12-07；zh-CN 页数字一致）。
- 页面未写生效日，按 D30 取 2025-01-01。无上下文分档，计档口径不影响计价。
- 批量推理价不录（D74）。海外美元价不录。
- “缓存写入：限时免费”没有原价，按 0 录入（D74）；页面未区分 TTL，录入 5m 字段。
- 缓存命中按页面的缓存命中价录入。

## MiniMax

**通用说明**

- MiniMax 中国内地（北京）人民币价，单位元 / 百万 tokens。
- 来源：https://platform.minimax.cn/docs/pricing/overview（查阅 2026-12-07）。
- 页面每行上方为划线原价、下方为现价（永久五折），录入现价（D74）。
- 页面未写生效日，按 D30 取 2025-01-01。
- “k”未定义，按 1000 计（D72），512k 为 512000。
- 页面未说明计档口径，有档位的模型按 prompt_total 录入（口径同 Google 节）。
- API 模型 id 页面只给显示名，按显示名录入，匹配不区分大小写。

**模型条目**

- `MiniMax-M3`：MiniMax-M3 位于页面“历史模型”区块但仍列价，按 D30 ① 录入。
- `MiniMax-M3`（层级：priority，生效日：2025-01-01）：优先层级按标准价的 1.5 倍计费，与页面现价一致。

## Moonshot（Kimi）

**通用说明**

- Moonshot Kimi 中国内地（北京）人民币价，单位元 / 百万 tokens。
- 来源：https://platform.kimi.com/docs/pricing/chat（查阅 2026-12-07）。
- 页面未写生效日，按 D30 取 2025-01-01。无输入长度分档，计档口径不影响计价。
- 批量推理价（标准价的 60%）页面未给具体数字，未录入。

**模型条目**

- `kimi-k3.1-pro-highspeed`：kimi-k3.1-pro-highspeed 为页面独立模型条目，按标准层级录入。

## OpenAI

**通用说明**

- 核对日期 2026-12-19，对照 https://developers.openai.com/api/docs/pricing（标准与 Fast 行）及各模型页。原文的 Fast 即 `priority` 层级。
- GPT-5.6 及之后的模型（`gpt-6.3-astra`、`gpt-6.2-astra`、`gpt-6.2-sol`、`gpt-6.1-sol`、`gpt-6.1-terra`、`gpt-6-astra`、`gpt-6-sol`、`gpt-6-luna`、`gpt-5.6-sol`、`gpt-5.6-terra`、`gpt-5.6-luna`）每个价格行录 `cache_write_5m`，取定价页的 30m write 价（默认缓存时长，等于该行输入价的 1.25 倍；TTL 对不上的默认时长写入按惯例录在 5m 字段）。12 小时写入价没有对应字段，未录入。
- GPT-5.5 及更早的模型官方写明没有额外写入费，不录写入单价。
- Ultrafast、Batch、Flex、区域与 FedRAMP 加价未录入。

**模型条目**

- `gpt-6.3-astra`：生效日期未标明且报告未找到模型发布日期；标准与 Fast 行的短档、长档（超过 272000 输入 token 整单跳档）均录；未录 Ultrafast，定价页注明该模型不支持 Flex。
- `gpt-6.2-astra`：生效日期未标明且报告未找到模型发布日期；Priority 短档与长档取官方定价页 Fast 行。未录 Ultrafast。
- `gpt-6.2-sol`、`gpt-6-astra`、`gpt-6.1-sol`、`gpt-6.1-terra`、`gpt-6-luna`、`gpt-5.6-sol`、`gpt-5.6-terra`、`gpt-5.6-luna`：生效日期未标明且报告未找到模型发布日期；Priority 短档与长档取官方定价页 Fast 行。
- `gpt-6-sol`：生效日期未标明且报告未找到模型发布日期；Priority 短档与长档取官方定价页 Fast 行。标准缓存读价取定价页。
- `gpt-5.5`：生效日期未标明且报告未找到模型发布日期；2026-12-19 对照定价页，标准短档与长档、Priority 短档一致；Priority 未提供长档数值；缓存写入未列；Flex 未录。
- `gpt-5.5-pro`：生效日期未标明且报告未找到模型发布日期。模型页未说明长档，标准长档来源为官方定价页。
- `gpt-5.5-pro`（层级：standard，生效日：2025-01-01）、`gpt-5.4-pro`（层级：standard，生效日：2025-01-01）：标准长档为超过 272000 token 的整单跳档价；缓存读价未列。
- `gpt-5.4`：生效日期未标明且报告未找到模型发布日期；核验事项：Priority 未提供长档数值，故仅录短档。
- `gpt-5.4-pro`：生效日期未标明且报告未找到模型发布日期。模型页说明超过 272K 输入按 2 倍、输出按 1.5 倍计价，与官方定价页数值一致。
- `gpt-5.3-codex`：仅定价页，未逐个核对模型页；生效日期未标明且报告未找到模型发布日期；核验事项：定价页的 Fast 价按规范映射为 priority，Batch 未列。
- `gpt-5-codex`：GPT-5-Codex 已于 2026-07-23 下线，定价页未列，官方模型页仍列历史价格；2026-12-19 模型页核对一致（输入 1.25、缓存读 0.125、输出 10）。 生效日期未标明且报告未找到模型发布日期。
- `gpt-5`：2026-12-19 核对时定价页未列；GPT-5-Codex 模型页的对比表列价一致（1.25 / 0.125 / 10），但 source_url 指向定价页，故 checked 保持 2026-12-07，价格未复核。
- `gpt-5-mini`、`gpt-5-nano`、`gpt-5-pro`、`o3`、`o3-pro`：2026-12-19 核对时定价页与模型页原文中均未找到，checked 保持 2026-12-07，价格未复核；生效日期未标明且报告未找到模型发布日期。
- `gpt-5.4-mini`、`gpt-5.2`、`gpt-4.1`、`gpt-4.1-mini`、`gpt-4o`、`gpt-4o-mini`：仅定价页，未逐个核对模型页；生效日期未标明且报告未找到模型发布日期；核验事项：报告未提供长上下文档位价格。
- `gpt-5.4-nano`：仅定价页，未逐个核对模型页；生效日期未标明且报告未找到模型发布日期；核验事项：Priority 未列。
- `gpt-5.2-pro`：仅定价页，未逐个核对模型页；生效日期未标明且报告未找到模型发布日期；核验事项：Batch 价未录，Priority 未列。
- `gpt-5.1`：仅定价页，未逐个核对模型页；生效日期未标明且报告未找到模型发布日期。

## 阿里云百炼（通义千问）

**通用说明**

- 阿里云百炼通义千问 华北2（北京）人民币价，单位元 / 百万 tokens。
- 来源：https://help.aliyun.com/zh/model-studio/model-pricing（查阅 2026-12-07）。
- 页面“单次请求的输入 Token 数”即整单计档，basis = prompt_total。
- “K”页面写明为 1,000。页面未写生效日，按 D30 取 2025-01-01。
- 限时折扣取原价（D74）。页面只给缓存倍率规则、没有逐模型单价，缓存字段不录。
- 思考与非思考输出价不同的模型不录（D74）；批量与缓存折扣不录。
- 上下文超过所列档位上限的请求没有价格，按 tier_unmatched 处理。

**模型条目**

- `qwen3.7-max-preview`：页面注明仅思考模式，只有一个输出价，无模式间价差。
- `qwen-max`：页面表头为“无阶梯计价”。
- `qwen-plus-2025-01-25`：页面仅列输入与单一输出价，无思考模式区分。
- `qwen4-35b-a3b`：开源版模型：页面非思考与思考输出价相同，按同一价录入。

## xAI（Grok）

**通用说明**

- xAI Grok 官方定价（核对日期 2026-12-08）
- 来源：https://docs.grok.com/developers/pricing（由 https://docs.x.ai/developers/pricing 301 重定向）
- 生效日期未标注，from 按现有惯例取 2025-01-01；提示量（含缓存）达到 200000 时整单按高档计。
- Priority 层级按官方规则取标准价 2 倍（适用全部 token 类型）；不录批量价、美国区域端点价与 Grok Build Fast 价。

## 腾讯混元

**通用说明**

- 中国内地（广州地域）人民币价，单位元 / 百万 tokens。
- 来源：https://cloud.tencent.com/document/product/1823/130055（页面更新于 2026-12-18，查阅 2026-12-19）。
- 页面未写生效日，按 D30 取 2025-01-01；页面条件列为“-”，不分档；缓存写入列为“-”，不录。
- 批量推理价不录（D74）。翻译与角色扮演模型不录。

**模型条目**

- `hy4`：2026-12-31 前限时按目录价的 50% 结算，录目录原价（D74）。`hy4-free` 为客户端限免名称，官方页面没有该名称，按 `hy4` 计等价费用（D165）。
- `hy4-preview`：页面单独列价，与 `hy4` 相同。
- `hy4-flash`：`hy4-flash-free` 按本条计等价费用（D165）。
- `hy3`：单一价格。

## 阶跃星辰

- 人民币价，单位元 / 百万 tokens。来源：https://platform.stepfun.com/docs/zh/guides/pricing/details（页面更新于 2026-12-18，查阅 2026-12-19）。
- `step-5`：页面未写生效日，按 D30 取 2025-01-01；无分档与缓存写入价。
- `step-5-preview`：缓存命中价对新老用户不同，未录入。

## 智谱 GLM

**通用说明**

- 智谱 GLM（BigModel）中国内地（北京）人民币价，单位元 / 百万 tokens。
- 来源：https://docs.bigmodel.cn/cn/guide/start/pricing（查阅 2026-12-07）。
- 只录 GLM-4.5 及之后的文本、代码模型；免费型号不录。
- “K”未定义，按 1000 计（D72）。页面未写生效日，按 D30 取 2025-01-01。
- 页面写作 [0, 32K) 半开区间，32K 对应整数上界 31999。
- 页面未说明计档口径，有档位的模型按 prompt_total 录入（口径同 Google 节）。
- 缓存存储费为按小时计费，没有对应的 token 字段，未录入。

**模型条目**

- `glm-4.7`：二维档位：输入 [0, 32K) 且输出 [0, 0.2K) 为第一档；输入 [0, 32K) 且输出 ≥ 0.2K 为第二档；输入 [32K, 200K) 为第三档。
- `glm-4.5-air`：二维档位：输入 [0, 32K) 且输出 [0, 0.2K) 为第一档；输入 [0, 32K) 为第二档；输入 [32K, 128K) 为第三档。
