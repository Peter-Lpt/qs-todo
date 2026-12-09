# ADR-0008 扩展位 `ext` 与响应版本字段（I8）

- 状态：已接受
- 日期：2026-12-08
- 对应：I8

## 决策

1. **所有领域表**带 `ext TEXT NOT NULL DEFAULT '{}'`，内容是 JSON object；**所有设备表**也带（值为 `{}` 如有需要）。建表即带，不后补。
2. **所有对外对象**（task/item/execution/…）在 JSON 里包含 `ext`（可为 `{}`）；写入时原样保存；更新时未提交的键保留，提交的键合并（浅合并，`null` 删除该键）。
3. **`ext` 对内核不透明**：`qs-core`/`qs-store` 的业务代码不得读取 `ext` 内部键做逻辑（CI 白名单：只有序列化/合并工具可碰）。需要查询/排序/约束的字段必须先升为正式列（migration + ADR 加法）。
4. **响应版本字段**：每个响应包带 `version` 常量：
   - 视图：`qs.view.v1`
   - 事件：`qs.event.v1`
   - 事件列表（`GET /v1/events` 非 SSE）：`qs.events.v1`（`{version,head,events}`）
   - 批次：`qs.batch.v1`
   - canonical item：`qs.item.v1`（`version` 字段在 item 内）
   - 命令注册表：`qs.commands.v1`（`{version,commands:[…]}`）
   - 能力清单：`qs.capabilities.v1`
   - 订阅：`qs.subscriptions.v1`
   - 测连结果：`qs.source_test.v1`
   - 错误：`{"version":"qs.error.v1","error":{"code","message","details"}}`
   版本只随 ADR-0007 的破坏性变更改名。
5. **迁移规则**：从 `ext` 提升字段 = 新增正式列（带默认值）+ 数据回填 + 保留 ext 键（只读兼容）；提升不删除 ext 里的旧键。

## 理由

- 以后加字段（来源特有字段、UI 备注、第三方元数据）不迁移、不升版本；避免「每加一个小字段就全链路改契约」。
- 让「加东西 = 加法」在数据层也成立，与 I7 的 API 加法规则对齐。
- 反过来说，`ext` 不是绕过契约的后门：可查询字段仍走正式列，避免索引/约束缺失。

## 不变量（测试可断言）

- I8-1 任意对象写 → 读 → 再写不丢 `ext` 未知键（roundtrip 测试）。
- I8-2 `ext` 非法 JSON / 非 object → 400 `invalid_ext`。
- I8-3 建表 SQL 全部含 `ext` 列（CI 扫 migration）。
- I8-4 每个响应包都有 `version` 且为预期常量（契约测试断言）。
- I8-5 业务查询不出现 `json_extract(ext…)`（CI grep 白名单）。

## 影响与代价

- 模型与转换层每个实体多一个字段；浅合并语义要写清（`null` 删除）。
- `ext` 里放错东西（该建列却塞 ext）会成为技术债，靠评审与 I8-5 兜底。

## 备选（否决）

- 不加 ext、每次加字段走 migration：加法成本高、易破坏客户端 —— 否决。
- ext 里随便放可查询字段：索引/约束/排序都做不了 —— 否决。