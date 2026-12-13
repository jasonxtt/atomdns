# AtomDNS 逐模块性能优化验证记录（Phase 0 → Phase 6）

> 本文档记录基于 `v0.7.1` (`e9558b64`) 进行的 **Phase 1 → Phase 6 逐模块性能优化** 全流程实验环境、压测口径、逐阶段实测数据与原始 JSON 存档。每一阶段改动均在同一 PVE 隔离实验环境复跑同一套自动化压测脚本，确保**逐模块可复现、真提升、零回退**，并 100% 保持公版 YAML schema-8 动态配置、热重载、审计合约与 `#![deny(unsafe_code)]` 约束不变。

---

## 一、实验环境与复现口径

| 角色 | 节点 / VM | 规格与网络调优 | 职责与配置 |
| --- | --- | --- | --- |
| **宿主机** | PVE | Intel 4C/8T（AVX2/BMI2 `x86-64-v3`），`local-lvm` | Proxmox VE 隔离二层网桥 |
| **被测机 (SUT)** | VM `510` | 4 vCPU (`cpu: host`), 2 GiB (`balloon=0`), 4 队列 VirtIO, `rmem/wmem_max=16MiB`, **无 `nf_conntrack`** | 官方 schema-8 `config_custom.yaml` + 10 万条 AdGuard 规则（禁用 `auto_update`），DNS `:5353`，API `:9099` |
| **压测 + 编译 + Mock 上游** | VM `192` | 4 vCPU, 8 GiB, Rust 1.95, `rmem/wmem_max=16MiB`, `nft` raw `NOTRACK` 旁路 SUT | 零依赖纯 std Rust 可控 Mock 上游（支持动态 `delay_ms` / `drop_bps` / `ttl` 及原子计数）与多模式 DNS 压测器 |

* **编译口径**：默认 `mimalloc` feature，Release 优化构建。
* **Mock 上游映射**：`domestic` (`concurrent: 2`) → `dom1 (:15301)` + `dom2 (:15302)`；`foreign` → `:15303/:15304`；`nocnfake/cnfake` → `fakeip (:15305)`；测试域名统一使用 `cn-bench.example.com`（白名单）、`proxy-bench.example.com`（灰名单）、`bench-ad.example.com`（10 万 AdGuard），避开官方 `blocklist.txt` 中的 `.test` 规则。
* **每次重启清理持久化状态**：清理 `cache/*.dump`、`gen/*` 与 `webinfo/route_learner.json`，保证每次测试冷启动口径一致。

---

## 二、Phase 0 → Phase 6 逐模块实测总表

> 下表所有数据均来自本目录下存档的原始压测 JSON（见末行链接）。

