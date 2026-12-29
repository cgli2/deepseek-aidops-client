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
import json, os, sys, pathlib, uuid
try:
    sys.stdin.reconfigure(encoding="utf-8")
except Exception:
    pass
prompt = sys.stdin.read()
log_path = os.environ.get("FAKE_LOG")
if log_path:
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(json.dumps({"event": "cli_call", "argv": sys.argv[1:]}, ensure_ascii=False) + "\n")
out = pathlib.Path("src")
out.mkdir(parents=True, exist_ok=True)
(out / "feature.py").write_text(f"FEATURE_ENABLED = True\n# revision {uuid.uuid4().hex}\n", encoding="utf-8")
print(json.dumps({"type": "system", "subtype": "init", "session_id": "fake-sess"}))
print(json.dumps({"type": "assistant", "session_id": "fake-sess", "message": {"content": [
    {"type": "text", "text": "已实现 src/feature.py，验证：python 检查通过"},
    {"type": "tool_use", "name": "write", "input": {"path": "src/feature.py"}}
]}}))
print(json.dumps({"type": "result", "subtype": "success", "is_error": False,
                  "result": "已实现 src/feature.py；验证命令通过；验收标准已核对", "session_id": "fake-sess"}))
'''

FAKE_ACP_AGENT = r'''
import json, os, sys, pathlib
log_path = os.environ.get("FAKE_LOG")

def log(entry):
    if log_path:
        with open(log_path, "a", encoding="utf-8") as f:
            f.write(json.dumps(entry, ensure_ascii=False) + "\n")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

pending = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        msg = json.loads(raw)
    except Exception:
        continue
    if "method" not in msg and pending and msg.get("id") == pending.get("perm_id"):
        outcome = (msg.get("result") or {}).get("outcome") or {}
        allowed = outcome.get("outcome") == "selected"
        log({"event": "acp_permission_response", "outcome": outcome, "allowed": allowed})
        if allowed:
            out = pathlib.Path("src")
            out.mkdir(parents=True, exist_ok=True)
            (out / "acp_feature.py").write_text("ACP_FEATURE = True\n", encoding="utf-8")
        send({"jsonrpc": "2.0", "id": pending["prompt_id"], "result": {"stopReason": "end_turn"}})
        pending = None
        continue
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}})
    elif method == "session/new":
        log({"event": "acp_session_new"})
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": "acp-sess-1"}})
    elif method == "session/load":
        sid = (msg.get("params") or {}).get("sessionId", "acp-sess-1")
        log({"event": "acp_session_load", "sid": sid})
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": sid}})
    elif method == "session/prompt":
        params = msg.get("params") or {}
        sid = params.get("sessionId", "")
        log({"event": "acp_prompt", "sid": sid})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": sid,
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ACP 已实现并验证"}}
        }})
        perm_id = "perm-" + str(mid)
        pending = {"perm_id": perm_id, "prompt_id": mid, "sid": sid}
        send({"jsonrpc": "2.0", "id": perm_id, "method": "session/request_permission", "params": {
            "sessionId": sid,
            "toolCall": {"toolCallId": "tc-1", "title": "write_file"},
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
            ]
        }})
