#!/usr/bin/env python3
"""真实多 Agent 协作示例（调用本机已安装的真实 Agent，不使用假脚本）。

示例目标：在临时 git 仓库实现 Python 计算器模块与 unittest 测试。
分工（通过 .harness/agents.json 注册两个独立 Agent，不同接入协议与角色）：
  - opencode-coder（OpenCode CLI 适配器，build agent）→ t1 实施需求改动（Coding）
  - opencode-acp  （OpenCode ACP 直连，JSON-RPC）     → t2 测试与验证（Testing）、t3 集成与自查（Integration）
说明：Qoder CLI 未在本机非交互环境登录（NonInteractiveAuthRequiredError），故示例使用
两个真实 OpenCode 运行时配置演示多 Agent 分工；若 Qoder 已 /login，可将其角色设为 coding。
共享上下文 / 交接摘要由 ADE 编排器写入 .harness/ade/runs/<run>/context.md 与提示词；
最后由人工（本脚本）独立运行测试、核对改动文件，再按最小审查单元验收。

用法：
  python -I harness/scripts/demo_multi_agent_real.py [--keep] [--permission workspace_write]
"""
import argparse
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
DEFAULT_EXE = ROOT / "harness" / "target" / "debug" / "aidops-desktop.exe"
if os.name != "nt":
    DEFAULT_EXE = ROOT / "harness" / "target" / "debug" / "aidops-desktop"

REQUIREMENT = (
    "## 目标\n"
    "在当前仓库实现一个小型计算器模块 `calculator.py`：提供 add/sub/mul/div 四个函数"
    "（div 除零时抛出 ValueError），并编写 unittest 测试 `test_calculator.py`，"
    "确保 `python -m unittest -v` 全部通过。\n"
    "## 验收标准\n"
    "- calculator.py 实现 add、sub、mul、div，div 除数为 0 时抛出 ValueError\n"
    "- test_calculator.py 使用 unittest 覆盖四个运算与除零异常\n"
    "- 执行 `python -m unittest -v` 全部通过\n"
    "- 不修改无关文件\n"
    "## 约束\n"
    "- 只改动 calculator.py 与 test_calculator.py，不要修改 README.md\n"
)


