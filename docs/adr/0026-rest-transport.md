# ADR-0026 统一 REST 适配层（GitLab / GitHub 内置）

状态：已接受（2026-12-11）

## 决策

- `transport` 抽象（`HttpTransport` trait）只做 HTTP：方法、URL、头、body、超时；鉴权头由插件拼。
  默认实现 `ReqwestTransport`（rustls，单例 `reqwest::Client`），测试用 `MockTransport` 注入，不联网。
- 分页统一：响应头 `x-next-page` / `link rel="next"` / body 游标 → `PageCursor`（`opaque` 字符串，
  插件自解释，内核不解析）；cursor 落 `cursors` 表，poll 成功后推进，失败保留。
- 增量：优先 `updated_after`（GitLab）/`since`（GitHub）；配置项 `since` 可由源实例覆盖。
- 限流/失败分类：401/403 → `needs_auth`；404 → `config`；429/5xx → `retryable`（带退避，由调度器重试）。
  响应体错误信息截断进 message，不落凭据。
- 字段不污染核心：canonical item 只保留通用字段；产品字段进 `ext.source`（如 `labels`、`project_id`），
  视图过滤用 `ext`，核心不新增产品列。
- `gitlab.issues` 与 `github.issues` 各为内置插件（共享 HTTP/分页/错误分类代码），支持多实例
  （不同 host/project/repo、不同 token）。

## 后果

- 新增 REST 源复用同一层；换 HTTP 客户端/加重试只改一处。
- 契约 `/v1` 不变：pull 结果仍是 canonical items + cursor。
