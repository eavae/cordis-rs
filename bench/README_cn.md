# Entry-tree 基准测试

loader entry-tree 的端到端基准（create / move / remove + settle），对比 Rust
移植版与 JS 原版（`@cordisjs/plugin-loader`）。

## 负载

| 负载 | 说明 |
| --- | --- |
| `serial_create` | 顺序发起 N 次 create，最后统一 settle |
| `parallel_create` | W 个 worker 并发发起 N 次 create，最后统一 settle |
| `mixed` | 预建 G 个 group；W 个 worker 各自 create / move / remove 自己的 entry，最后统一 settle |
| `same_entry_contention` | W 个 worker 并发把一个共享 entry 在 group 间移动 |

所有负载都测**端到端墙钟时间**：从发出第一个操作到树收敛
（`await_tree` / `tree.await()`）。每个负载先 warm-up 一轮，再取
`rounds` 轮的中位数。两侧都注册无操作插件，并关闭日志与写回。

## 运行

```sh
# Rust + JS，并排输出对比表（JS 侧依赖需先安装）
scripts/bench.sh [workers] [size] [rounds]

# 仅 Rust
cargo run -p cordis-loader --release --example tree_bench -- 4 1000 5

# 仅 JS（脚本随本仓库托管，用 JS 仓库的 tsx 运行，先 yarn install）
cd "$JS_CORDIS_ROOT" && yarn tsx /path/to/cordis-rs/bench/tree-bench.mts 4 1000 5
```

JS 仓库默认取 `$HOME/codespace/cordis`，可用 `JS_CORDIS_ROOT` 覆盖。

## JS 基准脚本

JS 侧负载已随本仓库托管在 [`tree-bench.mts`](tree-bench.mts)，两侧脚本可以
并排 review。它对应上游 `cordis/bench/tree-bench.ts`（commit `8cc9e33`），
仅改动了 import：上游两个包改为从 `JS_CORDIS_ROOT` 解析，不再依赖 checkout
内的相对路径；benchmark 正文与上游完全一致。

## 计数口径

`serial_create`、`parallel_create` 与 `same_entry_contention` 每次都恰好
发起 `size` 次操作：当 `size` 不能被 `workers` 整除时，余数按 worker 逐个
分摊。`mixed` 中每个 worker 至少创建 1 个 entry，因此总创建数为
`workers * max(1, floor(size / workers))`；报告的 ops 数包含 worker 发起的
create / move / remove（预建的 group 不计入）。

## 如何解读

两边运行时形态不同，单一倍率不能说明全部：

- **线程模型。** Rust 跑在多线程 tokio runtime 上（W 个 worker）；JS 只有
  一个事件循环。Rust 的 `parallel_create` 展示树随 W 的扩展性；JS 侧只
  体现交错。
- **create 语义。** JS `create()` 在 entry 的 fiber **注册完成**后 resolve
  （不等 pending inject 或 apply 收敛）；Rust `create()` 现已改为 async，
  与之对齐：提交 entry 并注册 fiber 后返回，完整收敛由 `await_tree`
  跟踪。端到端口径让两者可比，但单次调用延迟不可直接比较。
- **move。** Rust `move_entry` 在 CAS 内按完整路径重新解析，并且每次移动
  都重建 context 链；JS `update()` 解析一次 entry 对象后直接改。Rust 单
  次 move 更重，`mixed` 负载会体现这一点。
- **同 entry 争抢。** 两侧都用稳定的短 id 移动 entry：Rust 的
  `move_entry`/`remove` 按短 id 解析（对齐 JS flat store），entry 或目标
  group 不存在时返回 `Result` 而非 panic——与其他 worker 的移动竞争的
  迁移要么成功、要么报错，绝不会 panic。Rust 侧的 benchmark 会记录
  contended move 返回的错误，一旦出现错误就判定本次运行失败，避免把
  fallible 路径的回退性错误悄悄吞掉。两侧吞吐数字都按“尝试次数”统计。

记得 Rust 用 `--release`，在安静的机器上跑，两侧使用相同的
`workers` / `size` / `rounds` 参数。

## 结果与图表

快照运行结果保存在 [`results/`](results)，并附有实测机器环境
(`2026-08-23-*.txt`)。README 中的图表由默认参数的那份快照渲染:

```sh
scripts/bench_chart.py bench/results/2026-08-23-4-1000-7.txt -o docs/figures/bench.png
```

快照里还包含一次 5000 ops 的运行(以及一次仅 JS 侧的复测)，用于 README
中的规模效应说明。