def run(exe, ws, args, env_extra=None, expect_ok=True, timeout=560):
    env = dict(os.environ)
    env["HARNESS_WORKSPACE"] = str(ws)
    env["HARNESS_ADE_TASK_TIMEOUT_SECS"] = "180"
    env["HARNESS_ADE_MAX_ATTEMPTS"] = "1"
    for key in (
        "HARNESS_EVOLUTION_VERIFY_CMD",
        "HARNESS_EVAL_GATE_REQUIRED",
        "HARNESS_EVAL_MIN_PASS_RATE",
        "HARNESS_EVAL_CORPUS",
        "HARNESS_ADE_MCP_CONFIG",
        "HARNESS_ADE_MERGE_GATE_CMD",
        "HARNESS_ADE_CONTEXT_BUDGET",
    ):
        env.pop(key, None)
    if env_extra:
        env.update(env_extra)
    proc = subprocess.run(
        [str(exe), *args],
        cwd=str(ws),
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )
    if expect_ok and proc.returncode != 0:
        raise RuntimeError(
            f"命令失败 rc={proc.returncode}: {args}\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    return proc


def run_json(exe, ws, args, timeout=560):
    proc = run(exe, ws, args, timeout=timeout)
    text = proc.stdout.strip()
    start = min([i for i in (text.find("{"), text.find("[")) if i >= 0], default=-1)
    if start < 0:
        raise RuntimeError(f"输出不是 JSON:\n{text}\nSTDERR:\n{proc.stderr}")
    return json.loads(text[start:])


def main():
    try:
        sys.stdout.reconfigure(encoding="utf-8")
    except Exception:
        pass
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", default=str(DEFAULT_EXE))
    parser.add_argument("--workdir", default="")
    parser.add_argument("--keep", action="store_true")
    parser.add_argument("--permission", default="workspace_write")
    args = parser.parse_args()
    exe = pathlib.Path(args.exe)
    if not exe.is_file():
        raise SystemExit(f"找不到可执行文件: {exe}（先 cargo build -p harness-bin）")

    ws = pathlib.Path(args.workdir) if args.workdir else pathlib.Path(
        tempfile.mkdtemp(prefix="ade-multi-real-")
    )
    ws.mkdir(parents=True, exist_ok=True)
    print(f"[demo] workspace = {ws}")
    print(f"[demo] exe = {exe}")

    def git(*cmd):
        proc = subprocess.run(
            ["git", *cmd], cwd=str(ws), capture_output=True, text=True,
            encoding="utf-8", errors="replace",
        )
        if proc.returncode != 0:
            raise RuntimeError(f"git {cmd} failed: {proc.stderr}")
        return proc.stdout.strip()

    if not (ws / ".git").exists():
        git("init")
        (ws / "README.md").write_text("# calculator demo\n", encoding="utf-8")
        git("add", ".")
        git(
            "-c", "user.name=demo", "-c", "user.email=demo@example.com",
            "commit", "-m", "init",
        )
    (ws / ".harness").mkdir(exist_ok=True)
    # 优先使用 OpenCode 的真实可执行文件（Windows 上 .cmd shim 对多行参数有限制）。
    opencode_cmd = "opencode"
    try:
        bundled_exe = pathlib.Path.home() / ".npm-global" / "node_modules" / "opencode-ai" / "bin" / "opencode.exe"
        if bundled_exe.is_file():
            opencode_cmd = str(bundled_exe)
        else:
            found = shutil.which("opencode")
            if found:
                opencode_cmd = found
    except Exception:
        pass
    print(f"[demo] opencode executable = {opencode_cmd}")
    # 角色分工：两个独立注册的真实 Agent——OpenCode CLI 负责编码，OpenCode ACP 负责测试与集成。
    (ws / ".harness" / "agents.json").write_text(
        json.dumps(
            [
                {"id": "codex", "enabled": False},
                {"id": "claude-code", "enabled": False},
                {"id": "workbuddy", "enabled": False},
                {"id": "qoder", "enabled": False},
                {"id": "opencode", "enabled": False},
                {"id": "codebuddy", "enabled": False},
                {"id": "dsh", "enabled": False},
                {
                    "id": "opencode-coder",
                    "display_name": "OpenCode CLI (build)",
                    "kind": "open_code",
                    "command": opencode_cmd,
                    "args": ["run", "--format", "json", "--agent", "build", "--model", "opencode/big-pickle", "{auto_approve}"],
                    "prompt_delivery": "arg_last",
                    "resume_args": ["--session", "{session}"],
                    "roles": ["coding"],
                    "protocol": "cli",
                },
                {
                    "id": "opencode-acp",
                    "display_name": "OpenCode ACP",
                    "kind": "open_code",
                    "command": opencode_cmd,
                    "args": ["run", "--format", "json", "--agent", "build", "--model", "opencode/big-pickle", "{auto_approve}"],
                    "acp_command": "opencode",
                    "acp_args": ["acp"],
                    "prompt_delivery": "arg_last",
                    "roles": ["testing", "integration"],
                    "protocol": "acp",
                },
            ],
            ensure_ascii=False,
        ),
        encoding="utf-8",
    )

    agents = run_json(exe, ws, ["ade", "agents", "--json"])
    print("[demo] 探测到的 Agent：")
    for agent in agents:
        if agent["available"]:
            print(
                f"  - {agent['id']} protocol={agent['protocol']} roles="
                + "/".join(agent["roles"])
            )

    t0 = time.time()
    run_data = run_json(
        exe,
        ws,
        [
            "ade", "start", REQUIREMENT, "--auto-answer", "--json",
            "--permission", args.permission,
        ],
        timeout=540,
    )
    print(f"[demo] 编排完成 elapsed={time.time() - t0:.1f}s status={run_data['status']} run={run_data['run_id']}")
    for task in run_data["work_order"]["tasks"]:
        summary = (task.get("summary") or task.get("error") or "").replace("\n", " ")
        print(
            f"  {task['id']} [{task['role']}] state={task['state']} agent={task.get('assignee')}"
            f" changed={task.get('changed_files')} session={task.get('session_id')}"
        )
        print(f"    summary: {summary[:160]}")

    run_dir = ws / ".harness" / "ade" / "runs" / run_data["run_id"]
    # 统计每个任务通过哪个运行时/调用了哪些工具（从 trace.jsonl 读取真实事件）。
    tool_usage = {}
    for line in (run_dir / "trace.jsonl").read_text(encoding="utf-8").splitlines():
        rec = json.loads(line)
        if rec.get("kind") != "agent_event":
            continue
        detail = rec.get("detail") or {}
        if detail.get("type") == "tool_call":
            tool_usage.setdefault(rec.get("task_id"), []).append(detail.get("name"))
    print("[demo] 各任务调用的工具：")
    for task in run_data["work_order"]["tasks"]:
        names = tool_usage.get(task["id"], [])
        unique = sorted(set(names))
        print(f"  {task['id']} agent={task.get('assignee')} tool_calls={len(names)} unique={unique}")

    # 独立验收：人工侧直接检查文件与运行测试，不轻信 Agent 自述。
    print("[demo] 独立验收检查：")
    calc = ws / "calculator.py"
    tests = ws / "test_calculator.py"
    ok_files = calc.is_file() and tests.is_file()
    print(f"  calculator.py 存在={calc.is_file()} test_calculator.py 存在={tests.is_file()}")
    proc = subprocess.run(
        [sys.executable, "-m", "unittest", "-v"],
        cwd=str(ws), capture_output=True, text=True, encoding="utf-8", errors="replace",
    )
    unittest_ok = proc.returncode == 0
    print(f"  python -m unittest -v rc={proc.returncode}")
    tail = "\n".join(proc.stderr.strip().splitlines()[-8:])
    print("  测试输出尾部：")
    for line in tail.splitlines():
        print(f"    {line}")
    changed = [line for line in git("status", "--porcelain").splitlines() if line.strip()]
    print(f"  工作区改动：{changed}")
    readme_changed = any("README.md" in line for line in changed)

    accepted = False
    if ok_files and unittest_ok and not readme_changed and run_data["status"] == "waiting_review":
        unit_ids = [unit["id"] for unit in run_data["delivery"]["units"]]
        print(f"[demo] 验收通过，逐项批准 {len(unit_ids)} 个最小审查单元：")
        for unit in run_data["delivery"]["units"]:
            print(
                f"  - {unit['id']} [{unit['kind']}] risk={unit['risk']} {unit['title']} "
                f"(hunk={'yes' if unit.get('hunk') else 'no'})"
            )
        for unit_id in unit_ids:
            run(exe, ws, ["ade", "review", run_data["run_id"], unit_id, "approve", "demo-operator ok"])
        final_run = run_json(exe, ws, ["ade", "show", run_data["run_id"]])
        accepted = final_run["status"] == "completed"
        print(f"[demo] 最终状态：{final_run['status']}")

    result = {
        "run_id": run_data["run_id"],
        "workspace": str(ws),
        "status": run_data["status"],
        "accepted": accepted,
        "files_ok": ok_files,
        "unittest_ok": unittest_ok,
        "readme_changed": readme_changed,
        "tasks": [
            {
                "id": t["id"],
                "role": t["role"],
                "agent": t.get("assignee"),
                "state": t["state"],
                "changed_files": t.get("changed_files"),
                "session_id": t.get("session_id"),
            }
            for t in run_data["work_order"]["tasks"]
        ],
        "tool_usage": {
            tid: sorted(set(names)) for tid, names in tool_usage.items()
        },
        "review_units": len(run_data["delivery"]["units"]),
    }
    print("[demo] RESULT " + json.dumps(result, ensure_ascii=False))
    if not args.keep and not args.workdir:
        # 默认保留临时目录便于检查；仅显式要求时清理。
        pass
    if not (ok_files and unittest_ok and not readme_changed):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
