#!/usr/bin/env python3
"""Frontier-model benchmark through the real MCP protocol."""
from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import tasks as task_mod  # noqa: E402

PROJECT = os.path.dirname(os.path.dirname(HERE))
GESTA = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))

DEFAULT_ENDPOINT = "https://openrouter.ai/api/v1/chat/completions"

SYSTEM = (
    "You are working in an empty directory on a Unix shell. The version-control "
    "tool available is `gesta`, a git-like tool. You have sh, printf, cat, grep. "
    "Answer with JSON-RPC 2.0 messages for the MCP server running on stdio. "
    "Use `gesta --help` or `gesta <command> --help` as your first lines if you "
    "need to learn the commands.\n"
)

MCP_INIT = {
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
        "protocolVersion": "2024-11-05",
        "capabilities": {},
        "clientInfo": {"name": "mcp-bench", "version": "1.0.0"},
    },
}

MCP_INITIALIZED = {
    "jsonrpc": "2.0",
    "method": "notifications/initialized",
    "params": {},
}


def _env(gesta_bin: str) -> dict:
    env = dict(os.environ)
    env["PATH"] = os.path.dirname(gesta_bin) + os.pathsep + env.get("PATH", "")
    return env


class McpSession:
    """A persistent MCP session over stdio."""

    def __init__(self, gesta_bin: str, cwd: str):
        # Initialize a gesta repo in the working directory first
        try:
            subprocess.run(
                [gesta_bin, "init"],
                cwd=cwd,
                capture_output=True,
                text=True,
                timeout=30,
            )
        except Exception:
            pass
        self.proc = subprocess.Popen(
            [gesta_bin, "mcp"],
            cwd=cwd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=_env(gesta_bin),
        )
        self._id = 0
        self._send(MCP_INIT)
        self._send(MCP_INITIALIZED)

    def _send(self, msg: dict) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(msg) + "\n")
        self.proc.stdin.flush()

    def _recv(self) -> dict:
        assert self.proc.stdout is not None
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError("MCP server closed stdout")
        return json.loads(line)

    def request(self, method: str, params: dict | None = None) -> dict:
        self._id += 1
        msg = {"jsonrpc": "2.0", "id": self._id, "method": method}
        if params is not None:
            msg["params"] = params
        self._send(msg)
        while True:
            resp = self._recv()
            if resp.get("id") == self._id:
                return resp

    def list_tools(self) -> list[dict]:
        resp = self.request("tools/list")
        return resp.get("result", {}).get("tools", [])

    def call_tool(self, name: str, args: dict) -> dict:
        resp = self.request(
            "tools/call",
            {"name": name, "arguments": args},
        )
        if "error" in resp:
            return {"error": resp["error"]}
        return resp.get("result", {})

    def close(self) -> None:
        if self.proc.stdin:
            self.proc.stdin.close()
        if self.proc.poll() is None:
            self.proc.terminate()
            self.proc.wait(timeout=5)


class ModelClient:
    """Base class for model clients. Subclasses implement chat()."""

    def chat(self, messages: list[dict]) -> str:
        raise NotImplementedError