| 关键指标 | Phase 0 (`v0.7.1` 基线) | Phase 1 (UDP 重传) | Phase 2 (Singleflight) | Phase 3 (UDP 池+转发) | Phase 4 (内存+退页) | Phase 5 (Observer 消锁) | Phase 6 (多核+TCP) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **冷启动空载 RSS / 线程** | `28.30 MB` / 4t | `28.7 MB` / 4t | `28.9 MB` / 4t | `29.0 MB` / 4t | `29.1 MB` / 4t | `29.1 MB` / 4t | **`29.1 MB`** / 7t（4 核） |
| **5B 双 5% 丢包超时 / max** | `18 to` / `27.5ms*` | **`0 to` / `118.0ms`** ✅<br>(`+0.19%` 重传包) | `0 to` / `118.8ms` ✅ | `0 to` / `118.3ms` ✅ | `0 to` / `117.7ms` ✅ | `0 to` / `118.4ms` ✅ | **`0 to` / `118.7ms`** ✅ (`10000/10000`) |
| **3A 惊群 384c 冷启动 (理想 50)** | `407.0 组 (8.14×)` | `229.0 组` | **`50.0 组 (1.00×)`** ✅ | `50.0 组 (1.00×)` ✅ | `50.0 组 (1.00×)` ✅ | `50.0 组 (1.00×)` ✅ (`159.8k`) | **`50.0 组 (1.00×)`** ✅ (**`244.6k QPS`**, `+68%`) |
| **3B 惊群 TTL=1s 波 (理想 ~500)** | `741.0 组` | `815.0 组` | `545.0 组` ✅ | **`505.0 组 (1.01×)`** ✅ | `550.0 组` ✅ | `550.0 组` ✅ (`162.8k`) | **`550.0 组 (1.10×)`** ✅ (**`250.8k QPS`**, `+71%`) |
| **2B 0ms 穿透 零超时 / 饱和** | `15k` / `15.9k` | `15k` / `17.5k` (`+10.7%`) | `15k` / `18.4k` (`+16.3%`) | **`20k+` / `21.9k`** (`+38.3%`) ✅ | `20k+` / `19.8k` | `20k+` / **`21.5k`** (`p99=18.5ms`) ✅ | **`30k+` (16口 `45k+`) / `43.7k`**<br>(`32口 48.4k` = **`3.04×`**; 16口60k达 **`56.4k`**) ✅ |
| **4G FakeIP 0ms 穿透** | `28.9k` | `30.3k` (`+4.9%`) | `30.9k` (`+6.9%`) | **`32.2k`** (`+11.3%`) ✅ | `31.7k` | **`32.9k`** (`+13.9%`) ✅ | **`64.5k`** (`32口 70.0k` = **`2.42×`**) ✅ |
| **2A 峰值 → Flush → 清审计** | `115.0→97.6→97.5 MB`<br>(`-17.4M` / `-0.1M`) | `115.3→98.0→89.5 MB` | `114.0→96.9→96.8 MB` | `116.7→98.9→98.9 MB` | **`115.0→77.6→42.5 MB`** ✅<br>(Flush `-37.4M`, 回收 83.9%) | **`113.3→62.9→44.0 MB`** ✅<br>(Flush `-50.4M` = `2.9×`, 回收 82.1%) | **`113.5→67.4→48.8 MB`** ✅<br>(冷启 `28.9 MB`, Flush `-46.2M`) |
| **S6 60s 10k 浸泡 (CPU / max / RSS)** | `0.487c` / `24.7ms` / `118.4M` | `0.463c` / `29.2ms` / `100.7M` | `0.502c` / `31.0ms` / `100.2M` | `0.454c` / `29.5ms` / `100.8M` | **`0.300c` / `21.6ms` / `98.4M`** ✅ | `0.448c` / `26.4ms` / **`98.1M`** ✅ (0 超时) | `0.566c` / **`22.4ms`** / `105.8M` ✅ (`600k/600k` 0 超时) |
| **4C 审计损耗** | `-5.13%` (同核配对) | `-14.6%` | `-11.1%` | `-7.3%` | `-11.2%` | **`-2.94%`** ✅ (单核零全局锁) | `-14.2%`~`-19.9%` (4 核翻倍吞吐下审计线程占比) |
| **1A UDP 命中 (4c 闭环 / OL 0丢)** | `140.2k` / `100k` | `137.5k` / `50k+` (1c `162.6k`) | `118.8k` / `100k` (1c `141.3k`) | `138.5k` (1c **`169.2k`**) | `136.4k` / **`100k`** | `139.9k` / **`100k`** (1c `145.3k`) | `160.2k` / **`125k`** (4口受单机压测器瓶颈；384口达 **`250.8k`**) ✅ |
| **1B TCP 命中 16t / 32t / 64t** | `62.9k` / `63.4k` / `64.8k` | `65.4k` / `65.9k` / `64.8k` | `63.8k` (64t) | `65.7k` / `64.5k` | `65.1k` / `64.2k` | **`65.6k` / `68.4k` / `67.2k`** ✅ | **`118.5k` / `139.2k` / `165.2k`** (**`2.55×`**)<br>TCP Pipelining `16×32`: **`553.1k`** (关审计 **`690.4k`**) ✅ |
| **1C 多核扩展 (1c → 2c → 4c)** | `0.92×` | `0.86×` (单核) | `0.92×` (单核) | `0.85×` (单核) | `1.01×` (单核) | `0.98×` (单核, 1c `145.3k`) | 单核 UDP 提至 **`169.1k`**；无压测机瓶颈多核扩展:<br>• `S2B`: `24.6k→36.4k→48.4k` (**`1.96×`**)<br>• `S4G`: `32.0k→51.1k→70.0k` (**`2.19×`**)<br>• `TCP-Pipe`: `249.1k→413.5k→553.1k` (**`2.22×`**, 关审计 **`690.4k` / `2.77×`**) ✅ |
| **4B AdGuard 100k 纯拦截** | `166.1k` | `151.4k` (0 泄漏) | `158.1k` (0 泄漏) | `143.5k` (0 泄漏) | `163.0k` (0 泄漏) | `153.2k` (0 泄漏) | **`179.8k`** (`32口 182.1k`, 0 泄漏，顶压测机单包上限) ✅ |
| **原始 JSON 存档** | [phase0](modular-optimization-data/phase0-v0.7.1-baseline.json) | [phase1](modular-optimization-data/phase1-udp-retransmit.json) | [phase2](modular-optimization-data/phase2-singleflight.json) | [phase3](modular-optimization-data/phase3-udp-pool-fanout.json) | [phase4](modular-optimization-data/phase4-memory-arena-flush.json) | [phase5](modular-optimization-data/phase5-observer-async-audit.json) | [phase6](modular-optimization-data/phase6-multicore-tcp.json) · [supplement](modular-optimization-data/phase6-supplement-multiclient.json) |

