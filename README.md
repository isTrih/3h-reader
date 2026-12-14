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

| 接口 | 适用范围 | 服务端配置 |
| --- | --- | --- |
| `POST /bitable/{app_token}?table={table_id}` | 应用可写的全部表 | 请求携带 `writeToken` |
| `POST /public/bitable/{app_token}?table={table_id}` | 白名单内多维表格的全部子表 | 配置 `PUBLIC_WRITE_APP_TOKENS`，请求无需令牌 |

两个接口都只新增记录，不查询飞书链接分享状态。匿名接口按 `app_token` 区分大小写精确匹配，未命中返回 403。`table` 仍必填，用于指定写入的子表。GET 仍需读取令牌。

匿名写入默认关闭。从 v0.2.0 升级时，旧配置 `PUBLIC_WRITE_TABLES` 不再生效。确认整份多维表格都允许匿名新增后，填写逗号分隔的 `app_token` 并重启。

```dotenv
PUBLIC_WRITE_APP_TOKENS=APP_TOKEN,SECOND_APP_TOKEN
```

即使关闭飞书对外分享，名单内的多维表格仍允许任何知道地址的人向应用可写的子表新增记录。要撤销匿名写入，请从名单移除该标识并重启。建议使用专用收集表并在网关限流。

```bash
curl 'http://127.0.0.1:8080/public/bitable/APP_TOKEN?table=TABLE_ID' \
  -H 'Content-Type: application/json' -d '{"标题":"活动","数量":3}'
```

## 新增记录与字典反查

1. 给飞书应用“氕氘氚助手”开通新增记录的 API 权限，并授予目标多维表格编辑权限。仅读取时可保留阅读权限。
2. 认证写入需在服务端设置独立的 `writeToken`（至少 16 个字符，不能与两个读取令牌相同）并重启。未设置或留空时关闭认证写入。通过 HTTPS 调用部署的服务。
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
- 首次读取或查询确认状态时，通过多维表格详情解析真实 `app_token`，再查询云文档事件订阅状态，未订阅时自动订阅。Wiki 链接和原表共享订阅，收到变更时同步清理对应缓存。请求地址和白名单仍使用原始标识。
- 只有成功后才登记订阅。解析、查询或订阅失败会记录具体原因，60 秒后由后续请求重试。期间普通读取直连飞书，确认状态仍使用 30 秒短缓存。请授予应用文档管理权限及订阅云文档事件权限。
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

## 通用查询与确认

浏览器免凭据调用 POST /public/bitable/{app_token}/status?table={table_id}。请求示例为 `{"action":"query_daily","期次":"67","项目":"ROK","UID":"00123"}`。项目和展示时机由前端决定，UID 使用字符串。按多维表格、子表、项目、期次和 UID 匹配，重复匹配拒绝写入。

- query_daily、query_data、query_bonus 各自只把「日常查询」「数据已查询」「奖金已查询」的对应数字列加一。空值按零计算。仅手动查询成功时发送，不能自动重试。
- status 仅读取已有状态。confirm_data 和 confirm_bonus 要求相应查询次数大于零，仅将「数据确认」或「奖金确认」改为“是”，重复确认不改动。响应 data 含 daily_queries、data_queries、bonus_queries、data_confirmed、bonus_confirmed 和 modified。
- 首次使用旧表前，将「已查询」改为数字列「奖金已查询」（原“是”按 1 迁移），「已确认」改名为「奖金确认」。项目、两列确认支持文本或单选。除三列查询计数以外，缺列时默认建为文本。其他字段不参与校验。通用匿名新增不能写入这些状态。

两个专用接口都需要飞书应用具有列出字段、缺列时新增字段及对应记录操作权限。请为确认表开通事件订阅权限。白名单内的任意子表都可能被请求补建这些固定列，建议使用独立的业务 Base。已有同名列类型不兼容时返回 HTTP 400 和列名，不自动转换或删除数据。建列中途失败时已建列保留，后续请求仅补剩余列。

此接口不验证操作人身份。知道 UID 和期次的人可以发起确认。建议在入口限流。服务收到表格变更事件后立即使状态缓存失效，另有 30 秒缓存期限。并发写入由单实例内的表锁串行处理。

## 浏览器直连查询日志

日志接口自动补建「时间」（日期时间）、「期次」「IP地址」「查询KEY」「项目」（文本）。兼容已有数字型「时间」和单选型「项目」。通用新增接口仍需预先建列。

`POST /public/bitable/{app_token}/query-log?table={table_id}` 和确认接口相互独立。Base 必须已列入 `PUBLIC_WRITE_APP_TOKENS`。请求示例为 `{"期次":"68","项目":"ROK","查询KEY":"00123"}`。调用方只传这三个字符串，期次对应活动 ID（act），其他字段会被拒绝。服务端生成毫秒时间戳并读取来源 IP，仅写入「时间」「期次」「IP地址」「查询KEY」「项目」五列。不会查询或写入「IP归属地」，已有列留空。成功后返回 HTTP 204。旧的通用匿名写入路径不再允许同时提交查询 KEY 和 IP 字段。请配套更新前端。

同一 Base 和子表内，期次、项目、查询 KEY、来源 IP 全部相同的日志在首次写入后 24 小时内只记一次。重复请求仍返回 204，不更新原时间。缓存未命中或重启后，按四列筛选，按时间降序读取最新一行，不全表扫描。飞书应用需要读取和新增日志记录的权限。旧的无期次行不会参与去重。单实例依靠子表锁串行查重和新增，多实例同时首次写入仍可能竞争。

直接对外监听时使用 TCP 对端地址。若有反向代理，`TRUSTED_PROXY_IPS` 填写服务实际看到的直连代理 IP，多地址用逗号分隔。默认不信任任何转发头。配置受信代理后，必须由该代理覆盖 X-Real-IP 请求头，禁止透传访客自带值。X-Real-IP 缺失、多值或格式错误会停止写入。只允许受控代理访问后端监听端口。

以下 Nginx 示例适用于直接接收公网流量的代理。请以服务实际看到的代理地址为准。

```nginx
location /public/bitable/ {
    proxy_set_header X-Real-IP $remote_addr;
    proxy_pass http://127.0.0.1:8080;
}
```

若前面还有负载均衡器，先按 [Nginx realip 文档](https://nginx.org/en/docs/http/ngx_http_realip_module.html) 只信任受控的上游地址。限制日志表访问范围、设置保留期，并在入口按来源限速。监控此路径的 204 数量、4xx/5xx 比例，无需将查询 KEY 写入服务器访问日志。查询标识由浏览器提供，可能被篡改或漏报，共用公网出口不能证明账号属于同一人。
