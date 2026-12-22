# 内置价格录入备注

本文件记录内置价格表（`crates/pricing/data/prices.json`）各厂商与模型条目的录入依据与取舍；增删改价格条目时同步更新。计价规则见 [pricing.md](pricing.md)。

随包及插件内嵌单价统一为 USD/百万 token。优先采用官方国际站 USD 价；只有人民币报价时，记录每项原币档位和单价、官方来源与核对日期、汇率来源和日期、明确的报价方向及换算结果，录入时一次性精确换算固定单价。不以展示汇率给运行中的单价重新定价，也不以第三方汇总替代官方快照。下列国内报价为原币依据。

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

## DeepSeek

下表价格单位为 **USD / 百万 token**，每组三数顺序为**缓存读取 / 新增输入 / 输出**。只有日期的首段从当日 UTC 零点起算；两次已公布到小时的调价按下表时刻切换。首段之前显示“早于价格生效日期”，不以现价估算。

| 模型 | 生效起点 | 峰价（或全天价） | 谷价 |
| --- | --- | --- | --- |
| V4 Pro | 2026-04-24 | 0.145 / 1.74 / 3.48 | 全天一价 |
| V4 Pro | `2026-08-17T00:00:00+08:00` | 0.044 / 1.32 / 3.96 | 0.022 / 0.66 / 1.98 |
| V4 Flash | 2026-04-24 | 0.028 / 0.14 / 0.28 | 全天一价 |
| V4 Flash | `2026-08-17T00:00:00+08:00` | 0.014 / 0.44 / 1.32 | 0.007 / 0.22 / 0.66 |
| V4.1 Flash 与旧名 V4 Flash | `2026-09-10T04:00:00Z` | 0.006 / 0.30 / 1.20 | 0.003 / 0.15 / 0.60 |