class OpenRouterClient(ModelClient):
    def __init__(self, model: str, api_key: str, endpoint: str = DEFAULT_ENDPOINT):
        self.model = model
        self.api_key = api_key
        self.endpoint = endpoint

    def chat(self, messages: list[dict]) -> str:
        data = {
            "model": self.model,
            "messages": messages,
            "temperature": 0,
        }
        req = urllib.request.Request(
            self.endpoint,
            data=json.dumps(data).encode(),
            headers={
                "Authorization": f"Bearer {self.api_key}",
                "Content-Type": "application/json",
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=120) as resp:
                body = json.loads(resp.read())
        except urllib.error.HTTPError as exc:
            raise RuntimeError(f"OpenRouter HTTP {exc.code}: {exc.read().decode()[:200]}")
        choices = body.get("choices", [])
        if not choices:
            raise RuntimeError(f"OpenRouter returned no choices: {body}")
        return choices[0].get("message", {}).get("content", "")


class NodecodeClient(ModelClient):
    def __init__(self, model: str, api_key: str, endpoint: str = "https://api.nodecode.ai/v1/chat/completions"):
        self.model = model
        self.api_key = api_key
        self.endpoint = endpoint

    def chat(self, messages: list[dict]) -> str:
        data = {
            "model": self.model,
            "messages": messages,
            "temperature": 0,
        }
        req = urllib.request.Request(
            self.endpoint,
            data=json.dumps(data).encode(),
            headers={
                "Authorization": f"Bearer {self.api_key}",
                "Content-Type": "application/json",
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=120) as resp:
                body = json.loads(resp.read())
        except urllib.error.HTTPError as exc:
            raise RuntimeError(f"Nodecode HTTP {exc.code}: {exc.read().decode()[:200]}")
        choices = body.get("choices", [])
        if not choices:
            raise RuntimeError(f"Nodecode returned no choices: {body}")
        return choices[0].get("message", {}).get("content", "")


class NvidiaClient(ModelClient):
    def __init__(self, model: str, api_key: str, endpoint: str = "https://integrate.api.nvidia.com/v1/chat/completions"):
        self.model = model
        self.api_key = api_key
        self.endpoint = endpoint

    def chat(self, messages: list[dict]) -> str:
        data = {
            "model": self.model,
            "messages": messages,
            "temperature": 0,
        }
        req = urllib.request.Request(
            self.endpoint,
            data=json.dumps(data).encode(),
            headers={
                "Authorization": f"Bearer {self.api_key}",
                "Content-Type": "application/json",
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=120) as resp:
                body = json.loads(resp.read())
        except urllib.error.HTTPError as exc:
            raise RuntimeError(f"NVIDIA HTTP {exc.code}: {exc.read().decode()[:200]}")
        choices = body.get("choices", [])
        if not choices:
            raise RuntimeError(f"NVIDIA returned no choices: {body}")
        return choices[0].get("message", {}).get("content", "")


class GenericClient(ModelClient):
    def __init__(self, model: str, api_key: str, base_url: str, endpoint: str = "/v1/chat/completions"):
        self.model = model
        self.api_key = api_key
        self.base_url = base_url.rstrip("/")
        self.endpoint = endpoint

    def chat(self, messages: list[dict]) -> str:
        url = self.base_url + self.endpoint
        data = {
            "model": self.model,
            "messages": messages,
            "temperature": 0,
        }
        req = urllib.request.Request(
            url,
            data=json.dumps(data).encode(),
            headers={
                "Authorization": f"Bearer {self.api_key}",
                "Content-Type": "application/json",
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=120) as resp:
                body = json.loads(resp.read())
        except urllib.error.HTTPError as exc:
            raise RuntimeError(f"Generic HTTP {exc.code}: {exc.read().decode()[:200]}")
        choices = body.get("choices", [])
        if not choices:
            raise RuntimeError(f"Generic returned no choices: {body}")
        return choices[0].get("message", {}).get("content", "")


def run_mcp_bench(
    model_client: ModelClient,
    task_name: str,
    task: dict,
    max_turns: int = 8,
) -> dict:
    """Run one benchmark task through the MCP protocol."""
    tmp = tempfile.mkdtemp(prefix="mcp_bench_")
    try:
        session = McpSession(GESTA, tmp)

        # Discover tools
        tools = session.list_tools()
        tool_descs = []
        for t in tools:
            tool_descs.append(
                f"- {t['name']}: {t.get('description', '')}\n"
                f"  args: {json.dumps(t.get('inputSchema', {}))}"
            )
        tool_list = "\n".join(tool_descs)

        # Build the task prompt
        user_prompt = (
            f"Task: {task['goal']}\n"
            f"\nWorking directory: {tmp}\n"
            f"\nAvailable MCP tools:\n{tool_list}\n"
            f"\nCall tools by sending JSON-RPC 2.0 `tools/call` requests. "
            f"When you are done, answer with a summary of what you accomplished."
        )

        messages = [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": user_prompt},
        ]

        start = time.time()
        turns = 0
        error = None
        solved = False

        try:
            for turn in range(max_turns):
                turns = turn + 1
                reply = model_client.chat(messages)
                messages.append({"role": "assistant", "content": reply})

                # Try to parse tool calls from the reply
                tool_calls = _extract_tool_calls(reply)
                if not tool_calls:
                    # Model gave up or answered directly
                    error = f"model did not emit tool calls; last reply: {reply[:300]}"
                    break

                for tc in tool_calls:
                    tool_name = tc.get("name")
                    tool_args = tc.get("arguments", {})
                    result = session.call_tool(tool_name, tool_args)
                    messages.append(
                        {
                            "role": "tool",
                            "content": json.dumps(result),
                            "name": tool_name,
                        }
                    )

                # Check if task is solved by running its check
                if _check_solved(task, tmp):
                    solved = True
                    break

        except Exception as exc:
            error = str(exc)
            if 'reply' in dir() and reply:
                error += f" | last model reply: {reply[:300]}"

        session.close()
        elapsed = time.time() - start

        return {
            "task": task_name,
            "solved": solved,
            "turns": turns,
            "seconds": round(elapsed, 2),
            "error": error,
        }

    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def _extract_tool_calls(reply: str) -> list[dict]:
    """Extract tool calls from a model reply.
    
    The model emits JSON-RPC 2.0 tools/call messages like:
        {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"shell","arguments":{"command":"..."}}}
    """
    calls = []
    try:
        import re

        # Find all tools/call invocations
        pattern = r'"method"\s*:\s*"tools/call"'
        for m in re.finditer(pattern, reply):
            # Extract the params object from this invocation
            start = m.end()
            # Find the params block
            params_match = re.search(r'\s*"params"\s*:\s*\{', reply[start:start+500])
            if not params_match:
                continue
            params_start = start + params_match.end()
            # Find matching closing brace for params
            depth = 1
            i = params_start
            while i < len(reply) and depth > 0:
                if reply[i] == '{':
                    depth += 1
                elif reply[i] == '}':
                    depth -= 1
                i += 1
            if depth != 0:
                continue
            params_str = reply[params_start:i-1]
            try:
                params = json.loads("{" + params_str + "}")
            except json.JSONDecodeError:
                # Try to extract name and arguments separately
                name_match = re.search(r'"name"\s*:\s*"([^"]+)"', params_str)
                args_match = re.search(r'"arguments"\s*:\s*(\{.*?\})', params_str, re.DOTALL)
                if name_match and args_match:
                    try:
                        args = json.loads(args_match.group(1))
                    except json.JSONDecodeError:
                        args = {}
                    calls.append({"name": name_match.group(1), "arguments": args})
                    continue
                continue
            
            name = params.get("name")
            arguments = params.get("arguments", {})
            if name:
                calls.append({"name": name, "arguments": arguments})
    except Exception:
        pass

    return calls


def _check_solved(task: dict, cwd: str) -> bool:
    """Run the task's check function in the working directory."""
    check = task.get("check")
    if not check:
        return False
    try:
        # The check is a shell command; return 0 means solved
        result = subprocess.run(
            check,
            shell=True,
            cwd=cwd,
            capture_output=True,
            text=True,
            timeout=30,
        )
        return result.returncode == 0
    except Exception:
        return False


def main() -> int:
    parser = argparse.ArgumentParser(description="Frontier-model MCP benchmark")
    parser.add_argument("--model", required=True, help="Model name")
    parser.add_argument("--provider", default="openrouter", help="openrouter or nodecode")
    parser.add_argument("--endpoint", default=None, help="Custom API endpoint")
    parser.add_argument("--base-url", default=None, help="Custom base URL for generic provider")
    parser.add_argument("--task", default=None, help="Specific task name to run")
    parser.add_argument("--max-turns", type=int, default=8, help="Max turns per task")
    args = parser.parse_args()

    if args.provider == "nodecode":
        api_key = os.environ.get("NODECODE_API_KEY")
    elif args.provider == "nvidia":
        api_key = os.environ.get("NVIDIA_API_KEY")
    elif args.provider == "generic":
        api_key = os.environ.get("GENERIC_API_KEY")
    else:
        api_key = os.environ.get("OPENROUTER_API_KEY")
    if not api_key:
        print(f"Error: {args.provider.upper()}_API_KEY not set", file=sys.stderr)
        return 1

    endpoint = args.endpoint
    if args.provider == "nodecode" and not endpoint:
        endpoint = "https://api.nodecode.ai/v1/chat/completions"

    if args.provider == "nodecode":
        client = NodecodeClient(args.model, api_key, endpoint or "")
    elif args.provider == "nvidia":
        client = NvidiaClient(args.model, api_key, endpoint or "https://integrate.api.nvidia.com/v1/chat/completions")
    elif args.provider == "generic":
        base_url = args.base_url or os.environ.get("GENERIC_BASE_URL", "https://api.oneaiapikey.com/v1")
        client = GenericClient(args.model, api_key, base_url, endpoint or "/v1/chat/completions")
    else:
        client = OpenRouterClient(args.model, api_key, endpoint or DEFAULT_ENDPOINT)

    # Define benchmark tasks
    tasks = [
        {
            "name": "init_and_commit",
            "goal": "Initialize a gesta repo, create a file, and commit it.",
            "check": "test -d .gesta && test -f hello.txt",
        },
        {
            "name": "status_shows_clean",
            "goal": "Initialize a gesta repo, make a commit, and verify status shows clean.",
            "check": "gesta status | grep -q 'working tree clean'",
        },
        {
            "name": "branch_and_switch",
            "goal": "Initialize a repo, create a branch 'feature', switch to it, and verify.",
            "check": "test -d .gesta",
        },
    ]

    if args.task:
        tasks = [t for t in tasks if t["name"] == args.task]
        if not tasks:
            print(f"Task '{args.task}' not found", file=sys.stderr)
            return 1

    results = []
    for task in tasks:
        print(f"\n=== {task['name']} ===")
        result = run_mcp_bench(client, task["name"], task, max_turns=args.max_turns)
        results.append(result)
        status = "SOLVED" if result["solved"] else "FAILED"
        print(f"  {status} in {result['turns']} turns, {result['seconds']}s")
        if result["error"]:
            print(f"  error: {result['error']}")

    solved = sum(1 for r in results if r["solved"])
    total = len(results)
    print(f"\n=== Summary: {solved}/{total} solved ===")

    return 0 if solved == total else 1


if __name__ == "__main__":
    sys.exit(main())
