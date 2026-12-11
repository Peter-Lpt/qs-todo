# ADR-0024 升级与迁移：不丢配置、未知字段透传、写前备份

状态：已接受（2026-12-11）

## 决策

1. **双库迁移只做加法**：`qs.db` v7→v8（items 状态/内容指纹列、external_links、reconciliations、
   tasks.source_id/external_id 回填），`local.db` v3/v4→v5（sources.plugin_id + 从 kind 回填）。
   迁移语句幂等、单事务；旧库原地升级，不复制库。
2. **配置文件版本化**：`version` 接受 `qs.config.v1`（读入时升级）与 `qs.config.v2`（当前）；
   写回永远写 v2。v1 的 `kind` 映射到新插件 id（`LEGACY_IDS`），未知顶层键/未知源键读入保留、写回原样。
3. **一次性源迁移**：`upgrade_legacy_sources`（serve 启动时跑，幂等）把旧 kind 改成插件 id；
   旧 locator（python/script/cli/resolve_script）按表改名进机器层（无对应字段的加 `legacy_` 前缀保留）；
   凭据文件合并进机器层后，项目配置里不再出现个人路径。旧脚本产生的数据不兼容：用临时脚本清洗，
   不把兼容分支留在正式代码里。
4. **写前备份**：machine.json 每次写前 copy 为 `machine.json.bak`；项目配置写入为整文件替换（可手工回滚）。
   数据库迁移前不做自动备份（SQLite WAL + 迁移只加列），如需回滚：还原旧二进制 + 旧库备份。
5. **未知字段**：schema/config 校验只校验「声明过的键」，未声明键透传（插件升级/降级不报错）。
6. **升级演练**：`crates/qs-serve/tests/upgrade_real.rs` 用旧 local.db + v1 配置走完整升级，
   断言源、凭据、通用配置、未知字段都在，个人路径不在项目文件里，且二次迁移幂等。

## 后果

- 旧用户升级后源继续可用，配置与凭据不丢；回滚可手工恢复 `.bak`/旧库。
- 字段删除只能「保留不读」，不能真删列；破坏性变更升 `/v2` 并新写 ADR。
