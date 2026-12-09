# ADR-0001 行契约：ID / 时间 / rev / 软删 / 字段级 changes（I1）

- 状态：已接受（契约冻结后只做加法）
- 日期：2026-12-08
- 对应：I1

## 决策

所有领域表（`tasks/items/sources/groups/dimensions/triage/dispatches/executions/summaries` 等）共享同一套行契约：

```sql
id          TEXT PRIMARY KEY NOT NULL,   -- UUIDv7，小写带连字符
rev         INTEGER NOT NULL DEFAULT 1,  -- 行版本，每个提交批次 +1
created_at  TEXT NOT NULL,               -- RFC3339 UTC，毫秒精度，如 2026-12-08T01:02:03.456Z
updated_at  TEXT NOT NULL,
deleted_at  TEXT NULL,                   -- 软删时间；NULL = 存活
ext         TEXT NOT NULL DEFAULT '{}'   -- 扩展位（ADR-0008）
```

变更日志（`changes`）与批次（`mutations`）：

```sql
changes:
  seq        INTEGER PRIMARY KEY AUTOINCREMENT,  -- 全局单调，读快照/SSE 续传的唯一游标
  mutation_id TEXT NOT NULL,
  entity      TEXT NOT NULL,       -- task|item|group|dimension|execution|source|...
  entity_id   TEXT NOT NULL,
  op          TEXT NOT NULL,       -- 产生它的 Op 名，如 task.complete
  fields      TEXT NOT NULL,       -- JSON: {"field":{"was":…,"now":…}}；create 时 was=null，delete 时 now=null
  hlc         TEXT NOT NULL,       -- 混合逻辑时钟 physical_ms-logical-device，跨设备全序用
  device_id   TEXT NOT NULL,
  at          TEXT NOT NULL

mutations:
  id          TEXT PRIMARY KEY,    -- 客户端 UUIDv7 = 幂等键
  kind        TEXT NOT NULL,       -- user|ingest|undo|system
  undo_of     TEXT NULL,           -- kind=undo 时指向被撤销批次
  request     TEXT NOT NULL,       -- 规范化请求体（幂等比对用）
  result      TEXT NOT NULL,       -- 首次响应副本（幂等重放时原样返回，ADR-0010）
  undone_by   TEXT NULL,           -- 被哪个 undo 批次撤销（每批次唯一，ADR-0010）
  created_at, applied_at, undone_at TEXT
```

固定规则：

1. **主键**：UUIDv7（时间有序），由写入口生成或客户端传入；同一 id 全局唯一。
2. **rev**：一个批次**触及某行一次**则 `rev += 1`；同一批次内同一实体只允许出现一次（见 ADR-0010 的批次约束）。撤销/恢复也是普通写入，`rev` 只增不减。
3. **软删**：删除 = `deleted_at = now`；任何视图默认 `deleted_at IS NULL`。不提供硬删（备份/审计/同步都依赖墓碑）。
4. **changes**：一条 change = 一个（批次, 实体, op）的字段级 diff；`fields` 只记录真正变化的字段（was≠now）。changes 只追加，不更新。
5. **时间**：库内一律 UTC RFC3339 毫秒；展示层转 `Asia/Shanghai`。`updated_at >= created_at`。
6. **hlc**：`<physical_ms>-<logical>-<device_id>`，单调不回退；v1 不做同步，但字段从第一天写入，避免以后全表迁移。

## 理由

- 数据形状定错要全表迁移 + 重写全部写路径，代价 5–10 倍；`rev`/软删/`changes` 同时服务撤销、幂等、增量订阅、将来的同步，一个字段三处用。
- 字段级 diff 让撤销不必重放业务逻辑；`seq` 全局单调让「读快照 + SSE 续传」用同一个游标。
- UUIDv7 让本地生成不依赖中心、且按时间有序（索引友好）。

## 不变量（测试可断言）

- I1-1 任意行 `rev >= 1`；同一行两次读取 `rev` 不下降。
- I1-2 每次提交批次产生的 changes 条数 == 该批次实际变更的（实体, op）数；每条 change 的 `fields` 非空。
- I1-3 不存在硬删：删除后行仍可按 id 查到且 `deleted_at` 非空；默认视图不返回它。
- I1-4 `changes.seq` 严格递增无空洞（AUTOINCREMENT），且每条 change 的 `mutation_id` 存在于 `mutations`。
- I1-5 `created_at` 写入后不再变化；`updated_at` 等于该行最近一次 committed 批次的 `applied_at`（容差 1s）。

## 影响与代价

- 写路径必须集中在 mutation 层（ADR-0002）；业务代码禁止直接 `UPDATE`/`DELETE`。
- 行数膨胀：软删行与 changes 永久保留（changes 保留 180 天后可归档，见 ADR-0005 存储策略）。
- 每行多 5 列、每次写入多 1 条 changes，单机量级可忽略。

## 备选（否决）

- 自增整数主键：跨设备冲突、导入导出难 —— 否决。
- 硬删除 + 只靠备份：撤销/增量订阅无法实现 —— 否决。
- 只存整行 before/after 快照：撤销要整行覆盖、日志大、字段级冲突无法表达 —— 否决。