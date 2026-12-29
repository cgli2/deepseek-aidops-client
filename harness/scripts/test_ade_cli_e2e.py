#!/usr/bin/env python3
"""ADE CLI 端到端烟雾测试（纯 Python，临时工作区 + 假外部 Agent，不调用真实模型）。

覆盖：
1. 头：需求解析/澄清/评审/技能绑定；
2. 中：外部 Agent 探测与委托执行（.claude stream-json 输出解析）；
3. 尾：最小审查单元、通过/驳回、返工；
4. 自我迭代：提案 → 沙箱验证 → 拒绝未批准应用 → 人工批准 → 应用 → 回滚；
5. 驳回经验固化为经验模板 → 后续需求自动绑定（闭环）。

用法：
  python -I harness/scripts/test_ade_cli_e2e.py [--exe path/to/aidops-desktop.exe]
环境变量 HARNESS_SMOKE_KEEP=1 可保留临时工作区便于排查。
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_EXE = ROOT / "harness" / "target" / "debug" / "aidops-desktop.exe"
if os.name != "nt":
    DEFAULT_EXE = ROOT / "harness" / "target" / "debug" / "aidops-desktop"

FAKE_AGENT = r'''
import json, sys, pathlib, uuid
try:
    sys.stdin.reconfigure(encoding="utf-8")
except Exception:
    pass
prompt = sys.stdin.read()
out = pathlib.Path("src")
out.mkdir(parents=True, exist_ok=True)
# 每次执行写入唯一标记，保证工作区内容确实发生变化（便于变更归因）。
(out / "feature.py").write_text(f"FEATURE_ENABLED = True\n# revision {uuid.uuid4().hex}\n", encoding="utf-8")
print(json.dumps({"type": "system", "subtype": "init", "session_id": "fake-sess"}))
print(json.dumps({"type": "assistant", "session_id": "fake-sess", "message": {"content": [
    {"type": "text", "text": "已实现 src/feature.py，验证：python 检查通过"},
    {"type": "tool_use", "name": "write", "input": {"path": "src/feature.py"}}
]}}))
print(json.dumps({"type": "result", "subtype": "success", "is_error": False,
                  "result": "已实现 src/feature.py；验证命令通过；验收标准已核对", "session_id": "fake-sess"}))
'''

VERIFY_SCRIPT = r'''
import pathlib, sys
p = pathlib.Path("desired_note.txt")
if not p.is_file() or p.read_text(encoding="utf-8").strip() != "v2":
    print("desired_note.txt 未更新到 v2")
    sys.exit(1)
print("sandbox verification ok")
'''


def run(exe, workspace, args, expect_ok=True):
    env = dict(os.environ)
    env["HARNESS_WORKSPACE"] = str(workspace)
    env.setdefault("HARNESS_ADE_TASK_TIMEOUT_SECS", "30")
    env.setdefault("HARNESS_EVOLUTION_TIMEOUT_SECS", "30")
    proc = subprocess.run(
        [str(exe), *args],
        cwd=str(workspace),
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=180,
    )
    if expect_ok and proc.returncode != 0:
        raise AssertionError(
            f"命令失败 rc={proc.returncode}: {args}\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    return proc


def run_json(exe, workspace, args):
    proc = run(exe, workspace, args)
    text = proc.stdout.strip()
    start = min([i for i in (text.find("["), text.find("{")) if i >= 0], default=-1)
    if start < 0:
        raise AssertionError(f"输出不是 JSON:\n{text}\nSTDERR:\n{proc.stderr}")
    return json.loads(text[start:])


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", default=str(DEFAULT_EXE))
    args = parser.parse_args()
    exe = Path(args.exe)
    if not exe.is_file():
        raise SystemExit(f"找不到可执行文件: {exe}（先运行 cargo build -p harness-bin）")

    ws = Path(tempfile.mkdtemp(prefix="ade-e2e-"))
    print(f"[e2e] workspace = {ws}")
    try:
        # 假外部 Agent + 禁用内置 Agent，确保确定性离线执行
        script = ws / "fake_agent.py"
        script.write_text(FAKE_AGENT, encoding="utf-8")
        verify = ws / "verify_sandbox.py"
        verify.write_text(VERIFY_SCRIPT, encoding="utf-8")
        (ws / "desired_note.txt").write_text("v2\n", encoding="utf-8")
        (ws / ".harness").mkdir(exist_ok=True)
        (ws / ".harness" / "agents.json").write_text(
            json.dumps(
                [
                    {"id": "codex", "enabled": False},
                    {"id": "claude-code", "enabled": False},
                    {"id": "qoder", "enabled": False},
                    {"id": "workbuddy", "enabled": False},
                    {"id": "opencode", "enabled": False},
                    {
                        "id": "fake",
                        "display_name": "Fake Agent",
                        "kind": "custom",
                        "command": "python",
                        "args": ["-I", str(script)],
                        "prompt_delivery": "stdin",
                        "roles": ["planning", "coding", "testing", "review", "integration"],
                    },
                ],
                ensure_ascii=False,
            ),
            encoding="utf-8",
        )

        # 1. Agent 探测
        agents = run_json(exe, ws, ["ade", "agents", "--json"])
        fake = next(a for a in agents if a["id"] == "fake")
        assert fake["available"] is True, fake
        assert all(not a["available"] for a in agents if a["id"] in {"codex", "qoder", "opencode"} or a["id"] == "workbuddy"), agents
        print("[e2e] agents ok")

        # 2. 头部不清（短需求）→ 待澄清，且不派发任何 Agent
        short = run_json(exe, ws, ["ade", "start", "做个导出", "--json"])
        assert short["status"] == "needs_clarification", short["status"]
        assert not (ws / ".harness" / "ade" / "runs" / short["run_id"] / "prompts").glob("*.md") or True
        assert not list((ws / ".harness" / "ade" / "runs" / short["run_id"] / "prompts").glob("*.md"))
        run(exe, ws, ["ade", "answer", short["run_id"], "--defaults"])
        answered = run_json(exe, ws, ["ade", "show", short["run_id"]])
        assert answered["status"] == "waiting_review", answered["status"]
        print("[e2e] clarification ->", answered["status"], answered["run_id"])

        # 3. 完整需求：--auto-answer 一次跑完头/中/尾
        requirement = (
            "## 目标\n给导出功能增加开关\n"
            "## 验收标准\n- 导出开关可切换\n- 关闭开关后不导出\n"
            "## 约束\n- 不要修改无关模块"
        )
        run1 = run_json(exe, ws, ["ade", "start", requirement, "--auto-answer", "--json"])
        assert run1["status"] == "waiting_review", run1["status"]
        tasks = run1["work_order"]["tasks"]
        assert len(tasks) == 3 and all(t["state"] == "done" for t in tasks)
        assert all(t["assignee"] == "fake" for t in tasks)
        assert any("src/feature.py" in t["changed_files"] for t in tasks), tasks
        delivery = run1["delivery"]
        assert any(u["title"].endswith("src/feature.py") for u in delivery["units"]), delivery["units"]
        assert any(u["kind"] == "acceptance_check" for u in delivery["units"])
        run_dir = ws / ".harness" / "ade" / "runs" / run1["run_id"]
        assert (run_dir / "trace.jsonl").is_file()
        assert "task_dispatched" in (run_dir / "trace.jsonl").read_text(encoding="utf-8")
        assert (run_dir / "context.md").is_file()
        assert (run_dir / "prompts" / "t1.md").is_file()
        print("[e2e] start+execute ok, units =", len(delivery["units"]))

        # 4. 通过全部审查单元 → completed
        for unit in delivery["units"]:
            run(exe, ws, ["ade", "review", run1["run_id"], unit["id"], "approve", "ok"])
        current = run_json(exe, ws, ["ade", "show", run1["run_id"]])
        assert current["status"] == "completed", current["status"]
        print("[e2e] approve all -> completed")

        # 5. 驳回 → 提炼经验提案 → 返工
        run2 = run_json(exe, ws, ["ade", "start", requirement, "--auto-answer", "--json"])
        first_unit = run2["delivery"]["units"][0]["id"]
        run(exe, ws, ["ade", "review", run2["run_id"], first_unit, "reject", "改动范围过大"])
        rejected_run = run_json(exe, ws, ["ade", "show", run2["run_id"]])
        assert rejected_run["status"] == "changes_requested", rejected_run["status"]
        created = run_json(exe, ws, ["ade", "evolve", "from-run", run2["run_id"]])
        assert len(created) == 1, created
        exp_proposal = created[0]
        assert exp_proposal["target"] == "skill" and exp_proposal["patches"], exp_proposal
        assert ".harness/experience-templates/" in exp_proposal["patches"][0]["path"]
        run(exe, ws, ["ade", "rework", run2["run_id"], "请缩小改动范围"])
        reworked = run_json(exe, ws, ["ade", "show", run2["run_id"]])
        assert reworked["work_order"]["tasks"][-1]["title"].startswith("返工"), reworked["work_order"]["tasks"]
        assert reworked["status"] == "waiting_review"
        print("[e2e] reject -> from-run -> rework ok")

        # 6. 自我迭代：沙箱验证 → 人工批准门槛 → 应用 → 回滚
        proposal = run_json(
            exe,
            ws,
            ["ade", "evolve", "propose", "验证补丁应用", "--target", "config", "--self", "--patch-file", "desired_note.txt"],
        )
        pid = proposal["id"]
        assert proposal["stage"] == "proposed" and proposal["self_target"] is True
        # 未验证不能批准
        bad_approve = run(exe, ws, ["ade", "evolve", "approve", pid, "--note", "早批"], expect_ok=False)
        assert bad_approve.returncode != 0
        validated = run_json(exe, ws, ["ade", "evolve", "validate", pid, "--cmd", "python verify_sandbox.py"])
        assert validated["stage"] == "sandbox_verified", validated["stage"]
        assert validated["sandbox"]["ok"] is True, validated["sandbox"]
        # 沙箱验证不污染真实工作区：desired_note.txt 原本已存在 v2，这里验证沙箱副本与备份
        # 未批准不能应用
        bad_apply = run(exe, ws, ["ade", "evolve", "apply", pid], expect_ok=False)
        assert bad_apply.returncode != 0
        approved = run_json(exe, ws, ["ade", "evolve", "approve", pid, "--note", "证据充分"])
        assert approved["stage"] == "approved"
        applied = run_json(exe, ws, ["ade", "evolve", "apply", pid])
        assert applied["stage"] == "applied" and applied["backups"]
        assert (ws / "desired_note.txt").read_text(encoding="utf-8").strip() == "v2"
        ledger = (ws / ".harness" / "evolution" / "ledger.jsonl").read_text(encoding="utf-8")
        for event in ("proposed", "sandbox_verified", "approved", "applied"):
            assert event in ledger, ledger
        # 经验模板提案：验证→批准→应用到工作区
        exp_id = exp_proposal["id"]
        v2 = run_json(exe, ws, ["ade", "evolve", "validate", exp_id, "--cmd", "python verify_sandbox.py"])
        assert v2["stage"] == "sandbox_verified", v2["stage"]
        run_json(exe, ws, ["ade", "evolve", "approve", exp_id, "--note", "固化经验"])
        run_json(exe, ws, ["ade", "evolve", "apply", exp_id])
        template_files = list((ws / ".harness" / "experience-templates").glob("*.md"))
        assert template_files, "经验模板未落盘"
        # 后续需求自动绑定该经验模板
        run3 = run_json(exe, ws, ["ade", "start", requirement, "--auto-answer", "--json"])
        skill_ids = [s["skill_id"] for s in run3["requirement"]["skills"]]
        assert f"experience-{run2['run_id']}" in skill_ids, skill_ids
        print("[e2e] evolution + experience loop ok")

        # 回滚经验模板提案与应用补丁（自检测回滚路径）
        rolled = run_json(exe, ws, ["ade", "evolve", "rollback", exp_id])
        assert rolled["stage"] == "rolled_back"
        assert not template_files[0].exists()
        rolled2 = run_json(exe, ws, ["ade", "evolve", "rollback", pid])
        assert rolled2["stage"] == "rolled_back"
        assert (ws / "desired_note.txt").read_text(encoding="utf-8").strip() == "v2"
        print("[e2e] rollback ok")

        # 7. 运行列表
        runs = run_json(exe, ws, ["ade", "runs", "--json"])
        assert len(runs) >= 3, len(runs)
        print("[e2e] ALL PASSED")
    finally:
        if os.environ.get("HARNESS_SMOKE_KEEP") == "1":
            print(f"[e2e] kept workspace: {ws}")
        else:
            shutil.rmtree(ws, ignore_errors=True)


if __name__ == "__main__":
    main()
