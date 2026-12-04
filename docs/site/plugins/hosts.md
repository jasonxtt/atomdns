# hosts

为指定域名返回自定义地址，类似系统的 hosts 文件。

**类型**：执行器

## 示例

```yaml
- tag: my_hosts
  type: hosts
  args:
    entries:
      - "nas.home 192.0.2.10"
      - "domain:lan.example 192.0.2.20 2001:db8::20"
    files:
      - "rule/hosts.txt"

- tag: main
  type: sequence
  args:
    - exec: $my_hosts
    - matches: has_resp
      exec: accept
    - exec: $forward_remote
```

## 参数

| 参数 | 类型 | 说明 |
| --- | --- | --- |
| `entries` | 列表 | 直接写在配置里的规则 |
| `files` | 列表 | 规则文件，一行一条，`#` 开头为注释；文件不存在会报错 |

## 规则写法

```text
域名 地址1 [地址2 ...]
```

- 域名默认整域名匹配（`full:`），也可以写 `domain:`、`keyword:`、`regexp:` 前缀。
- 可以同时写 IPv4 与 IPv6 地址。

## 应答

- 只应答 A / AAAA 查询，TTL 为 10 秒。
- 域名命中但没有对应类型的地址（例如只配置了 IPv4，查询的是 AAAA）时，返回不含地址的空应答（NOERROR 加一条 SOA）。
- hosts 不会结束序列，需要时在后面加 `has_resp` 判断并 `accept`。

## 在 WebUI 里编辑

只读取一个独立 `.txt` 文件的 hosts 会在「规则设置 › 本地解析」页面出现编辑器，保存后立即生效，不用重启：

```yaml
- tag: my_hosts
  type: hosts
  args:
    files:
      - "rule/hosts.txt"
```

能编辑的条件：

- 没有写 `entries`（inline 规则无法写回文件）；
- `files` 里正好一个 `.txt` 文件，且不超过 4 MiB；
- 这个文件没有被配置里其他插件读取。

不满足条件时页面会说明原因，规则仍然按配置生效，只是不能在线改。保存时整份文件被替换，注释行会保留；有任何一行写错，保存会被拒绝并指出行号，文件和运行中的规则都不变。同一个域名重复出现时，后面的地址覆盖前面的。

已经缓存过的域名不会立刻换答案：A / AAAA 应答按 10 秒 TTL 过期，空应答（没有该类型地址）按 300 秒过期。
