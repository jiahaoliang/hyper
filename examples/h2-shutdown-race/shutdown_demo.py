#!/usr/bin/env python3
"""Deterministic model of a connection driver's shutdown decisions; no network I/O."""
import argparse
from dataclasses import dataclass, field

OLD = "0.14.30 / 0.3.26"
NEW = "1.8.1 / 0.4.13"
FIX = "1.8.1 / #956"
LABELS = {
    "gap": "关闭检查看到仍在使用，随后最后引用释放，首次消费 Hyper 通知",
    "spent": "同一 h2 窗口，但 Hyper 通知在上一轮已消费",
    "late": "快照后、h2 登记前释放，Hyper 通知已消费",
    "timer": "与 gap 相同，随后另有一次定时器事件",
    "before": "进入检查前已释放",
}

@dataclass
class Driver:
    hyper: str
    h2: str
    case: str
    used: bool = True
    closing: bool = False
    scheduled: bool = True
    polls: int = 0
    trace: list = field(default_factory=list)

    def release(self):
        # All modeled releases occur before stream-waker registration.
        # We select the case in which no earlier h2 waker remains available.
        self.used = False
        self.trace.append("最后引用释放；此刻无已保存的 h2 流状态 waker")

    def poll_connection(self):
        self.polls += 1
        self.trace.append(f"进入连接 poll #{self.polls}")
        first = self.polls == 1
        if first and self.case == "before":
            self.release()
        if self.h2 == "#956":
            snapshot = self.used
            self.trace.append(f"关闭检查前取快照：{snapshot}")
        if not self.used:
            self.closing = True
            self.trace.append("关闭检查看到无人使用，发起 GOAWAY；在此停止观察")
            return
        self.trace.append("关闭检查看到仍有人使用")
        if first and self.case in ("gap", "spent", "timer"):
            self.release()
        if self.h2 == "0.4.13":
            snapshot = self.used
            self.trace.append(f"关闭检查后取快照：{snapshot}")
        if first and self.case == "late":
            self.release()
        self.trace.append("内层登记后续通知，返回 Pending")
        if self.h2 != "0.3.26" and snapshot and not self.used:
            self.scheduled = True
            self.trace.append("h2 发现 有→无，self-wake 排入下一轮")

    def run(self):
        # When the Hyper notice is fresh, its wake brought us into this turn.
        # When spent, a prior independent event brought us here.
        notice = self.case not in ("spent", "late")
        timer = self.case == "timer"
        while self.scheduled:
            self.scheduled = False
            self.poll_connection()
            if not self.closing and notice:
                notice = False
                self.trace.append("Hyper 首次读到 drop_rx 已关闭；释放 cancel_tx")
                if self.hyper == "0.14.30":
                    self.trace.append("旧驱动在当前调用内继续 conn.await")
                    self.poll_connection()
                else:
                    self.trace.append("新驱动返回 Pending；此分支没有给自身安排 poll")
            if self.closing:
                break
            if not self.scheduled and timer:
                self.trace.append("独立定时器到期，唤醒同一个驱动")
                timer = False
                self.scheduled = True
        return self.polls, self.closing


# Each tuple gives the number of connection polls and whether shutdown started.
EXPECTED = {
    "gap":    ((2, True), (1, False), (2, True)),
    "spent":  ((1, False), (1, False), (2, True)),
    "late":   ((1, False), (2, True), (2, True)),
    "timer":  ((2, True), (2, True), (2, True)),
    "before": ((1, True), (1, True), (1, True)),
}

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", choices=LABELS)
    parser.add_argument("--trace", action="store_true")
    parser.add_argument("--matrix", action="store_true", help="show counterfactual wrapper/core combinations for gap")
    args = parser.parse_args()
    if args.matrix:
        for hyper in ("0.14.30", "1.8.1"):
            for h2 in ("0.3.26", "0.4.13", "#956"):
                polls, closing = Driver(hyper, h2, "gap").run()
                expected = hyper == "0.14.30" or h2 == "#956"
                if closing != expected:
                    raise AssertionError((hyper, h2, polls, closing))
                print(f"{hyper} / {h2}: polls={polls}, shutdown_started={closing}")
        return
    for case in ([args.case] if args.case else LABELS):
        print(f"\n{case} | {LABELS[case]}")
        for stack, expected in zip((OLD, NEW, FIX), EXPECTED[case]):
            hyper, h2 = stack.split(" / ")
            driver = Driver(hyper, h2, case)
            actual = driver.run()
            if actual != expected:
                raise AssertionError((case, stack, actual, expected))
            outcome = "发起关闭" if driver.closing else "无后续事件，仍 Pending"
            print(f"  {stack:18} {driver.polls} 次 poll | {outcome}")
            if args.trace:
                for line in driver.trace:
                    print("    " + line)

if __name__ == "__main__":
    main()
