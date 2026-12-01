# Rust 实测：两代 Hyper 客户端的 HTTP/2 连接关闭

同一个 Rust 可执行程序链接两套正式发布的客户端。每轮分别创建一条真实 TCP 连接并完成相同的 HTTP/2 工作负载。问题是业务已经结束后，客户端和服务端能否都在一秒内释放这条连接。

## 实测结果

**固定样本验证阶段，普通 GET 中旧组合 0/60,000，新组合 13/60,000，两者比较的是业务结束一秒后仍未关闭的连接数。** 新组合的 13 次分布于 12 批中的 6 批，全部都是客户端 TCP 对象仍然存活、服务端连接仍在等待、Hyper 的公共分发任务已经正常退出。两份响应体均已成功读完。

| GET 构建，每个客户端各 60,000 条连接 | Hyper 0.14.30 + h2 0.3.26 | Hyper 1.8.1 + h2 0.4.13（按行应用改动） |
|---|---:|---:|
| 正式发布版（stock） | 0 | 13 |
| 只在 h2 0.4.13 回移 #956 | 0 | 0 |
| 只在 Hyper 1.8.1 补一次 poll | 0 | 0 |

新组合的实测超时率约为每万条 2.17 次。若将独立验证中的 60,000 条连接近似视作独立、同分布试验，0 次对应的单侧 95% 二项上限约为每万条 0.50 次（公式为 `1 - 0.05^(1/60000)`）。所有数据来自同一台机器，批内调度可能相关。零次不能给出可靠的版本频率倍数。

| 阶段与工作负载 | 每个客户端连接数 | 正式旧版超时 | 正式新版超时 |
|---|---:|---:|---:|
| 首批，普通 GET | 5,000 | 0 | 2 |
| 首批，先顺序读完响应体的 GET（drained） | 5,000 | 0 | 0 |
| 首批，CONNECT 隧道回显 | 5,000 | 0 | 0 |
| 复测，普通 GET，4 批 | 20,000 | 0 | 4 |
| 固定样本验证，普通 GET，12 批 | 60,000 | 0 | 13 |

固定样本阶段在开始前选定普通 GET、12 批、每批每种客户端各 5,000 条。每个构建总共运行 120,000 条真实 TCP 连接。每批均执行三个构建，批内不同构建串行运行，次序轮换。复测阶段的两个单独修改对照也各运行了每客户端 20,000 条，没有观察到关闭超时。最终判断单独报告后续固定样本，不把首轮发现现象的数据混进分母。每批两端单侧超时、分发任务超时、业务及协议错误均为 0。更早的探索每条连接都重建 runtime，GET 和 CONNECT 各跑了每个客户端 2,000 条，均为 0；与后续的常驻 runtime 实验分开记录。[完整 stdout 和异常事件](results.txt)

**对版本差异的判断。** 两套发布组合同时改变 Hyper 和 h2。固定 h2 后只改变 Hyper 一处，也能把多次观察到的超时降到本轮未检出。这为“Hyper 的改动放大了 h2 问题的可见后果”提供了实测支持。能从源码确定的是 Hyper 是否在这次释放通知之后再查一次；端到端观测无法直接测量“最后一个引用恰好在两次读取之间释放”本身的概率，也无法逐条证明 13 次的内部执行顺序相同。这里只测了 x86_64 与四个 Tokio worker，没有比较 CPU 拓扑或绑定线程到 NUMA 节点；结果无法量化 96 核、四 NUMA 节点机器上的概率，也没有测试应用连接池和 keepalive。

## 怎么跑

需要 Cargo 和 Rust。本次使用 rustc 1.90.0、Linux x86_64、Tokio 1.54.1、四个 Tokio worker、release 构建。程序只连接它自己在 127.0.0.1 上创建的临时监听端口，不需要单独启动服务。请保留 Cargo.lock，避免 Cargo 自动选到已修复的 h2。

```sh
cd examples/h2-shutdown-race/rust
cargo run --release --locked -- 5000 get
cargo run --release --locked -- 5000 drained
cargo run --release --locked -- 5000 connect
```

5000 是**每个客户端**的连接数。第一条命令运行 10,000 条连接。每轮分别运行两个客户端，奇数轮先旧后新，偶数轮先新后旧。每次只测试一条连接。每个进程通常复用一个 runtime；任一观测超时或出错，就销毁该 runtime，释放遗留任务与连接，然后开始下一条。演示不依赖请求洪峰、故障注入或对库内部的时序控制。小样本很可能看不到超时。

| 模式 | 同一条 H2 连接上的应用操作 | 业务完成条件 |
|---|---|---|
| get | 依次发出两个 GET，收到每份响应头后把响应体交给独立 Tokio 任务，交出第二份后立即释放公共 SendRequest | 两份响应体都读完，内容均为 ping |
| drained | 同样两个 GET，每份响应体都在当前任务内读完，之后才继续或释放 SendRequest | 两份响应体均已校验 |
| connect | 依次开两个 CONNECT 隧道，每个交给任务做一次双向回显，交出第二个后释放 SendRequest | 两个任务都收到完整 ping 并释放隧道 |

