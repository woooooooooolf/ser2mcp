# 分片匹配的语义与复验

`uart_expect` 和 `uart_expect_send` 只匹配字节，不识别板端协议。每次调用独立准备 KMP 前缀表，等待新输入时保留这次查找的进度。匹配结果与消费位置均以原始字节为准。

## 先确定可匹配范围

- `match_scope="buffer"` 允许历史未读数据参与。`"new"` 在轮到本次操作后、可选发送前记录写入位置。只有这个位置以后的字节能开始命中。忽略 ANSI 时仍须从未读区起点恢复控制状态。
- 零超时只探测一次，以开始探测时的写入位置为上界。后来的字节不能补完本次模式。已被清空或覆盖的字节无法恢复。
- 命中且 `consume=true` 时，从原始未读区起点截获到最后一个匹配字节，包含历史前缀和控制序列。快照仍按原始字节分页。`consume=false` 不消费。客户端重读不会再次触发自动回复。

写入位置按 `u64` 自然回绕。匹配器用位置相对当前窗口的距离裁剪起点和终点，因此跨过 `u64::MAX` 仍能区分新旧数据。Rust 调用者只能在同一缓冲使用水位，与当前写入位置相距须小于 2⁶³ 字节。累计覆盖量 `overflow_total` 单独计数，在上限饱和。

## 进度何时有效

[匹配器](../src/ring/matcher.rs) 记录缓冲身份、上次未读区起点、稳定扫描位置和仍匹配的前缀长度。缓存只属于当前请求。连续追加时从上次检查的位置继续，未变化的缓冲不重复扫描。成功命中后不保留可跳过此次命中的进度。

1. **前缀被取走或覆盖。** 普通字节匹配按 KMP 失配链接回退，丢弃已不完整的候选。没有重叠区间、缓冲身份改变或更新探测上界时，重新检查当前有效范围。
2. **跨片 UTF-8。** ANSI 模式保留可见字节的原始位置。末尾最多三个字节可能被下一片补成合法字符。本次按已有内容判断，未命中时退回这段字符之前的状态。下次可重新区分 UTF-8 续字节和独立的 C1 控制码。
3. **ANSI 起点改变。** 原先藏在控制序列中的文字可能重新可见。按环形槽记录每个位置是否依赖前文，每槽一位。在新起点最多重查 4 KiB，只有新旧解析重新一致、跨界候选都已核实，才跳过确认无命中的公共后缀。遇到命中或无法确定时从头扫描，确保优先返回最早的有效命中。不能保证任意覆盖模式下的固定耗时。
4. **并发写入。** [环形缓冲](../src/ring.rs) 通常每检查 16 KiB 让出一次锁，遇到 UTF-8 字符边界会适当延后。已在等待缓冲锁的生产者可以先入环。每次恢复都复核字节范围。每轮让锁次数按开始时的未读量限制，持续写入时最后一段可能更长。取消、关闭、断线和截止在查找过程中及命中提交前均会检查。命中与消费仍在同一持锁段内完成，随后释放缓冲锁再调用驱动。

每个活动匹配的前缀表随模式长度增长。ANSI 模式额外保存最近的可见字节位置和上下文位图。默认 1 MiB 缓冲对应约 128 KiB 位图，16 MiB 缓冲对应约 2 MiB。匹配结束即释放。接收快照与实时缓冲另计。

## 正确性和工作量

```bash
cargo test --locked --lib ring::
cargo test --locked --lib manager::tests::concurrency
cargo test --locked --lib server::multiport_tests
```

[差分测试](../src/ring/differential.rs) 每步从线性 FIFO 构造完整的可见字节序列，用朴素滑窗校验位置、消费、余量与覆盖数。它只共享 ANSI 单字节状态转移，UTF-8 判断和查找逻辑独立。[增量测试](../src/ring/incremental.rs) 断言实际扫描位置数，并覆盖错位覆盖、前缀失效、超时上界、取消及扫描段间写入。普通 CI 不以实测时间判定成败。

## 同机性能对照

[复验脚本](../scripts/compare_matching.py) 固定了第五阶段的两个提交。对照组 `prior` 采用 `97b7762ade60ce0d7e1561495f99adbd2c25b32f`，仅把 `src/ring/benchmark.rs` 换成目标组 `after` 的版本，以补齐 `rolling_offset` 场景。目标组采用 `4a0422bdad2d4d138e860cc0a39de6d3be2b98a3`。两组均使用内存数据，无需串口。

**复验历史结果**时，先从含这两个本地 Git 对象的仓库导出输入。第二步只使用导出的文件，可在没有 `.git` 的机器上运行。示例使用 Python 3；每次 `--output` 必须指定尚不存在的目录。

```bash
python -B scripts/compare_matching.py --prepare-only --output target/matching-inputs
python -B scripts/compare_matching.py --archives target/matching-inputs/inputs --output target/matching-run --runs 5
```

- `--prepare-only` 不调用 Cargo。随包提供脚本与整个 `inputs/` 目录即可保留两份原始输入。每个 tar 包包含对应提交的 Rust 源码、测试（含共享 Schema 校验器）、Cargo 清单和锁文件，以及编译测试时嵌入的文档和技能文件。脚本核对提交标识及逐文件 SHA-256 清单的摘要。缺少提交、内容不符或输入被交换时会停止。
- 实测需要已安装的 Rust 工具链、平台构建依赖及本地 Cargo 依赖缓存。脚本在独立源码和构建目录中分别执行 `cargo test --release --lib --offline --locked --no-run`，再交替运行两组相同的库测试。编译时间不计入测试进程的 CPU 时间。
- 在结果目录检查 `manifest.json` 的 `status`。只有 `completed` 表示两组测量都已完成。清单记录提交、源码和二进制摘要、命令、工作目录及退出码。`benchmark.patch` 展示对照组唯一的源码补丁，`cargo.txt` 与 `rustc.txt` 记录工具链。`*-build.jsonl`、`*.stderr` 和 `prior-1.log` 等保留原始输出。`median.json` 汇总 27 项中位数，`before` 对应 `prior`，`cpu_s` 为单轮整个测试进程的用户态与内核态 CPU 秒数。
- 历史附件中的 `measure.py` 会按当前工作树构建并覆盖同名日志，请保留它作为原始记录，复验使用上述脚本。

**仅测当前源码**时可直接运行下列命令。结果只代表当前版本。

```bash
cargo test --release --locked --lib ring::benchmark::fragmented_stream -- --ignored --exact --nocapture --test-threads=1
```

| 输出 | 工作负载和单位 |
|---|---|
| `growing` | 逐片填入 1 MiB。每片 256 字节，立即执行一次未命中查找，共 4096 次，再追加标记 |
| `rolling`、`rolling_offset` | 连续写入 256 KiB，环容量分别为 64 KiB、64 KiB 减 4 字节。后者会在颜色控制序列内部发生覆盖 |
| `elapsed_ns`、`probe_p50_ns`、`probe_p99_ns`、`hit_ns` | 追加与未命中查找的总耗时、单次查找分位数、最后追加标记后的命中查找耗时，单位为纳秒 |
| `contended` | 预填 1 MiB，查找持锁时唤醒写线程，竞争 128 次。`push_p50_ns`、`push_p99_ns`、`push_max_ns` 含锁等待和系统调度 |

该场景刻意让每片触发一次查找。真实串口通知可能合并，设备、驱动、MCP 调度和响应序列化也影响端到端延迟。实际吞吐和响应时间应在目标环境另行测量。
