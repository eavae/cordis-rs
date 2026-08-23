# 与上游 Cordis 的系统设计差异

[English](design.md) · 中文(本文件)

以下是本 Rust 移植在架构层面与 JS 原版的核心分歧,细节与决策动机见各 crate 的模块级文档与 [abi_cn.md](abi_cn.md)。

## 插件加载:同进程模块 ↔ cdylib + C ABI

原版插件就是 JS 模块,与宿主同进程同堆,任意对象自由互传。移植版插件编译为 cdylib,host 经 `libloading` 加载并逐一校验导出符号;插件对宿主只见不透明句柄与宿主函数指针表,跨边界的值一律是 JSON 字符串,**分配永不跨界**。host 调用插件前压入"handle ↔ 当前 fiber Context"会话,同一个 `.so` 实例可被多个 fiber 共享而不串味。代价:非 JSON 的对象服务无法跨边界,`.so` 侧只能通过元数据 `inject` 声明依赖、由 host 解析。

## 并发模型:Node 事件循环 ↔ 多线程 tokio runtime

上游一切都在单事件循环上驱动。本移植跑在多线程 tokio runtime 上:核心数据结构 `Send + Sync`(`Arc` + `parking_lot`),生命周期与异步任务经`tokio::spawn` 分发到 worker 线程执行。loader 的 `.so` 会话注册表是`thread_local` 的,跨线程调用 vtable 会静默失败而非 panic。插件禁止自带runtime,异步只能经 host 的 spawn 交给宿主驱动。

## 上下文传递:`this` 闭包 / Proxy ↔ 显式参数

原版服务方法经 `this` 闭包拿到 root context,服务访问走 `ctx[name]` 动态 proxy。移植版全部改为显式传参:服务方法接收显式的 shadow context(区分"服务自身作用域"与"调用方作用域"),以类型化访问器替代 proxy;同时保留动态字符串访问通道。

## 内存与生命周期:GC ↔ 所有权

原版依赖 GC 处理环;移植版用所有权手工管理——服务 store 只持有弱引用以避免引用循环,host 维护存活句柄注册表,事件监听 / disposer 这类延迟回调在调用插件前检查句柄存活,绝不调用已释放的插件代码。

## Effect 与错误模型

JS 的四种 effect 返回值形态建模为 `Effect` 枚举;内部错误用 `Result`,跨 ABI 边界退化为 C 约定(0 / null 表示失败,host 侧记日志)。

## HMR:清模块缓存 ↔ 句柄原子交换 + 回滚

原版清空 Node 模块缓存后重新 import;移植版改为注册新产物、逐个重 apply 受影响 entry、失败整体回滚旧产物。依赖图来自 `.so` 的声明式 `deps` 元数据而非源码分析。macOS dyld 永不卸载含 TLS 的镜像(tokio 引入 TLS),因此重载产物按内容哈希命名,保证 `dlopen` 不拿到旧镜像。

## crate 划分对齐 npm 包

`cordis` 是 facade crate(镜像 npm `cordis` 包);`cordis-loader` 独立(镜像 `@cordisjs/plugin-loader`);`cordis-plugin-group` 只是 loader 内建 group 插件的别名 crate,与上游该包仅是 re-export 的做法一致。
