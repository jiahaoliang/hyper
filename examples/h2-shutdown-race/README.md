# Hyper 客户端 H2 关闭竞态：两个生产版本组合的白盒对照

**审查日期：2026-12-01。比较对象：Hyper 0.14.30 + h2 0.3.26，以及 Hyper 1.8.1 + h2 0.4.13。**

> English: [README.en.md](README.en.md) · 初级程序员 / 快速阅读入口：[精简通俗版总结](SUMMARY.md)

## Rust 端到端实验

在本地 TCP 上使用两套正式发布的客户端，每条连接发两个普通 GET，并让独立任务读完响应体。固定样本验证中，旧组合 60,000 条全部在一秒内关闭，新组合有 13/60,000 条超时。13 次都已完成业务和公共 Hyper 分发任务，客户端 TCP 对象和服务端 H2 连接仍然存活。保持 h2 0.4.13 原样，只在 Hyper 1.8.1 消费内部释放通知处补一次 poll，新组合为 0/60,000。保持 Hyper 1.8.1 原样，只给 h2 0.4.13 回移 #956，新组合也是 0/60,000。CONNECT 和先顺序读完响应体的 GET 各测 5,000 条/客户端，均未记录到超时。[运行 Rust demo、方法和结论](rust/README.md) · [逐批原始输出](rust/results.txt)

## 结论

两套组合都存在“最后一个使用者释放后，连接可能没有再执行关闭检查”的路径。两版 Hyper 的连接驱动在同一个分支上有一个确定的行为差异：**首次消费 Hyper 内部的释放通知时，旧驱动会在当前任务调用中立即再次尝试推进底层连接，新驱动在该分支返回 Pending。** 如果第一次检查之后最后一个 h2 引用已经释放，而 h2 又漏掉唤醒，那么旧驱动的第二次检查可以发起正常关闭。新驱动需要一个后续事件才能重查。修复 #956 后，h2 在特定漏唤醒窗口内可以自行安排这次重查。

这证明 Hyper 的改动**可以影响一次既有竞态是否表现为持续挂起**。现场观察是旧组合未观察到、新组合可观察到、升级 h2 后消失。代码与这个现象一致，但没有测得各类释放顺序在现场的频率，无法断定 Hyper 提高了最后引用落入窗口的概率，也无法把两套组合的全部差异归因于一次额外的 poll。下文给出一个能区分版本的执行顺序，以及结果相同和结果反转的对照。

## 一、比较的源码与任务边界

以下是本次实际读取的 Git tag 对应提交。后文代码链接固定至提交。项目的私有业务代码、构建 feature、Cargo.lock 和实际连接日志未提供。

| 仓库 | tag | commit |
|---|---|---|
| hyper | v0.14.30 | 618a18580ae14776c05ab6789a82b5c43281fe8b |
| hyper | v1.8.1 | 166c6cacc74b215674937e782b3ab2cbd8b69883 |
| h2 | v0.3.26 | 357127e279c06935830fe2140378312eac801494 |
| h2 | v0.4.13 | 2aeb81fdb5f1d96ee035266186f94fa2927616c7 |
| hyper-util，池化路径参照 | v0.1.19 | d5740116a55cbf7af13d1142b365c56b1d684f3a |