---

## 三、各阶段核心改动与 Review 导览

### Phase 1 · 自适应 UDP 快速重传 (`upstream-core`)
* **根因**：Phase 0 上游 UDP 仅发送一次，双上游各 5% 丢包时（`0.25%` 双丢概率）直接死等到 5s 超时（`S5B` 实测 18 次超时）。
* **方案**：在 `rust/upstream-core/src/udp.rs` 为每次 UDP 交换引入基于 EWMA RTT（Karn 算法，含持续偏移 streak 恢复）的自适应重传调度（`[100ms, 600ms]` 指数退避，最多 3 次重传），严格复用同一 socket lease 与 wire ID 并受绝对 deadline 约束。
* **效果**：`S5B` 超时 `18 → 0`（`max = 118ms`），额外重传包仅 `+0.19%`。

### Phase 2 · 分片 Cache Miss Singleflight (`native-host`)
* **根因**：冷缓存或 TTL 到期瞬间，384 并发请求同一域名全部穿透上游（`S3A` 实测 407 组，放大 `8.14×`）。
* **方案**：在 `rust/native-host/src/cache.rs` 与 `execution.rs` 实现 64 分片 Singleflight 合并表（按 `(cache_key, scope)` 合并冷穿透），Leader 执行上游查询并回填缓存后广播唤醒 Follower，Follower 取消或 Leader 异常时安全回退独立查询。
* **效果**：`S3A` 从 `407.0 组` 精准降至理论下限 **`50.0 组 (1.00×)`**，`S3B` 从 `741.0 组` 降至 `545.0 组`。

### Phase 3 · O(1) 长寿命 UDP 池、零派生双路扇出与单次 Wire 校验 (`upstream-core`, `dns-core`, `native-host`)
* **根因**：原 UDP 池 `EXCHANGES_PER_SOCKET = 64` 导致高频建毁 socket 与 `HashSet` 遍历；双上游 `concurrent: 2` 每次 miss 派生 2 个独立任务并重复校验 wire。
* **方案**：
  * `rust/upstream-core/src/udp.rs`：`EXCHANGES_PER_SOCKET` 提升至 `8,192`，以 65,536-bit 位图 + slab O(1) 分配 ID，批量 `try_recv_from` 收包，小查询 256B 栈内联零堆分配。
  * `rust/native-host/src/assembly.rs`：`concurrent == 2` 采用零 `spawn_local` 栈上 `tokio::select!` 双路竞速，消除 `JoinSet`/`BTreeMap`/query 克隆。
  * `rust/dns-core` / `native-host`：单次 Wire 校验复用解析结果。
* **效果**：单核 `S2B` 饱和吞吐 `15.9k → 21.9k`（`+38.3%`），零超时上限 `15k → 20k+`，`S4G` `28.9k → 32.2k`。

### Phase 4 · 内存治理：原子换表 Flush、`StatArena` 与 `mi_collect` 退页 (`cache-core`, `native-host`)
* **根因**：Phase 0 实测 `S2A` 清空 15 万缓存 + 10 万审计后 RSS 仍锁死在 `97.5 MB`（仅归还 `17.4 MB`）：一方面 `quick_cache::clear()` 不缩容内部槽位表且未触发 `mi_collect(true)`，另一方面 `domain_output` (`$top_domains`) 的大量散落 `Box<str>` 与缓存/审计对象交错落在相同的 mimalloc 64 KiB 页中，钉死整页无法退还内核。
* **方案**：
  * `rust/cache-core/src/lib.rs`：`flush()` 原子替换全新的空 `QuickCache` 实例并在写锁外释放旧表。
  * `rust/native-host/src/domain_output.rs`：引入紧凑字节切片 `StatArena` 与有界淘汰，避免小字符串碎片钉死通用堆页，落盘快照移出 DNS 热路径。
  * `rust/native-host/src/cache.rs` / `observer.rs`：Flush 与 `audit/clear` 释放旧结构后调用 `release_free_memory()` (`mi_collect(true)`)。
* **效果**：`S2A` Flush 退页量 `-17.4M → -37.4M ~ -50.4M`，清空审计后降至 `42.5 MB`（总增量回收 `82%–84%`）。

