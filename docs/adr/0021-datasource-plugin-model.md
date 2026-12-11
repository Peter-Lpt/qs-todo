# ADR-0021 数据源插件模型：kind = 插件，内置与第三方同一契约

状态：已接受（2026-12-11）

## 背景

旧模型把「源」写成 `gitlab / zentao / zentao_bugs / pif / wps` 五个 kind，每个 kind 一个 adapter，
其中三个 kind 的语义其实是「某个产品 + 个人脚本」（`zentao_bugs` 直指 `~/.agents/.../my_bugs.py`）。
结果：换机器断、升级 skill 断、核心代码里出现产品名、同一 kind 不能多实例。

## 决策

1. **数据源类型 = 插件**，id 命名空间化 `<产品>.<视图>`（`gitlab.issues` / `zentao.mybugs`）。
   内置插件与第三方插件用同一份 manifest 契约、同一套校验、同一条 poll/test 调用链。
2. 插件 manifest（`plugin.json`，协议 `api_version=1`）字段：
   `id/name/version/description/capabilities/requires{qs,locator}/config_schema/transport/status_map/poll/limits/ext`。
   - `transport` 二选一：`builtin{adapter}`（编译进本体）或 `command{program,args,env_allow,timeout_ms}`；
   - `program` 是**机器层 locator 键名**，不是路径；内核把 locators 合并进 effective config 后交给插件；
   - `status_map` 是数据（精确字符串映射到 `open|closed|cancelled|other`），不写死在代码里；
   - 未知字段进 `ext`/忽略，向前兼容。
3. **核心不出现具体产品名**：`qs-store` 不认识插件；`qs-serve` 只经 `Catalog` 取插件；
   `qs-integrations` 内置 adapter 是「插件实现」，路由永远按插件 id，旧 kind 只做输入归一（`LEGACY_IDS`）。
4. **多实例**：源实例 id 由用户命名（`gitlab:team-a`、`gitlab:team-b`），同一 kind 可无限实例；
   `sources.kind` 列保留并写插件 id，旧客户端读到的 `kind` 仍是新 id。
5. 内置可执行边界：
   - 能内置（Rust/HTTP）：`gitlab.issues`、`github.issues`、`zentao.tasks`；
   - 只能「随应用发布的桥接插件」（本机登录态/浏览器/桌面应用）：`aws.pif`、`wps.sheet`、`zentao.mybugs`；
     它们作为 command 插件**随版本发布**在 `integrations/<id>/`，升级跟着应用走；
   - 必须留给用户自定义：私有系统、脚本/CLI 类源，放 `<data_dir>/plugins/<id>/`。
6. 复用旧 `Adapter` trait（`manifest/test_connection/poll`），`Plugin` 是 manifest + 实现；
   `builtin_catalog()` 由 adapter 列表构建，旧 API（`adapter_for` / `BUILTIN_IDS`）保留为兼容门面。

## 后果

- 新增一个 kind = 放一个目录（或编译一个 Adapter），不改核心路由/存储/契约。
- 内置插件与用户插件行为一致；「插件坏了」只影响对应源（加载错误记录、不阻断启动）。
- `/v1/integrations` 继续返回模板列表；`kind` 字段兼容旧客户端，同时新增 `plugin_id`。