客户端存在两个任务角色。请求分发任务（ClientTask）持有真正的 h2 SendRequest，也持有 Hyper 通知通道的发送端 conn_drop_ref。单独提交给 executor 的协议驱动任务拥有底层 h2 Connection 和通知接收端 drop_rx。由此可见，观察到业务 sender 被 drop、外层分发 Future 返回、底层 h2 发起 GOAWAY、传输层 shutdown 完成，是四个不同的观测点。新版公开的客户端 Connection 在分发返回 Shutdown 时就可以完成。[旧版任务创建](https://github.com/hyperium/hyper/blob/618a18580ae14776c05ab6789a82b5c43281fe8b/src/proto/h2/client.rs#L126-L181) · [新版任务创建](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/client.rs#L156-L197) · [新版公开 Connection::poll](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/client/conn/http2.rs#L233-L250)

## 二、h2 在什么时候会漏掉关闭

两个版本都在锁内用 **有活动流，或者内部引用计数大于 1** 判断连接是否还在使用。1 计入了连接自身。因此“引用归零”在本报告中指条件由真变假，仍允许存在连接自身的引用。条件为假时，关闭检查会调用 go_away_now(NO_ERROR)；真正的传输层 shutdown 仍可能返回 Pending。[旧版条件](https://github.com/hyperium/h2/blob/357127e279c06935830fe2140378312eac801494/src/proto/streams/streams.rs#L995-L1003) · [新版条件](https://github.com/hyperium/h2/blob/2aeb81fdb5f1d96ee035266186f94fa2927616c7/src/proto/streams/streams.rs#L1034-L1042) · [发起关闭](https://github.com/hyperium/h2/blob/2aeb81fdb5f1d96ee035266186f94fa2927616c7/src/proto/connection.rs#L237-L246) · [完成关闭](https://github.com/hyperium/h2/blob/2aeb81fdb5f1d96ee035266186f94fa2927616c7/src/proto/connection.rs#L302-L309)

| 版本 | 同一次客户端 Connection::poll 的执行顺序 | 后果 |
|---|---|---|
| h2 0.3.26 | 关闭检查 → inner.poll → 返回 | 检查后如果引用变化，没有外层末尾复查。 |
| h2 0.4.13 | 关闭检查 → 记录快照 → inner.poll → Pending 时按“之前有、现在无”决定补唤醒 | 最后引用若在检查与快照之间释放，快照已经为假，补唤醒短路。若在快照后释放，补偿可能成功。 |
| h2 含 #956 | 记录快照 → 关闭检查 → inner.poll → 同样的末尾复查 | 在旧窗口释放，关闭检查或末尾补偿可以覆盖这次变化。 |

[0.3.26 原始代码](https://github.com/hyperium/h2/blob/357127e279c06935830fe2140378312eac801494/src/client.rs#L1422-L1425) · [0.4.13 原始代码](https://github.com/hyperium/h2/blob/2aeb81fdb5f1d96ee035266186f94fa2927616c7/src/client.rs#L1438-L1451) · [#956 精确 diff](https://github.com/hyperium/h2/commit/e43124bb5579bae0306d4a8f70dc127a640534c4)

**还需要一个条件才会留下挂起：释放动作本身没有安排下一次有效调度。** 例如 Streams 的 Drop 在 refs 降到 1 时，会取出共享状态中的 actions.task，取到就 wake。流引用有自己的 drop 路径，已关闭流的最后一个引用也会尝试取出它。协议驱动在内部发送处理完成后把当前 waker 写回这个位置。如果释放时已有可用 waker，或已另有下一次调度，第一次检查漏掉变化不代表连接会持续挂起。两次状态读取之间各自解锁；两次结果不同符合锁的语义，无须假设 ARM 读到了过期值。[旧版登记](https://github.com/hyperium/h2/blob/357127e279c06935830fe2140378312eac801494/src/proto/streams/streams.rs#L867-L882) · [新版登记](https://github.com/hyperium/h2/blob/2aeb81fdb5f1d96ee035266186f94fa2927616c7/src/proto/streams/streams.rs#L901-L916) · [句柄 Drop](https://github.com/hyperium/h2/blob/2aeb81fdb5f1d96ee035266186f94fa2927616c7/src/proto/streams/streams.rs#L1066-L1079) · [已关闭流的 Drop](https://github.com/hyperium/h2/blob/2aeb81fdb5f1d96ee035266186f94fa2927616c7/src/proto/streams/streams.rs#L1544-L1557)

## 三、Hyper 在同一次外层调度中会 poll 几次

| 步骤 | 0.14.30 | 1.8.1 |
|---|---|---|
| 首先推进连接 | select 的第一个参数是 conn。如果它完成，结束任务。 | 先 poll 未完成的 conn。如果它完成，结束任务。 |
| conn 返回 Pending，然后首次读到 drop_rx 关闭 | 进入 Right 分支，释放 cancel_tx，接着执行 conn.await。 | 释放 cancel_tx，直接从 ConnTask::poll 返回 Pending。 |
| 此分支剩余的工作 | 执行到 await 时立即 poll 一次剩余的连接 Future。同一轮外层调度内，底层可被检查两次。 | 当前调用内没有第二次 poll(conn)，此分支也没有 self-wake。 |

旧版 select 的轮询顺序在 futures-util 0.3.30、0.3.31、0.3.32 源码中相同。这里以 0.3.31 说明，未假设它就是实际部署的 lockfile 的版本。Rust 的 await 语义保证在进入 await 时先尝试 poll；只有遇到 Pending 才把控制权交还给外层。开启 Hyper ping 包装器时，以下对照取其正常继续驱动 h2 的分支，排除 keepalive 已超时而直接完成的分支。[旧驱动](https://github.com/hyperium/hyper/blob/618a18580ae14776c05ab6789a82b5c43281fe8b/src/proto/h2/client.rs#L185-L203) · [新驱动](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/client.rs#L337-L354) · [select 实现](https://github.com/rust-lang/futures-rs/blob/0.3.31/futures-util/src/future/select.rs#L101-L123) · [Rust await 语义](https://doc.rust-lang.org/reference/expressions/await-expr.html) · [新版 ping 包装器](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/client.rs#L229-L244)

**为什么消费 drop_rx 后不保证另有一次调度？** 最后一个通道发送端消失时可以唤醒接收者；这次唤醒可能已经用来启动当前这轮 poll。读出“已关闭”本身不会保证再来一轮。另一端 cancel_tx 对应的接收者是请求分发任务；释放 cancel_tx 可能通知分发任务，源码没有在这里保证协议驱动自身再运行。若通道关闭发生在驱动运行期间且已经额外排好一次调度，则下面的挂起前提不成立。[通道关闭](https://github.com/rust-lang/futures-rs/blob/0.3.31/futures-channel/src/mpsc/mod.rs#L647-L655) · [Hyper 分发侧等待 conn_eof](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/client.rs#L725-L740)

## 四、一条足以区分两个版本的执行顺序

以“存在一种允许的交错”为命题。初始条件为流已结束，仍有最后一个 h2 使用者；共享流状态此刻没有可用的连接 waker，连接 I/O 没有就绪，Hyper 的释放通知已就绪但尚未消费。它的通知可以是让驱动开始本轮处理的原因。表中只讨论此次处理及其必然安排的后续工作。

| 次序 | 发生的动作 | 旧组合 | 新组合 |
|---|---|---|---|
| 1 | 协议驱动先做 h2 关闭检查 | 看到仍在使用 | 同样看到仍在使用 |
| 2 | 最后 h2 引用释放；当时没有可取的流状态 waker | 没有安排另一次调度 | 接下来的快照读到 false |
| 3 | h2 内层等待 I/O，返回 Pending | 没有末尾补偿 | 快照为 false，末尾补偿短路 |
| 4 | Hyper 首次消费已就绪的 drop_rx | 立即进入 conn.await，再次做关闭检查 | 释放 cancel_tx 后返回 Pending |
| 5 | 此后未发生独立唤醒 | 第二次检查已经看到无人使用，发起 GOAWAY | 在下一次未知的调度前，关闭检查不会再执行 |

**初始条件与实际所有权相容。** 两版 ClientTask 的字段声明中，conn_drop_ref 都在 h2_tx 之前。按 Rust 结构体字段析构顺序，若没有额外通道发送端且 h2_tx 是最后一个 h2 使用者，另一 worker 可以在两个字段的析构之间开始驱动连接。共享 waker 也可能在先前一次唤醒中已被 take。这给出了允许上述顺序的具体路径，不代表生产中的最后使用者必然是 h2_tx；响应体、CONNECT 隧道等也可持有引用。[旧版字段](https://github.com/hyperium/hyper/blob/618a18580ae14776c05ab6789a82b5c43281fe8b/src/proto/h2/client.rs#L219-L230) · [新版字段](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/client.rs#L417-L432) · [Rust 析构顺序](https://doc.rust-lang.org/reference/destructors.html) · [h2 SendRequest 的内部句柄](https://github.com/hyperium/h2/blob/2aeb81fdb5f1d96ee035266186f94fa2927616c7/src/client.rs#L175-L178)

## 五、补充：固定时序的控制流模型与反例

附带的 shutdown_demo.py 是无依赖 Python 3 控制流模型。它将两个 Hyper 驱动和三种 h2 关闭判断分别编码，固定引用释放的位置，记录连接 poll 次数，在首次发起关闭时停止。它不加载 Rust crate，不建 TCP 连接，不模拟 Tokio 的随机调度、关闭握手耗时或 NUMA。下表是实际运行结果；“等待”指模型中没有排入下一次调度，不能当成真实 socket 泄漏记录。

| 事件顺序 | 旧组合 | 新组合 | 1.8.1 加 #956 逻辑 |
|---|---|---|---|
| 检查后、快照前释放；Hyper 通知首次消费 | 2 次，发起关闭 | **1 次，等待** | 2 次，发起关闭 |
| 相同释放时机；Hyper 通知此前已消费 | 1 次，等待 | 1 次，等待 | 2 次，发起关闭 |
| 快照后、登记前释放；Hyper 通知此前已消费 | **1 次，等待** | 2 次，发起关闭 | 2 次，发起关闭 |
| 第一行条件；随后有独立定时器事件 | 2 次，发起关闭 | 2 次，发起关闭 | 2 次，发起关闭 |
| 第一次关闭检查之前已经释放 | 1 次，发起关闭 | 1 次，发起关闭 | 1 次，发起关闭 |

第三行是归因的反例：换一个允许的引用释放时点，0.4.13 的快照补偿可以使新组合先关闭。因此不能把第一行推广成“旧组合在一切时序下更可靠”。第一行和第四行也说明，只统计 poll 的总次数不足以定位，需要分清第二次 poll 是同一轮 await、h2 self-wake，还是独立的 timer。

在本目录运行这三条命令即可查看结果。

```bash
python3 shutdown_demo.py
python3 shutdown_demo.py --case gap --trace
python3 shutdown_demo.py --matrix
```

第一条验证五个场景、三个版本组合的 15 个断言。第二条打印关键时序。第三条在第一行固定事件顺序下交叉替换 Hyper 和 h2 逻辑，验证 6 个组合。交叉项只是模型，用来隔离单个分支的作用，不主张两个跨代 Rust crate 可以直接混编。

Hyper 上游另外提供了基于真实 CONNECT 隧道的回归测试。测试覆盖释放隧道后服务端连接能否退出，最初用于验证 h2 #772。它和这里的固定时序模型验证不同层次的行为；本次未在两组历史依赖上运行该测试。[Hyper #3655 回归测试](https://github.com/hyperium/hyper/pull/3655/files)

## 六、连接管理的其他相关差异

**普通 HTTP/2 或 gRPC 与 CONNECT。** 第三节的驱动差异适用于走这两个 Hyper 客户端驱动的普通请求。另有一个只涉及成功 CONNECT 升级的变化：旧版升级对象自己持有发送流与接收流；自 Hyper 1.8.0 起，新实现把真正的 h2 SendStream 交给独立执行的任务。该任务接收端看到通道关闭时尝试发送 END_STREAM 并退出。因此两个引用可能在不同任务中释放，改变了最后引用落在哪个时段。没有使用 CONNECT 的请求不走这里；使用 CONNECT 也不能仅凭源码判断它使竞态变多还是变少。原始 Hyper 1.3 报告早于此改动。[旧构造](https://github.com/hyperium/hyper/blob/618a18580ae14776c05ab6789a82b5c43281fe8b/src/proto/h2/client.rs#L299-L311) · [新构造](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/client.rs#L586-L596) · [发送侧所有权](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/upgrade.rs#L16-L37) · [退出分支](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/upgrade.rs#L116-L129) · [Hyper #3967](https://github.com/hyperium/hyper/pull/3967)

**池化与定时器。** 旧版池和 hyper-util legacy 池都支持共享 H2 sender。只要池还保留可用句柄，“最后一个 h2 引用释放”的前提可能尚未发生。旧版启用运行时的主动回收使用 Tokio interval；hyper-util 0.1.19 的默认配置有 90 秒 idle_timeout，但 pool_timer 初值为 None，缺少定时器时不会启动后台回收任务。池仍持有连接和 h2 最后引用已释放却漏掉关闭，会产生相似的存量 socket 指标。应按实际 client 确认。使用低层握手或 Tonic 自有连接管理时，不应套用 legacy pool 的默认值。[旧池定时回收](https://github.com/hyperium/hyper/blob/618a18580ae14776c05ab6789a82b5c43281fe8b/src/client/pool.rs#L408-L428) · [新池默认值](https://github.com/hyperium/hyper-util/blob/d5740116a55cbf7af13d1142b365c56b1d684f3a/src/client/legacy/client.rs#L1039-L1053) · [新池启动条件](https://github.com/hyperium/hyper-util/blob/d5740116a55cbf7af13d1142b365c56b1d684f3a/src/client/legacy/pool.rs#L426-L448)

## 七、对本次现场的确定结论与验证判据

- **能下的结论。** 已核实的 Hyper 驱动差异能改变一次漏唤醒的后果；已核实的 h2 #956 修复能覆盖 0.4.13 的检查/快照窗口。上游也报告过绕开 Hyper、直接使用 h2 的复现。Hyper 在这条因果链上可以影响能否恢复，h2 本身就能产生竞态。[h2 #772](https://github.com/hyperium/h2/pull/772) · [h2 #956](https://github.com/hyperium/h2/pull/956)
- **对长期 ESTAB 的附加条件。** 如果同一个 Hyper 客户端连接启用了 HTTP/2 keepalive，配置允许在空闲时探测，而且其定时 Future 持续正常驱动，定时器是独立唤醒来源。它有机会让连接更早重查，可能早于探测超时。仅以“漏一次 self-wake”解释数小时 ESTAB 并不充分。应区分任务不再 poll、仍持有句柄，以及已进入 Closing 但 transport shutdown 没完成。hyper-util 的 timer 和 pool_timer 配置入口不同。[Hyper 连接及 ping 的轮询](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/client.rs#L229-L244) · [定时器等待](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/ping.rs#L430-L489) · [两个 timer 的配置](https://github.com/hyperium/hyper-util/blob/d5740116a55cbf7af13d1142b365c56b1d684f3a/src/client/legacy/client.rs#L1504-L1526)
- **现场判据。** 以连接 ID 关联最后一个持有者、首次处理 drop_rx、本轮关闭检查与快照、是否发起 GOAWAY、后续连接 poll 和 transport shutdown。若 drop_rx 在最后一个引用释放很久以前已被消费，旧版那一次额外 poll 也早已用掉，这个机制不能解释该连接的新旧差异。若已经发起 GOAWAY，却长期停在 Closing，应查关闭 I/O。一次后续正常连接 poll 若已经观察到无人使用，就不能把此后的停留都归于先前漏唤醒。
- **概率判据。** 用实际进入本地主动关闭路径的连接数作分母，按相同观测期限统计未收尾数。保持请求模式、连接池、定时器和负载可比，先固定 Hyper 1.8.1 比较同一个 h2 基线有无 #956，再固定 h2 基线比较有无一次性额外重查。旧版“观察到 0 次”只有配合分母和观测期限才有量化意义。本地 Rust 实验给出了相同版本组合在上述工作负载中的超时频率。现场仍缺少每次连接关闭的任务轨迹、线程 CPU 落点和 NUMA 对照，无法据此估算现场概率或倍数。

**可用于简报的表述。** 在已核查的版本中，h2 0.4.13 的客户端关闭检查与引用快照之间存在漏唤醒窗口。Hyper 0.14.30 首次收到内部释放通知时会额外推进一次连接，Hyper 1.8.1 在同一分支直接返回 Pending。白盒对照表明，在特定释放顺序下，这一次额外检查足以让旧组合启动关闭，而新组合需要后续唤醒。该机制与现场版本差异相符；其在现场的发生频率及贡献比例仍待连接级证据确认。