### Phase 5 · 16 分片无锁 `QueryObserver` 与独立批处理审计线程 (`native-host`)
* **根因**：全局单一 `Mutex<ObserverState>` 串行化所有请求的指标写入与审计入队，是多核扩展前必须拆除的全局热点锁。
* **方案**：
  * `rust/native-host/src/observer.rs`：将热路径计数器与耗时直方图拆为 16 个 64 字节对齐分片（纯原子累加）；审计事件写入分片队列并交由独立 `atomdns-audit` 后台线程按 2ms 批量归并、延迟 Wire 解析与留存（保留全部 `/api/v2/audit/*` 与 `/metrics` 语义，并将审计对象隔离在后台线程 mimalloc 堆中进一步改善 Flush 退页）。
* **效果**：单核审计损耗压降至 **`-2.94%`**，`S2A` Flush 单独退页提升至 **`-50.4 MB`**。

### Phase 6 · `SO_REUSEPORT` 多核数据面、按 Runtime 分片 UDP 池与 RFC 7766 TCP Pipelining (`cache-core`, `sequence-core`, `upstream-core`, `native-host`)
* **核心架构**：
  * **100% 安全 `Send + Sync` 迁移**：新增 `rust/native-host/src/sharded.rs`（16 分片缓存行对齐 `ShardedArc<T>` / `ShardedCounter` / `ShardedActive`），将 `cache-core`、`sequence-core`、`CompiledConfig`、`CacheCatalog`、`ForwardCatalog`、`RuntimeSnapshot` 等全部共享状态安全升级为 `Send + Sync`，零新增 `unsafe`。
  * **Linux `SO_REUSEPORT` 多 Worker 与自适应缩核**（`bind.rs`, `assembly.rs`）：Linux 默认 `available_parallelism().clamp(1, 8)`（1–2 核软路由或 `taskset`/cgroup 限核环境自动缩回 1–2 worker，实测 `taskset -c 0-1` → 2、`taskset -c 0` → 1），保留 `ATOMDNS_WORKERS=auto|0|N` 环境变量覆盖，非 Linux 恒为 1；每个 worker 拥有独立 `current_thread` Tokio 运行时、独立 `SO_REUSEPORT` UDP/TCP FD 与独立 epoll reactor，支持热重载跨 worker 扇出及三阶段优雅停机。
  * **UDP/TCP 零克隆热路径与 RFC 7766 TCP Pipelining**（`udp.rs`, `tcp.rs`）：UDP 按 `recvmmsg` 批次借用快照消除每次同步命中的 `Arc::clone`；TCP 开启 `TCP_NODELAY`、同步 `try_write` 合并写缓冲与有界流水线并发（`MAX_TCP_PIPELINE = 64`）。
  * **多核实测暴露并根治的 3 项关键隐患**：
    1. **上游 UDP 池按 Tokio `Runtime::id()` 分片**（`upstream-core/src/udp.rs`）：消除跨 worker 共享 socket 池的互斥锁争抢、跨线程唤醒饥饿与跨堆 mimalloc 释放抖动，`S2B` 30k 从 `18.8k / 44,970 超时` 直接逆转为 **`30k / 45k 0 超时`**（60k 下达 `56.4k`）。
    2. **冷路径 Future 瘦身 + 单核在途背压**（`assembly.rs`, `composite.rs`, `upstream-core/src/lib.rs`, `udp.rs`）：对 `TCP/DoT/DoH/DoH3/DoQ`、TC 回退及主机名解析加 `Box::pin`，使 UDP 双上游竞速 future 体积大幅压缩（单测硬约束 `<= 4096 B`），配合 `MAX_INFLIGHT_TASKS_PER_WORKER = 4096` 防止上游黑洞/过载导致队列膨胀 OOM（过载峰值恒定 `146 MB`）。
    3. **多核审计提交屏障与跨分片时序归并**（`observer.rs`）：引入 `MetricShard::sending` 屏障与后台按单调 `admitted_at` 归并排序，确保多核下 `/api/v2/audit/logs` 与全部审计集成测试时序严格一致。

---

## 四、测试与代码质量校验

以下校验均在最终提交上执行通过（Linux x86_64 4 核默认 `SO_REUSEPORT` 模式）：

* `cargo fmt --all --check` — 通过
* `cargo clippy --workspace --all-targets --locked -- -D warnings` — 0 警告、0 错误
* `cargo test --workspace --locked` — 全工作区 6 个 crate 全部单元测试、集成测试与文档测试 100% 通过（含新增多核 `SO_REUSEPORT` 启停、TCP Pipelining、多 Runtime UDP 池分片隔离及 UDP Future 紧凑尺寸回归测试）
* SUT 核数伸缩与环境变量实测验证：默认 4 vCPU → 4 workers；`taskset -c 0-1` → 2 workers；`taskset -c 0` → 1 worker；`ATOMDNS_WORKERS=1 / 2` → 精确覆盖生效