'''

FAKE_MCP_SERVER = r'''
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {"resources": {}},
            "serverInfo": {"name": "fake-mcp", "version": "1.0"}
        }})
    elif method == "notifications/initialized":
        pass
    elif method == "resources/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"resources": [
            {"uri": "mem://docs/guide", "name": "交付指南", "mimeType": "text/plain"},
            {"uri": "mem://docs/other", "name": "其他文档", "mimeType": "text/plain"},
            {"uri": "file:///ignored.txt", "name": "应被过滤", "mimeType": "text/plain"}
        ]}})
    elif method == "resources/read":
        uri = (msg.get("params") or {}).get("uri", "")
        send({"jsonrpc": "2.0", "id": mid, "result": {"contents": [{
            "uri": uri,
            "mimeType": "text/plain",
            "text": "MCP_GUIDE: 导出功能必须验证开关切换与关闭后不导出。 URI=" + uri
        }]}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "unknown method"}})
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
    for key in (
        "HARNESS_EVOLUTION_VERIFY_CMD",
        "HARNESS_EVAL_GATE_REQUIRED",
        "HARNESS_EVAL_MIN_PASS_RATE",
        "HARNESS_EVAL_CORPUS",
        "HARNESS_ADE_MERGE_GATE_CMD",
    ):
        env.pop(key, None)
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
                    {"id": "codebuddy", "enabled": False},
                    {"id": "dsh", "enabled": False},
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
        assert all(
            not a["available"]
            for a in agents
            if a["id"] in {"codex", "qoder", "opencode", "workbuddy", "codebuddy", "dsh"}
        ), agents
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
        assert any("src/feature.py" in u["title"] for u in delivery["units"]), delivery["units"]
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

        # 8. monitoring 事故与指标自动接入 EvolutionEngine
        spool = ws / ".harness" / "self-monitor" / "spool" / "turn-e2e"
        spool.mkdir(parents=True, exist_ok=True)
        mon_events = [
            {"event_id": "m1", "schema_version": 1, "seq": 1, "ts_ms": 1000, "session_id": "sess-e2e",
             "class": "Anomaly", "kind": {"RepeatedConclusion": {"fingerprint": "same", "repeat_count": 3}}, "severity": "S2"},
            {"event_id": "m2", "schema_version": 1, "seq": 2, "ts_ms": 1001, "session_id": "sess-e2e",
             "class": "Mitigation", "kind": {"GuardTerminated": {"reason": "no progress loop"}}, "severity": "S1"},
            {"event_id": "m3", "schema_version": 1, "seq": 3, "ts_ms": 1002, "session_id": "sess-e2e",
             "class": "ControlFlow", "kind": {"DeliveryJudged": {"outcome": "PartialDelivery", "criteria": 3, "evidenced": 1}}},
            {"event_id": "m4", "schema_version": 1, "seq": 4, "ts_ms": 1003, "session_id": "sess-e2e",
             "class": "Health", "kind": {"TapOverflow": {"dropped_total": 5}}, "severity": "S0"},
        ]
        (spool / "events-000001.jsonl").write_text(
            "\n".join(json.dumps(e, ensure_ascii=False) for e in mon_events) + "\n", encoding="utf-8"
        )
        ingest = run_json(exe, ws, ["ade", "evolve", "ingest-monitoring", "--json"])
        assert ingest["incidents"] == 1, ingest
        assert ingest["processed_files"] == 1, ingest
        assert len(ingest["sessions"]) == 1 and ingest["sessions"][0]["tap_dropped"] == 5, ingest
        assert len(ingest["created_proposals"]) == 4, ingest
        ingest2 = run_json(exe, ws, ["ade", "evolve", "ingest-monitoring", "--json"])
        assert ingest2["processed_files"] == 0 and not ingest2["created_proposals"], ingest2
        proposals = run_json(exe, ws, ["ade", "evolve", "list", "--json"])
        refs = [p.get("source_ref") for p in proposals]
        assert any(r and "monitoring:incident:sess-e2e#2" in r for r in refs), refs
        print("[e2e] monitoring -> evolution ingest ok")

        # 9. CLI 权限策略透传 + 会话续跑（--resume）
        log_path = ws.parent / (ws.name + "-fake-log.jsonl")
        if log_path.exists():
            log_path.unlink()
        env_log = str(log_path)
        agents_cfg = ws / ".harness" / "agents.json"
        cli_agent = {
            "id": "fake-cli",
            "display_name": "Fake CLI",
            "kind": "custom",
            "command": "python",
            "args": ["-I", str(script), "--permission-mode", "{permission}"],
            "resume_args": ["--resume", "{session}"],
            "prompt_delivery": "stdin",
            "roles": ["planning", "coding", "testing", "review", "integration"],
        }
        builtin_disabled = [
            {"id": name, "enabled": False}
            for name in ["codex", "claude-code", "qoder", "workbuddy", "opencode", "codebuddy", "dsh"]
        ]
        agents_cfg.write_text(json.dumps([*builtin_disabled, cli_agent], ensure_ascii=False), encoding="utf-8")
        old_env = os.environ.get("FAKE_LOG")
        os.environ["FAKE_LOG"] = env_log
        try:
            cli_run = run_json(exe, ws, ["ade", "start", requirement, "--auto-answer", "--permission", "read_only", "--json"])
            assert cli_run["status"] == "waiting_review", cli_run["status"]
            assert all(t["session_id"] == "fake-sess" for t in cli_run["work_order"]["tasks"])
            calls = [json.loads(line) for line in log_path.read_text(encoding="utf-8").splitlines() if line.strip()]
            assert len(calls) == 3, calls
            assert all("--permission-mode" in c["argv"] for c in calls)
            assert all(c["argv"][c["argv"].index("--permission-mode") + 1] == "default" for c in calls), calls

            unit_id = cli_run["delivery"]["units"][0]["id"]
            run(exe, ws, ["ade", "review", cli_run["run_id"], unit_id, "reject", "范围需要缩小"])
            run(exe, ws, ["ade", "rework", cli_run["run_id"], "请缩小范围"])
            calls = [json.loads(line) for line in log_path.read_text(encoding="utf-8").splitlines() if line.strip()]
            assert len(calls) == 4, calls
            assert "--resume" in calls[-1]["argv"], calls[-1]
            assert calls[-1]["argv"][calls[-1]["argv"].index("--resume") + 1] == "fake-sess", calls[-1]
            print("[e2e] cli permission + resume ok")
        finally:
            if old_env is None:
                os.environ.pop("FAKE_LOG", None)
            else:
                os.environ["FAKE_LOG"] = old_env

        # 10. ACP 直连：session/new → prompt → 权限请求放行；返工走 session/load 恢复
        acp_script = ws / "fake_acp_agent.py"
        acp_script.write_text(FAKE_ACP_AGENT, encoding="utf-8")
        acp_agent = {
            "id": "fake-acp",
            "display_name": "Fake ACP",
            "kind": "custom",
            "command": "python",
            "args": ["-I", str(acp_script)],
            "acp_command": "python",
            "acp_args": ["-I", str(acp_script)],
            "prompt_delivery": "stdin",
            "roles": ["planning", "coding", "testing", "review", "integration"],
        }
        agents_cfg.write_text(json.dumps([*builtin_disabled, acp_agent], ensure_ascii=False), encoding="utf-8")
        acp_log = ws.parent / (ws.name + "-acp-log.jsonl")
        if acp_log.exists():
            acp_log.unlink()
        os.environ["FAKE_LOG"] = str(acp_log)
        try:
            agents = run_json(exe, ws, ["ade", "agents", "--json"])
            desc = next(a for a in agents if a["id"] == "fake-acp")
            assert desc["protocol"] == "acp" and desc["available"], desc

            acp_run = run_json(exe, ws, ["ade", "start", requirement, "--auto-answer", "--json"])
            assert acp_run["status"] == "waiting_review", acp_run["status"]
            tasks = acp_run["work_order"]["tasks"]
            assert all(t["state"] == "done" for t in tasks), tasks
            assert all(t["session_id"] == "acp-sess-1" for t in tasks), tasks
            assert any("src/acp_feature.py" in t["changed_files"] for t in tasks), tasks
            events = [json.loads(l) for l in acp_log.read_text(encoding="utf-8").splitlines() if l.strip()]
            methods = [e.get("event") for e in events]
            assert "acp_session_new" in methods and "acp_prompt" in methods, events
            perms = [e for e in events if e.get("event") == "acp_permission_response"]
            assert perms and all(p["allowed"] for p in perms), perms
            assert any((p.get("outcome") or {}).get("optionId") == "allow" for p in perms), perms

            # 返工续跑：session/load acp-sess-1
            acp_unit = acp_run["delivery"]["units"][0]["id"]
            run(exe, ws, ["ade", "review", acp_run["run_id"], acp_unit, "reject", "需要调整"])
            run(exe, ws, ["ade", "rework", acp_run["run_id"], "请调整"])
            events = [json.loads(l) for l in acp_log.read_text(encoding="utf-8").splitlines() if l.strip()]
            loads = [e for e in events if e.get("event") == "acp_session_load"]
            assert loads and loads[-1]["sid"] == "acp-sess-1", events

            # 只读策略：write_file 权限请求被拒绝，不产出文件改动
            ro_run = run_json(exe, ws, ["ade", "start", requirement, "--auto-answer", "--permission", "read_only", "--json"])
            assert ro_run["status"] == "waiting_review", ro_run["status"]
            assert not any("src/acp_feature.py" in t["changed_files"] for t in ro_run["work_order"]["tasks"]), ro_run["work_order"]["tasks"]
            events = [json.loads(l) for l in acp_log.read_text(encoding="utf-8").splitlines() if l.strip()]
            denied = [e for e in events if e.get("event") == "acp_permission_response" and not e["allowed"]]
            assert denied, events[-10:]
            assert all((e.get("outcome") or {}).get("outcome") == "cancelled" for e in denied), denied
            print("[e2e] acp direct + session/load + permission policy ok")
        finally:
            if old_env is None:
                os.environ.pop("FAKE_LOG", None)
            else:
                os.environ["FAKE_LOG"] = old_env
            if acp_log.exists():
                acp_log.unlink()
            if log_path.exists():
                log_path.unlink()

        # 11. 评测语料门禁：CLI eval list/run + 演进沙箱验证自动执行语料
        eval_case = ws / "eval_case.py"
        eval_case.write_text(
            "import pathlib, sys\n"
            "p = pathlib.Path('desired_note.txt')\n"
            "sys.exit(0 if p.is_file() and p.read_text(encoding='utf-8').strip() == 'v2' else 1)\n",
            encoding="utf-8",
        )
        fail_case = ws / "fail_case.py"
        fail_case.write_text("import sys\nsys.exit(1)\n", encoding="utf-8")
        corpus_path = ws / ".harness" / "eval" / "corpus.json"
        corpus_path.parent.mkdir(parents=True, exist_ok=True)
        passing_corpus = {
            "version": 1,
            "description": "e2e eval corpus",
            "cases": [
                {"id": "c1", "title": "desired note v2", "command": "python -I eval_case.py", "timeout_secs": 30, "enabled": True},
                {"id": "c2", "title": "disabled sample", "command": "python -I fail_case.py", "enabled": False},
            ],
        }
        corpus_path.write_text(json.dumps(passing_corpus, ensure_ascii=False), encoding="utf-8")
        listed = run_json(exe, ws, ["ade", "eval", "list", "--json"])
        assert len(listed["cases"]) == 2, listed
        eval_report = run_json(exe, ws, ["ade", "eval", "run", "--json"])
        assert eval_report["ok"] is True, eval_report
        assert eval_report["passed"] == 1 and eval_report["total"] == 1 and eval_report["disabled"] == 1, eval_report

        failing_corpus = {
            "version": 1,
            "description": "failing eval corpus",
            "cases": [
                {"id": "fail", "title": "always fail", "command": "python -I fail_case.py", "timeout_secs": 30, "enabled": True},
            ],
        }
        corpus_path.write_text(json.dumps(failing_corpus, ensure_ascii=False), encoding="utf-8")
        bad_run = run(exe, ws, ["ade", "eval", "run", "--json"], expect_ok=False)
        assert bad_run.returncode != 0, bad_run.stdout
        text = bad_run.stdout.strip()
        start = min(i for i in (text.find("{"), text.find("[")) if i >= 0)
        bad_report = json.loads(text[start:])
        assert bad_report["ok"] is False and bad_report["failed"] == 1, bad_report

        # 演进沙箱验证：不传 --cmd，自动执行评测语料并门禁
        corpus_path.write_text(json.dumps(passing_corpus, ensure_ascii=False), encoding="utf-8")
        eval_proposal = run_json(
            exe, ws, ["ade", "evolve", "propose", "评测语料门禁验证", "--target", "config", "--patch-file", "eval_case.py"]
        )
        validated = run_json(exe, ws, ["ade", "evolve", "validate", eval_proposal["id"]])
        assert validated["stage"] == "sandbox_verified", validated["stage"]
        sandbox = validated["sandbox"]
        assert sandbox["ok"] is True and sandbox["commands"] == [], sandbox
        assert sandbox["eval"]["ok"] is True and sandbox["eval"]["passed"] == 1, sandbox["eval"]

        # 语料失败 → 沙箱验证不通过（停留在 proposed）
        corpus_path.write_text(json.dumps(failing_corpus, ensure_ascii=False), encoding="utf-8")
        fail_proposal = run_json(
            exe, ws, ["ade", "evolve", "propose", "评测语料失败验证", "--target", "config", "--patch-file", "eval_case.py"]
        )
        failed_validation = run_json(exe, ws, ["ade", "evolve", "validate", fail_proposal["id"]])
        assert failed_validation["stage"] == "proposed", failed_validation["stage"]
        fsandbox = failed_validation["sandbox"]
        assert fsandbox["ok"] is False and fsandbox["eval"]["failed"] == 1, fsandbox
        print("[e2e] eval corpus gate ok")

        # 恢复可通过的评测语料，供后续演进验证使用
        corpus_path.write_text(json.dumps(passing_corpus, ensure_ascii=False), encoding="utf-8")

        # 12. 上下文共享：跨运行事实库 + MCP 资源 + 预算裁剪；hunk 级审查单元；trace/facts CLI
        mcp_script = ws / "fake_mcp_server.py"
        mcp_script.write_text(FAKE_MCP_SERVER, encoding="utf-8")
        mcp_cfg = ws / ".harness" / "ade" / "mcp.json"
        mcp_cfg.parent.mkdir(parents=True, exist_ok=True)
        mcp_cfg.write_text(
            json.dumps({
                "servers": [{
                    "name": "docs",
                    "command": "python",
                    "args": ["-I", str(mcp_script)],
                    "resource_filters": ["mem://docs/*"],
                    "max_resources": 4,
                    "timeout_secs": 15,
                }]
            }, ensure_ascii=False),
            encoding="utf-8",
        )
        # 切回可产生全新文件改动的假 CLI Agent，便于验证 hunk 级 diff
        agents_cfg.write_text(
            json.dumps([*builtin_disabled, cli_agent], ensure_ascii=False), encoding="utf-8"
        )
        facts_before = run_json(exe, ws, ["ade", "facts", "--json"])
        assert len(facts_before["facts"]) > 0, facts_before
        ctx_run = run_json(exe, ws, ["ade", "start", requirement, "--auto-answer", "--json"])
        assert ctx_run["status"] == "waiting_review", ctx_run["status"]
        ctx_dir = ws / ".harness" / "ade" / "runs" / ctx_run["run_id"]
        mcp_resources = json.loads((ctx_dir / "mcp-resources.json").read_text(encoding="utf-8"))
        uris = [r["uri"] for r in mcp_resources]
        assert "mem://docs/guide" in uris and "file:///ignored.txt" not in uris, uris
        prompt_text = (ctx_dir / "prompts" / "t1.md").read_text(encoding="utf-8")
        assert "## MCP 资源摘录" in prompt_text and "MCP_GUIDE" in prompt_text, prompt_text[:500]
        assert "## 共享事实" in prompt_text, prompt_text[:1200]
        trace_text = (ctx_dir / "trace.jsonl").read_text(encoding="utf-8")
        assert "mcp_resources_loaded" in trace_text
        # hunk 级审查单元 + 结构化 diff
        file_units = [u for u in ctx_run["delivery"]["units"] if u["kind"] == "file_diff" and u.get("hunk")]
        assert file_units, ctx_run["delivery"]["units"]
        assert "Hunk #" in file_units[0]["title"], file_units[0]["title"]
        hunk = file_units[0]["hunk"]
        assert hunk["lines"] and any(line["kind"] == "added" for line in hunk["lines"]), hunk
        # trace / facts CLI
        task_trace = run_json(exe, ws, ["ade", "trace", ctx_run["run_id"], "--task", "t1", "--json"])
        assert task_trace and all(r["task_id"] == "t1" for r in task_trace), task_trace[:2]
        full_trace = run_json(exe, ws, ["ade", "trace", ctx_run["run_id"], "--json"])
        assert len(full_trace) >= len(task_trace)
        facts_after = run_json(exe, ws, ["ade", "facts", "--json"])
        assert len(facts_after["facts"]) >= len(facts_before["facts"]), facts_after
        print("[e2e] shared facts + mcp + hunk review + trace/facts cli ok")

        # 13. 监控复验闭环：提案应用后追加监控事件 → ingest 自动评估改善
        fu_spool = ws / ".harness" / "self-monitor" / "spool" / "turn-fu"
        fu_spool.mkdir(parents=True, exist_ok=True)
        def mon_ev(eid, seq, ts, session, cls, kind, severity=None):
            event = {"event_id": eid, "schema_version": 1, "seq": seq, "ts_ms": ts,
                     "session_id": session, "class": cls, "kind": kind}
            if severity:
                event["severity"] = severity
            return event
        (fu_spool / "events-000001.jsonl").write_text("\n".join(json.dumps(e) for e in [
            mon_ev("fu-b1", 1, 5_000_000, "sess-fu-cli", "Anomaly",
                   {"RepeatedConclusion": {"fingerprint": "loop", "repeat_count": 3}}, "S2"),
            mon_ev("fu-b2", 2, 5_000_001, "sess-fu-cli", "Mitigation",
                   {"GuardTerminated": {"reason": "no progress fu"}}, "S1"),
        ]) + "\n", encoding="utf-8")
        ingest_fu = run_json(exe, ws, ["ade", "evolve", "ingest-monitoring", "--json"])
        proposals_fu = run_json(exe, ws, ["ade", "evolve", "list", "--json"])
        fu_prop = next(
            p for p in proposals_fu
            if (p.get("source_ref") or "").startswith("monitoring:incident:sess-fu-cli#")
        )
        validated_fu = run_json(exe, ws, ["ade", "evolve", "validate", fu_prop["id"]])
        assert validated_fu["stage"] == "sandbox_verified", validated_fu.get("sandbox")
        run_json(exe, ws, ["ade", "evolve", "approve", fu_prop["id"], "--note", "复验测试"])
        applied_fu = run_json(exe, ws, ["ade", "evolve", "apply", fu_prop["id"]])
        followup = applied_fu["followup"]
        assert followup["status"] == "pending" and followup["kind"] == "incident", followup
        created_ms = followup["created_ms"]
        import time as _time
        post_ts = max(int(_time.time() * 1000), created_ms) + 60_000
        (fu_spool / "events-000002.jsonl").write_text("\n".join(json.dumps(e) for e in [
            mon_ev("fu-p1", 1, post_ts, "sess-fu-cli", "ControlFlow", "TurnStarted"),
            mon_ev("fu-p2", 2, post_ts + 1, "sess-fu-cli", "ControlFlow", "TurnFinished"),
        ]) + "\n", encoding="utf-8")
        ingest_fu2 = run_json(exe, ws, ["ade", "evolve", "ingest-monitoring", "--json"])
        updates = ingest_fu2.get("followup_updates") or []
        assert any(u["proposal_id"] == fu_prop["id"] and u["status"] == "improved" for u in updates), updates
        followups_cli = run_json(exe, ws, ["ade", "evolve", "followups", "--json"])
        matched = [p for p in followups_cli["proposals"] if p["proposal_id"] == fu_prop["id"]]
        assert matched and matched[0]["followup"]["status"] == "improved", matched
        ledger_fu = (ws / ".harness" / "evolution" / "ledger.jsonl").read_text(encoding="utf-8")
        assert "followup_pending" in ledger_fu and "followup_improved" in ledger_fu
        print("[e2e] monitoring follow-up loop ok")

        # 14. Agent 卡死自动接管（真实挂起子进程 → 空闲超时中止 → 备份 Agent 接管完成）
        hang_script = ws / "hang_agent.py"
        hang_script.write_text("import time\ntime.sleep(300)\n", encoding="utf-8")
        takeover_agents = [
            {"id": "codex", "enabled": False},
            {"id": "claude-code", "enabled": False},
            {"id": "workbuddy", "enabled": False},
            {"id": "qoder", "enabled": False},
            {"id": "opencode", "enabled": False},
            {"id": "codebuddy", "enabled": False},
            {"id": "dsh", "enabled": False},
            {
                "id": "hang-agent",
                "display_name": "Hang Agent",
                "kind": "custom",
                "command": "python",
                "args": ["-I", str(hang_script)],
                "prompt_delivery": "stdin",
                "roles": ["planning", "coding", "testing", "review", "integration"],
            },
            {
                "id": "backup",
                "display_name": "Backup Agent",
                "kind": "custom",
                "command": "python",
                "args": ["-I", str(script)],
                "prompt_delivery": "stdin",
                "roles": ["planning", "coding", "testing", "review", "integration"],
            },
        ]
        agents_cfg.write_text(json.dumps(takeover_agents, ensure_ascii=False), encoding="utf-8")
        old_idle = os.environ.get("HARNESS_ADE_IDLE_TIMEOUT_SECS")
        os.environ["HARNESS_ADE_IDLE_TIMEOUT_SECS"] = "2"
        try:
            tk_run = run_json(exe, ws, ["ade", "start", requirement, "--auto-answer", "--json"])
        finally:
            if old_idle is None:
                os.environ.pop("HARNESS_ADE_IDLE_TIMEOUT_SECS", None)
            else:
                os.environ["HARNESS_ADE_IDLE_TIMEOUT_SECS"] = old_idle
        assert tk_run["status"] == "waiting_review", tk_run["status"]
        tasks = tk_run["work_order"]["tasks"]
        assert all(t["state"] == "done" for t in tasks), tasks
        assert all(t["assignee"] == "backup" for t in tasks), tasks
        assert all(t["attempts"] == 2 for t in tasks), tasks
        tk_trace_path = ws / ".harness" / "ade" / "runs" / tk_run["run_id"] / "trace.jsonl"
        tk_trace = tk_trace_path.read_text(encoding="utf-8")
        assert "task_stalled" in tk_trace and "agent_takeover" in tk_trace
        tk_prompt = (ws / ".harness" / "ade" / "runs" / tk_run["run_id"] / "prompts" / "t1.md").read_text(encoding="utf-8")
        assert "接管说明" in tk_prompt and "hang-agent" in tk_prompt, tk_prompt[-600:]
        print("[e2e] stalled agent auto takeover ok")

        print("[e2e] ALL PASSED")
    finally:
        if os.environ.get("HARNESS_SMOKE_KEEP") == "1":
            print(f"[e2e] kept workspace: {ws}")
        else:
            shutil.rmtree(ws, ignore_errors=True)


if __name__ == "__main__":
    main()