两套客户端的服务端都使用 h2 0.4.13，走本地明文 HTTP/2，使用相同的 Tokio runtime。没有连接池，也没有配置周期性 H2 PING。旧版使用 Hyper 0.14 的公开握手、请求与响应体 API，新版使用 Hyper 1.8 的 HTTP/2 握手与 Body API，hyper-util 0.1.19 提供 Tokio I/O 和 executor 适配。所有版本都可以从锁文件查询。[运行代码](src/main.rs) · [版本锁文件](Cargo.lock)

## 一条超时记录意味着什么

业务成功返回后，三个观察点共享一个从该时刻起算的一秒截止时间。

| 字段 | 如何观测 | true 的含义 |
|---|---|---|
| tcp_dropped | 包住客户端 TcpStream 的结构体按字段声明顺序释放 socket 和 oneshot 发送端 | 已执行客户端 socket 对象的析构 |
| peer_ended | 等待本地服务端的 H2 accept 循环正常结束 | 对端的 H2 连接任务已正常退出 |
| dispatch_ended | 等待 Hyper 低层握手返回的公共 Connection future 正常完成 | 公共分发任务已退出，底层协议任务可能仍持有 socket |

每条异常写入 stderr，包含轮次、客户端和三个观察值。stdout 的 local_only_timeout、peer_only_timeout、both_timeout 按两个端点的超时互斥计数；dispatch_timeouts 单独计数，可能与前三项重叠。业务阶段超过五秒或发生协议/任务错误计入 errors。程序遇到这类错误最终返回非零，捕获到预期观察的关闭超时则在汇总中报告。TCP 对象析构不能区分具体 HTTP/2 终止帧，程序也没有对内核 TCP 状态采样。一秒后实验主动清理资源，因此无法从这些记录推算连接还能存活多久。

## 分别改变 Hyper 与 h2

| 构建 | 新客户端相对正式发布版的唯一源码改动 | 所检验的解释 |
|---|---|---|
| stock | 无 | 两个正式发布组合在相同应用操作下的表现 |
| h2-956 | 在 h2 0.4.13 将现有的存活快照移到关闭检查之前 | 上游修复的快照顺序是否影响关闭超时 |
| hyper-repoll | 保持 h2 0.4.13 原样，只在 Hyper 1.8.1 首次消费内部释放通知后主动再 poll 一次连接 | 旧驱动在这一分支多做的那次检查是否有实际作用 |

h2-956 也替换同一可执行文件中服务端链接的 h2 0.4.13，补丁仅修改 h2 客户端 Connection 的 Future 实现。旧客户端仍使用 h2 0.3.26。hyper-repoll 是实验修改，补回的是这个分支的一次 poll，其他 Hyper 0.14 行为没有移植。[h2 上游修复](https://github.com/hyperium/h2/commit/e43124bb5579bae0306d4a8f70dc127a640534c4) · [两个对照补丁](controls)

旧版 Hyper 的 select 先尝试推进连接。在释放通知先完成的分支，旧版接着执行 conn.await，在本轮调用中立即再次尝试推进连接。新版 Hyper 成功读取同一通知后释放 cancel_tx，然后返回 Pending。此时如果底层 h2 刚好漏掉最后一次唤醒，且没有新的 I/O 或其他事件，新版可能一直等到外部事件来临才会再查一次。**这解释了为什么同一次底层漏唤醒在两版中可能产生不同的可见结果。** 这个实验没有在依赖内部记录每次 poll 和引用计数，因此从端点超时记录无法反推出最后引用具体落在哪两行之间。[Hyper 0.14.30](https://github.com/hyperium/hyper/blob/618a18580ae14776c05ab6789a82b5c43281fe8b/src/proto/h2/client.rs#L185-L202) · [Hyper 1.8.1](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/client.rs#L330-L354) · [h2 0.4.13](https://github.com/hyperium/h2/blob/2aeb81fdb5f1d96ee035266186f94fa2927616c7/src/client.rs#L1438-L1452)

## 重建两个实验对照

在本目录下运行。脚本要求 bash、jq 和 patch。它从 Cargo 为锁文件下载的源码中复制指定的 crate 到新目录，应用一个补丁，然后在副本中构建，可检查副本的 Cargo.lock。本次两个实验锁文件与原件的差异均只有被替换 crate 的 registry 来源和校验和。输出目录必须尚未存在。

```sh
work=$(mktemp -d)
bash controls/build.sh h2-956 "$work/h2-956"
bash controls/build.sh hyper-repoll "$work/hyper-repoll"
"$work/h2-956/target/release/hyper-close-comparison" 5000 get
"$work/hyper-repoll/target/release/hyper-close-comparison" 5000 get
```

两个对照程序的输出均保留原版本号。记录时应附上构建名。独立验证阶段的每批都用新进程执行 stock、h2-956、hyper-repoll，起始构建按批次轮换，详见[原始输出](results.txt)。
