# Cordis(Rust 版)

[English](README.md) · 中文(本文件)

[Cordis](https://github.com/cordisjs/cordis) 的**非官方 Rust 实现** —— 一个面向插件化应用的框架。

一个 cordis 应用由宿主程序和一组编译为动态库的插件组成。host 读取 YAML 配置,加载插件,解析各插件依赖的服务,并管理它们的启动、重载与卸载。

> 本项目是从零开始的移植,与官方 Cordis 项目没有隶属或背书关系。
> 上游与本项目都处于活跃开发中,API 尚不稳定,可能随时变更。

## 特性

- 插件编译为 `.so` / `.dylib` 动态库。host 加载时校验 ABI 版本与导出符号,并支持不重启应用的热重载。
- 插件通过 `inject` 元数据声明依赖。所需服务全部就绪后插件才会启动。
- 每个插件实例(fiber)具有受管生命周期。卸载时,已注册的清理回调(disposer)按逆序执行。
- 插件组成一棵上下文树,服务与事件按子树作用域隔离,而非全局共享。
- 仓库内置 timer、console 日志、配置 include、分组与 HMR 插件。

## 工作原理

每个插件实例是一个 *fiber*,拥有明确定义的生命周期:

[![插件的一生:生命周期状态机](docs/figures/lifecycle_cn.png)](docs/figures/lifecycle_cn.html)

应用由一棵上下文树组合而成:插件提供服务,消费方声明自己注入什么:

[![上下文树:插件如何组合](docs/figures/tree_cn.png)](docs/figures/tree_cn.html)

(点击图片查看可交互版本,图中包含指向源码的链接。)

## 快速上手

> 本项目尚未发布到 crates.io,以下均以源码方式使用(需要 Rust 1.97+)。

### 1. 脚手架

```bash
cargo build -p cordis-cli
target/debug/cordis-cli create my-app
cd my-app
```

生成的工程是一个 cargo workspace:`app/`(宿主,调用 `cordis_cli::run`)、`plugins/hello/`(示例插件)、`cordis.yml`(入口配置)。

### 2. 构建并放置插件

```bash
cargo build
cp target/debug/libcordis_hello.dylib plugins/   # macOS;Linux 为 .so
```

### 3. 配置与启动

`cordis.yml` 是入口(entry)列表:

```yaml
- id: 'hello'
  name: cordis-hello      # 插件 plugin_meta 中的 name
  config:
    greeting: hi          # 传给插件的 JSON 配置
```

```bash
../target/debug/cordis-cli                 # 默认读 ./cordis.yml、扫描 ./plugins
# 或: cordis-cli -c app.yml --plugins-dir ./plugins
# Ctrl-C(SIGINT/SIGTERM)优雅退出
```

### 4. 编写插件

插件是遵循插件 ABI 的 cdylib。`cordis_plugin!` 宏会生成全部入口符号,插件本身只需提供配置类型和 `apply` 函数:

```rust
use cordis_sdk::{ContextBridge, cordis_plugin};
use serde::Deserialize;

#[derive(Deserialize)]
struct Config {
    greeting: String,
}

fn apply(bridge: &ContextBridge, config: &Config) -> Result<(), String> {
    bridge.log(&format!("{} from my plugin", config.greeting));
    Ok(())
}

cordis_plugin! {
    meta: c"{\"name\":\"my-plugin\",\"version\":\"0.1.0\",\"inject\":[],\"provide\":[]}",
    config: Config,
    apply: apply,
}
```

通过 `ContextBridge`,插件可以提供与消费服务、监听与发送事件、注册 disposer、记录日志,以及在宿主运行时上派发异步任务。完整协议见 [docs/abi_cn.md](docs/abi_cn.md),编写 API 见 `cordis-sdk` crate 文档。此外还有**进程内插件**形态(作为库直接链接,不走 ABI),适合应用自带的一等插件,示例见 [crates/cordis-sdk/examples/hello.rs](crates/cordis-sdk/examples/hello.rs)。

## 命令行用法

```text
cordis-cli                                  # 默认读 ./cordis.yml、扫描 ./plugins
cordis-cli -c app.yml --plugins-dir ./plugins
cordis-cli create my-app                    # 脚手架生成新工程(--force 覆盖已有目录)
```

收到 SIGINT / SIGTERM(Ctrl-C)时优雅退出:卸载所有 entry 并等待其 disposer 执行完毕。

## 配置文件

配置文件(yaml 或 json)是入口(entry)列表。每个 entry 支持以下字段:

| 字段 | 含义 |
| --- | --- |
| `id` | 稳定的 entry id,创建后不可变。 |
| `name` | 插件名,与插件 `plugin_meta` 中的 `name` 对应。 |
| `config` | 插件配置,校验后传给 `apply`。值中可使用 `!expr` 配置表达式。 |
| `group` | 将该 entry 标记为分组,嵌套的 entry 组成子树。 |
| `disabled` | 禁用该 entry 而不移除它。 |
| `inject` | 覆盖插件声明的 inject 依赖。 |
| `isolate` | 按服务设置 isolate 作用域:`true` 表示独立 realm,或填写共享 label。 |
| `intercept` | 按服务设置 intercept 覆盖。 |

未识别的字段会原样保留,并在运行时更新配置时写回。

## 版本对齐

本项目的 API 与系统设计跟随上游 **`cordis` 4.0.0-rc.8**(JS/TS 版,仓库 `packages/core`)。本仓库所有 crate 共用一个 workspace 版本号,并**与上游核心包保持一致**——上游升级后,本仓库完成适配再把版本号 bump 到相同值。

| 上游包(npm) | 上游版本 | 本仓库 crate |
| --- | --- | --- |
| `cordis` | 4.0.0-rc.8 | `cordis` / `cordis-core` |
| `@cordisjs/plugin-loader` | 1.0.0-rc.5 | `cordis-loader` |
| `@cordisjs/plugin-group` | 1.0.0 | `cordis-plugin-group` |
| `@cordisjs/plugin-include` | 1.0.4 | `cordis-plugin-include` |
| `@cordisjs/plugin-hmr` | 1.0.15 | `cordis-plugin-hmr` |
| `@cordisjs/plugin-timer` | 1.1.2 | `cordis-plugin-timer` |
| `@cordisjs/plugin-logger-console` | 1.0.0 | `cordis-plugin-logger-console` |
| `@cordisjs/utils` | 1.0.0 | `cordis-utils` |
| `create-cordis` | 0.3.0 | `cordis-cli create`(本地模板) |

另有独立于 crate 版本号的**插件 ABI 版本**:`PLUGIN_API_VERSION = 5`。host 加载 `.so` 插件时按严格相等校验,不匹配即拒绝加载。详见 [docs/abi_cn.md](docs/abi_cn.md)([English](docs/abi.md))。

## 基准测试

与 JS 原版(`@cordisjs/plugin-loader`)的端到端对比,测的是 loader entry 树的
各项操作——插件启动、运行时插件管理与关闭时开销最大的部分:

[![Entry-tree 基准:cordis-rs vs cordis (JS)](docs/figures/bench.png)](bench/README_cn.md)

中位端到端墙钟时间(越低越好),4 workers / 1000 ops / 7 rounds:

| 负载 | 对应真实场景 | ops | rust ms | rust ops/s | js ms | js ops/s | JS/Rust |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `serial_create` | 启动时顺序加载插件 | 1000 | 11.69 | 85 532 | 145.35 | 6 880 | 12.4× |
| `parallel_create` | 并发启动相互独立的插件组 | 1000 | 10.44 | 95 759 | 135.12 | 7 401 | 12.9× |
| `mixed` | 运行期动态增删/移动插件 | 3248 | 45.46 | 71 444 | 186.87 | 17 381 | 4.1× |
| `same_entry_contention` | 多个协程并发更新同一个共享 entry | 1000 | 2.65 | 377 519 | 19.48 | 51 330 | 7.4× |

两侧运行完全相同的负载,先 warm-up 一轮,再取 `rounds` 轮的中位数;口径为
端到端墙钟时间——从发出第一个操作到树完全收敛。Rust 侧用 `--release`
构建,跑在 4 线程的 tokio 运行时上;JS 侧跑在 Node 的单事件循环上。

**实测环境:** macOS 26.6,Apple M4(10 核,16 GB 内存),2026-08-23。
Rust 1.97.1 @ `1235d93` · Node v24.14.0 @ `8cc9e33`(上游)。原始输出保存在
[`bench/results/`](bench/results);用 `scripts/bench_chart.py` 重新生成图表。

请这样客观地解读:

- **线程模型。** Rust 用 4 个 tokio worker;JS 只有一个事件循环,所以
  `parallel_create` 在 Rust 侧体现扩展性,在 JS 侧只体现交错,两者不可直接
  类比为“并行能力”。
- **收敛口径。** 两侧都在最后一次操作后等待树完全收敛;单次调用延迟不在
  直接对比范围内。
- **move 语义。** Rust 每次 move 都在 CAS 内重新解析 entry 路径并重建
  context 链;JS 解析一次 entry 后直接修改——`mixed` 差距较小(4.1×)正
  反映 Rust 的 move 更重。
- **测量范围。** 两侧都注册无操作插件,并关闭日志与写回;不包含插件
  `apply()` 正文、I/O 与 ABI 边界的序列化开销。
- **规模效应。** 到 5000 ops 时,JS 的 create 类负载呈超线性增长(约 4 s,
  Rust 约 60 ms),差距扩大到约 10×–68×;上表 1000 ops 的数值更接近真实
  应用中常见的插件数量。

负载定义、计数口径与复现方式见 [bench/README_cn.md](bench/README_cn.md);
两侧基准脚本都随本仓库托管
([crates/cordis-loader/examples/tree_bench.rs](crates/cordis-loader/examples/tree_bench.rs)
与 [bench/tree-bench.mts](bench/tree-bench.mts));`scripts/bench.sh` 一键跑两侧。

## 仓库结构

```
crates/
  cordis/                    facade crate:顶层 re-export
  cordis-core/               核心运行时:context、fiber、事件、registry、logger
  cordis-sdk/                插件作者 SDK:`.so` 插件只依赖它
  cordis-macros/             过程宏:`#[service]`、`#[inject]`
  cordis-loader/             插件加载器:entry 树、group/include 语义、配置加载
  cordis-plugin-group/       group 插件(嵌套 entry 树)
  cordis-plugin-include/     include 插件(yaml/json 文件挂载子树)
  cordis-plugin-hmr/         HMR 插件(文件监听、依赖分类、重载)
  cordis-plugin-timer/       timer 插件(timeout/interval/throttle/debounce)
  cordis-plugin-logger-console/  默认 console 日志输出
  cordis-utils/              共享工具
  cordis-cli/                命令行启动器(cordis / cordis create)
fixtures/                    测试用 `.so` 插件样例
docs/                        ABI 协议与设计文档(中英双语)
docs/figures/                架构图(PNG + 可交互 HTML)
```

## 开发

```bash
./scripts/quality.sh    # fmt + clippy + test + doc,提交前必跑
```

## 参考

- ABI 协议:[docs/abi_cn.md](docs/abi_cn.md) · [docs/abi.md](docs/abi.md)
- 与上游的设计差异:[docs/design_cn.md](docs/design_cn.md) · [docs/design.md](docs/design.md)
- 插件编写 API:`cargo doc -p cordis-sdk --open`
- 可运行的插件示例:[fixtures/](fixtures)
- 上游:[cordisjs/cordis](https://github.com/cordisjs/cordis) · 论文 [_A Programming Paradigm for Spatiotemporal Composability_](https://github.com/cordiverse/paper)

## License

MIT。本项目为非官方移植,与 cordisjs 组织无关。