依据：[V4 预览发布](https://api-docs.deepseek.com/news/news260424)、[8 月调价](https://api-docs.deepseek.com/news/news260813)、[V4.1 Flash 发布](https://api-docs.deepseek.com/news/news260910)和[官方现价](https://api-docs.deepseek.com/quick_start/pricing/)。`deepseek-flash` 的 1017/1214 版本没有可核实的价格变化；旧名 `deepseek-v4-flash` 的早期两段保留。`deepseek-v4.1-flash-eco` 无公开依据，仍未定价。8 月切换即 08-16 16:00 UTC，9 月切换即北京时间 09-10 12:00。请求恰好到达边界即用新组，再按下述时窗选峰价或谷价。9 月价表明确工作日，8 月公告只列时间；本表统一按已声明的工作日窗口算等价费用。发布稿与更新日志对旧 Pro 端点的后续路由说法不同，不据此推导新价。

原厂峰窗为 UTC+8 周一至五 09:00–12:00、14:00–18:00；[国务院办公厅 2026 年](https://www.gov.cn/zhengce/zhengceku/202511/content_7047091.htm)与 [2027 年](https://www.gov.cn/zhengce/zhengceku/202611/content_7085102.htm)通知中的放假日全天按谷价。调休周末按星期字面规则，未知年份不推算放假。CodeBuddy、WorkBuddy 没有另行公布的时段，按原厂；小浣熊两种客户端的 1017/1214 内嵌价从 09-10 04:00 UTC 起同样分峰谷。MiniMax 转售 1214 有相同两档和时窗，只在其自有命名空间采用。OpenRouter 与 Ollama 的专有窗口见 [sources.md](sources.md) 价格来源表，不借用中国假日；腾讯 TokenHub 有两价但无明确时窗，Novita、OpenCode、ZenMux 没有可核实的对应时段条款，均不从其他平台推算。订阅额度倍率不是按 token 的价格。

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
- `gemini-4-argon`：标准介绍价自 2026-09-30 至 11-30 为输入 2.00、输出 10.00、缓存读 0.10（USD/百万 token）；12-01 起为 4.00、20.00、0.20。依据 [Google Cloud 发布公告](https://cloud.google.com/blog/products/ai-machine-learning/gemini-4-argon-available-on-google-cloud) 与 [Vertex AI 定价](https://cloud.google.com/vertex-ai/generative-ai/pricing)。12-01 前没有 Priority 报价依据，不沿用标准价；已弃用，不录 2027 写入组。
- `gemini-3.6-flash`（层级：priority，生效日：2025-01-01）、`gemini-3.6-flash`（层级：priority，生效日：2027-01-01）、`gemini-4-neon`（层级：priority，生效日：2025-01-01）、`gemini-4-hydrogen`（层级：priority，生效日：2025-01-01）：2026-12-19 对照定价页一致。
- `gemini-4-carbon`（层级：standard，生效日：2026-11-10）：优惠价（2026-11-10 至 2026-11-30），只公布输入与输出；来源：https://ai.google.dev/gemini-api/docs/changelog。2026-12-19 的定价页已不含此优惠价，该行未能在当前页面核对。
- `gemini-4-carbon`（层级：standard，生效日：2026-12-01）：2026-12-19 对照定价页一致；生效日来源：https://ai.google.dev/gemini-api/docs/changelog
- `gemini-4-carbon`（层级：priority，生效日：2026-12-01）：2026-12-19 对照定价页一致；生效日来源：https://ai.google.dev/gemini-api/docs/changelog
- `gemini-4-argon` 的 Priority 仍始于 2026-12-01；[Gemini 更新记录](https://ai.google.dev/gemini-api/docs/changelog) 与标准介绍价的证据分开使用。

## 小米 MiMo

- [官方价目](https://mimo.mi.com/docs/en-US/price/pay-as-you-go)，2026-12-22 核对。取 Overseas Pricing → Language Models → Real-time API，不录国内币种、批量、ASR/TTS、搜索。
- 输入 / 输出 / 缓存读（USD/百万）：`mimo-v2.6-pro` 0.435/0.87/0.0036，`mimo-v2.6-flash` 0.14/0.28/0.0028，`mimo-v2.6-pro-ultraspeed` 4.35/8.7/0.036。未列可长期适用的缓存写入价，旧填零不延用；无上下文分档。

## MiniMax

- [官方国际价目](https://platform.minimax.io/docs/pricing/overview.md)，2026-12-22 核对。仅原厂部署、非 US Hosting (by partners)、非第三方模型。
- `MiniMax-M4`：输入 0.80、输出 3.10、缓存读 0.05；`MiniMax-M3.1-Flash`：0.15/0.60/0.015。单位 USD/百万。
- `MiniMax-M3` 位于历史模型区块，采用明确列出的永久折后价。标准档以 512,000 输入为含边界上限，短/长分别为 0.30/1.20/0.06 与 0.60/2.40/0.12，优先档分别为 0.45/1.80/0.09 与 0.90/3.60/0.18（输入/输出/缓存读）。只用文档所列价格，不对其它模型推导倍率。

## Moonshot（Kimi）

- [官方国际价目](https://platform.kimi.ai/docs/pricing/chat)，2026-12-22 核对。内嵌表按 MTok=1,000,000；无输入长度档位，不录批量。
- 源列顺序为输入、输出、缓存读、5 分钟写入、1 小时写入。`kimi-k3.1-pro` 为 2/10/0.20/2/4；`kimi-k3.1-pro-highspeed` 为 4/20/0.20/4/8；`kimi-k3` 为 3/15/0.30/3/6。Highspeed 为单独模型，不替代普通模型。
- `kimi-k2.7-code` 为 0.95/4/0.19；`kimi-k2.7-code-highspeed` 为 1.90/8/0.38；`kimi-k2.6` 为 0.95/4/0.16；这三行未列缓存写入。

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

- [官方国际价目](https://www.alibabacloud.com/help/en/model-studio/model-pricing.md)，2026-12-22 核对。取 Singapore 下的 International（不是 Global、美国、东京或内地），限 Qwen 自营模型。单次请求输入 token 计整单档；忽略批量和限时折扣、缓存倍率（未逐模型列单价）。思考与非思考输出价相同才作为统一价录入。
- `qwen4-max` 1.50/4.50，`qwen3.8-max` 2/6，`qwen3-coder-flash` 的 32k/128k/256k/1M 档依次为 0.30/1.50、0.50/2.50、0.80/4、1.60/9.60（USD/百万，输入/输出）。
- 国际已列但与内地档位不同的条目保留旧档作为人民币等值的历史，国际价整组按观察日期生效。未找到相应国际定价的两个早期 `qwen-plus` 快照仅换算，见本页末尾。

## xAI（Grok）

**通用说明**

- xAI Grok 官方定价（核对日期 2026-12-08）
- 来源：https://docs.grok.com/developers/pricing（由 https://docs.x.ai/developers/pricing 301 重定向）
- 生效日期未标注，from 按现有惯例取 2025-01-01；提示量（含缓存）达到 200000 时整单按高档计。
- Priority 层级按官方规则取标准价 2 倍（适用全部 token 类型）；不录批量价、美国区域端点价与 Grok Build Fast 价。

## 腾讯混元

- [腾讯云国际官方价目](https://www.tencentcloud.com/document/product/1300/78937)，2026-12-22 核对。取混元自营 Hy 模型，非同表其他厂商或批量模型；未列缓存写入，原表无上下文分档。
- `hy4` 和单列的 `hy4-preview` 目录价均为 0.834/2.501/0.042；`hy4-flash` 0.07/0.281/0.003；`hy3` 0.132/0.528/0.033（USD/百万，输入/输出/缓存读）。
- 仅 Hy4 公告至北京时间 2026-12-31 23:59:59 五折，到期恢复；沿用 D74 记录目录原价，不将该限期费率当永久或套用给别的型号。客户端名称 `hy4-free`、`hy4-flash-free` 仍按 D165 对应目录价记录等价费用，不表示实际扣款。

## 阶跃星辰

- [官方国际价目](https://platform.stepfun.ai/docs/en/guides/pricing/details)，2026-12-22 核对。官方 `step-5` 为 1/2.70/0.10，`step-3.7-flash` 0.20/1.15/0.04，`step-3.5-flash` 0.10/0.30/0.02（USD/百万，输入/输出/缓存读）。
- `step-5` 与其预览款 cache miss 单价含写入，不按一个未列出的独立写入费重复记账；音频的分钟/字符计费非文本 token 价。

## 智谱 GLM

- [官方国际文本价目](https://docs.z.ai/guides/overview/pricing.md)，2026-12-22 核对。采用 USD/百万的标准价；Cached Input Storage 为存储费而非按 token 的写入单价。不要把限时免费存储录为写入字段 0。
- `glm-5.4` 1.40/4.40/0.26、`glm-5.3-flash` 0.15/0.50/0.03、`glm-5.3-flashx` 0.37/1.25/0.075（输入/输出/缓存读）。国际站未列 `glm-5-turbo` 的对应模型价格。
- 中国站旧分档仍保留：`glm-5.1`、`glm-5` 的 32K 为半开上限，存 31999；`glm-4.7`、`glm-4.5-air` 还按输出 199/200 的边界分档。确认国际价为单档的整个组从 UTC 观察日新生效，不将国际价填入旧国内档。

## 商汤 SenseNova

- [官方英文发布页](https://www.sensetime.com/en/news/sensenova-6-9-flash-20261216-1725)直接公布 SenseNova 6.9 Flash 每百万输入 0.15 USD、输出 0.60 USD、缓存读 0.015 USD，2026-12-22 核对。替代 Box-Agent 与 Raccoon Work 两份补充价格中的国内公开价 1/4/0.1 CNY；保留该补充价对插件及客户端模型别名的限定，未标优先。
- [国内开发者价目](https://www.sensecore.cn/help/docs/model-as-a-service/nova/pricing)另列 SenseNova V6.5 Pro 3/9、V6.5 Turbo 1.5/4.5 CNY/百万（输入/输出）；这不是 6.9 Flash 的价目，不能交叉套用，且未列缓存费用。

## 保留人民币档位的 USD 冻结换算

- 核对日为北京时间 2026-12-22。采用当时可获得的最新已发布参考汇率：[Frankfurter / ECB 所载 2026-12-21](https://api.frankfurter.dev/v1/2026-12-21?base=USD&symbols=CNY)，**1 USD = 6.7042 CNY**。金额除以 6.7042，四舍六入五成双到小数点后六位（价表的微美元精度）（USD/百万 token），一次性写入，不参与运行时重换汇。
- 原价来源：[阿里云中国站](https://help.aliyun.com/zh/model-studio/model-pricing)、[智谱 BigModel 中国站](https://docs.bigmodel.cn/cn/guide/start/pricing)。无同档国际报价则冻结历史档。若国际站有同名模型但给的是不同范围的完整报价，新增 UTC 2026-12-21 组，旧范围与旧价格语义不变。两个早期 Qwen 快照及 `glm-5-turbo` 无可验证的对应完整 USD 价组，以冻结档延用。
- 下表档位以旧条目顺序列出；输入 / 输出 / 缓存读，“—”是未公布，不是 0。

| 模型 | 旧档位（输入上限；注明输出上限） | 原 CNY | 冻结 USD |
| --- | --- | --- | --- |
| `qwen3.5-plus` | 128K、256K、1M | 0.8/4.8；2/12；4/24 | 0.119328/0.715969；0.298320/1.789923；0.596641/3.579845 |
| `qwen-plus-2025-01-12`、`qwen-plus-2024-12-20` | 单档 | 0.8/2 | 0.119328/0.298320 |
| `qwen3.5-flash` | 128K、256K、1M | 0.2/2；0.8/8；1.2/12 | 0.029832/0.298320；0.119328/1.193282；0.178992/1.789923 |
| `qwen-flash` | 128K、256K、1M | 0.15/1.5；0.6/6；1.2/12 | 0.022374/0.223740；0.089496/0.894961；0.178992/1.789923 |
| `qwen3.6-35b-a3b` | 256K | 1.8/10.8 | 0.268488/1.610930 |
| `qwen3.6-27b` | 256K | 3/18 | 0.447481/2.684884 |
| `qwen3.5-397b-a17b` | 128K、256K | 1.2/7.2；3/18 | 0.178992/1.073954；0.447481/2.684884 |
| `qwen3.5-122b-a10b` | 128K、256K | 0.8/6.4；2/16 | 0.119328/0.954625；0.298320/2.386564 |
| `qwen3.5-27b` | 128K、256K | 0.6/4.8；1.8/14.4 | 0.089496/0.715969；0.268488/2.147907 |
| `qwen3.5-35b-a3b` | 128K、256K | 0.4/3.2；1.6/12.8 | 0.059664/0.477313；0.238656/1.909251 |
| `glm-5.1` | 31,999、无上限 | 6/24/1.3；8/28/2 | 0.894961/3.579845/0.193908；1.193282/4.176486/0.298320 |
| `glm-5-turbo` | 31,999、无上限 | 5/22/1.2；7/26/1.8 | 0.745801/3.281525/0.178992；1.044122/3.878166/0.268488 |
| `glm-5` | 31,999、无上限 | 4/18/1；6/22/1.5 | 0.596641/2.684884/0.149160；0.894961/3.281525/0.223740 |
| `glm-4.7` | 31,999/输出 199；31,999；199,999 | 2/8/0.4；3/14/0.6；4/16/0.8 | 0.298320/1.193282/0.059664；0.447481/2.088243/0.089496；0.596641/2.386564/0.119328 |
| `glm-4.5-air` | 31,999/输出 199；31,999；127,999 | 0.8/2/0.16；0.8/6/0.16；1.2/8/0.24 | 0.119328/0.298320/0.023866；0.119328/0.894961/0.023866；0.178992/1.193282/0.035798 |

## Qoder CN 内部标识（插件内嵌）

价格写在 `plugins/qoder-cn/plugin.toml` 的 `prices_json`，只作用于该插件；标识与模型的对应依据见 [sources.md](sources.md) §2.11。单价均为原厂国际 USD 标准价，2026-12-23 核对，不是 Qoder Credits。

- `dfmodel`：同 `deepseek-v4.1-flash-1214`，自 2026-09-10T04:00:00Z 起，峰谷时段同 DeepSeek。
- `mmodel_latest`：同 `MiniMax-M4`，单价取自 [按量计费页](https://platform.minimax.io/docs/guides/pricing-paygo)；自北京时间 2026-12-05 零点起，该时刻为本机首次确认换指的日期，不是模型发布日。
- `qmodel_latest`：输入与输出同 `qwen4-max`；缓存读 0.075 取自[阿里云国际站公告](https://www.alibabacloud.com/blog/603783)，公告未写明地域；显式缓存写入价官方只给约数，不录，含缓存写入 token 的请求标为缺少单价。
- `qfmodel`：输入与输出同 `qwen3.8-flash`；缓存读 0.016、5 分钟缓存写入 0.2 取自[模型页](https://www.alibabacloud.com/help/en/model-studio/qwen3-8-flash)新加坡 International 表。
