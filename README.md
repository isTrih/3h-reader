# OpenLark Bitable Service

使用 Salvo 与 OpenLark 0.20.0 读取飞书多维表格，也可开启单条记录写入。读取支持明文和 AES-256-GCM 加密两种响应。

## 配置

复制 `.env.example` 为 `.env`，至少设置：

```dotenv
authToken=请替换为至少16字符的随机令牌
noencrypt_authToken=请替换为另一个至少16字符的随机令牌
encryptToken=请替换为加密密钥材料
APP_ID=cli_xxx
APP_KEY=xxx
```

OpenLark 通过 Git tag 固定在 `v0.20.0`。依赖启用了用户要求的 `auth`、`docs-full`，以及接收飞书长连接事件所必需的 `websocket` feature。

## 启动

```bash
cargo run --release
```

默认监听 `0.0.0.0:8080`。健康检查为 `GET /health`。

也可以使用 Docker：

```bash
docker build -t openlark-bitable-service .
docker run --rm --env-file .env -p 8080:8080 openlark-bitable-service
```

## 调用

```bash
curl "http://127.0.0.1:8080/bitable/US52wnvfniIRC0kAiyVcaltLnrh?table=tblQH0TVkKNoJ2Ef" \
  -H "Authorization: Bearer $authToken"
```

也兼容 `auth: <authToken>` 请求头。成功响应：

```json
{"data":"base64url..."}
```

`data` 的二进制格式为 `nonce(12 bytes) || ciphertext || GCM tag(16 bytes)`，整体使用无填充 Base64 URL 编码。AES-256 密钥为 `SHA-256(encryptToken UTF-8 bytes)`。解密后的内容是扁平记录数组 JSON：每条记录直接以字段名为键，例如 `{"视频ID":"7675309357916572974","点赞量":28}`；飞书字段值中的 `text`、`type` 包装会被移除。

使用 `noencrypt_authToken` 时，`data` 不加密，直接返回相同的扁平 JSON：

```bash
curl "http://127.0.0.1:8080/bitable/US52wnvfniIRC0kAiyVcaltLnrh?table=tblQH0TVkKNoJ2Ef" \
  -H "Authorization: Bearer $noencrypt_authToken"
```

```json
{"data":[{"视频ID":"7675309357916572974","点赞量":28}]}
```

`authToken` 与 `noencrypt_authToken` 都至少需要 16 个字符且不能相同。未加密 Token 拥有读取原始业务数据的能力，必须按敏感凭据管理。

服务允许任意域名、方法和请求头跨域，但读取接口始终校验认证头。不要在不可信的浏览器前端代码中暴露 `authToken` 或 `encryptToken`。

## 两种写入接口

| 接口 | 飞书链接分享范围 | 服务端配置 |
| --- | --- | --- |
| `POST /bitable/{app_token}?table={table_id}` | 关闭链接分享或仅组织内可读、可编辑 | 请求携带 `writeToken` |
| `POST /public/bitable/{app_token}?table={table_id}` | 允许外部访问且互联网获得链接的人可读或可编辑 | 子表列入 `PUBLIC_WRITE_TABLES`，请求无需令牌 |

两个接口都只新增记录。每次写入前通过飞书[获取云文档权限设置](https://open.feishu.cn/document/server-docs/docs/permission/permission-public/get)查询整份多维表格的链接分享范围，应用需要能调用该接口。分享范围不匹配或匿名目标未列入名单返回 403，查询失败或状态不明返回 502，均不写入。GET 仍需读取令牌。

匿名写入默认关闭。将接收公开投稿的子表逐一加入服务端配置并重启，例如：

```dotenv
PUBLIC_WRITE_TABLES=APP_TOKEN:TABLE_ID,SECOND_APP_TOKEN:SECOND_TABLE_ID
```

任何知道该地址的人均可提交记录，建议使用专用收集表并在网关限流。服务不会更改飞书分享设置。仅配置公开写入时可以留空 `writeToken`。

```bash
curl 'http://127.0.0.1:8080/public/bitable/APP_TOKEN?table=TABLE_ID' \
  -H 'Content-Type: application/json' -d '{"标题":"活动","数量":3}'
```

## 新增记录与字典反查

1. 给飞书应用“氕氘氚助手”开通新增记录的 API 权限，并授予目标多维表格编辑权限。仅读取时可保留阅读权限。
2. 私有表在服务端设置独立的 `writeToken`（至少 16 个字符，不能与两个读取令牌相同）并重启。未设置或留空时关闭私有写入。通过 HTTPS 调用部署的服务。
3. 在飞书中预建列。下例的 `标题`、`<dict>a`、`标签` 为文本列，`数量`、`<dict><统计>点赞` 为数字列。服务不会自动改表结构。
4. 每次 POST 提交一个非空 JSON 对象，成功返回 `{"data":{"record_id":"rec..."}}`。重复提交会新增多条记录。

```bash
url='http://127.0.0.1:8080/bitable/APP_TOKEN?table=TABLE_ID'
curl "$url" -H "Authorization: Bearer $writeToken" \
  -H 'Content-Type: application/json' \
  -d '{"标题":"活动","数量":3,"dict":{"a":"x","统计":{"点赞":12}},"标签":["A","B"]}'
curl "$url" -H "Authorization: Bearer $noencrypt_authToken"
```

写入成功立即清除该表缓存。GET 返回全表，自动按列名还原字典，示例记录如下。

```json
{"标题":"活动","数量":3,"dict":{"a":"x","统计":{"点赞":12}},"标签":"[\"A\",\"B\"]"}
```

顶层字段也接受序列化的字典，如 `{"dict":"{\"a\":\"x\"}"}`。空字典用文本列 `<dict>` 存储 `{}`。数组、布尔值和 null 写成 JSON 文本，读取时保持文本。字段名不能留空或包含尖括号。已有表的 `<dict>a` 列也会参与还原，若同时存在普通字段 `dict` 则保留原列避免覆盖。

## 缓存与飞书事件

- 缓存键为 `(bitable app_token, table_id)`，无 TTL；同一表首次并发读取会通过逐键锁合并为一次飞书 API 请求。
- 每个 bitable 的首次请求会先通过 OpenLark 查询云文档事件订阅状态；未订阅时调用订阅接口，随后在内存订阅管理表中登记该 bitable 及其 table。订阅检查失败只记录告警，不阻断多维表格读取；服务运行期间同一 bitable 不会重复调用订阅接口。
- 服务通过 OpenLark WebSocket 接收 `drive.file.bitable_record_changed_v1`。
- 从收到首个记录变更开始收集受影响的 bitable/table；每次新事件都会重新计算静默窗口。
- 连续 120 秒没有新变更后，批量清除一次相关缓存。若事件载荷无法解析或缺少 bitable token，为避免返回陈旧数据会安全地清空全部缓存。
- WebSocket 断开后按 2、4、8……最长 60 秒退避重连。

还需要在飞书开发者后台为应用开通读取多维表格所需权限，将应用添加为目标多维表格的协作者，并在“事件与回调”中选择长连接订阅 `drive.file.bitable_record_changed_v1`。

## 验证

```bash
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

## 发版

发布 GitHub Release 后，GitHub Actions 会从该 Release tag 指向的 commit 构建 `linux/amd64`、`linux/arm64` 镜像，并使用仓库 Secret `DH_TOKEN` 推送到 Docker Hub 用户 `trihlp`。完整步骤见 [`docs/RELEASING.md`](docs/RELEASING.md)。
