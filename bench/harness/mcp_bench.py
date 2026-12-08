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
    "You are an MCP client. You have no shell: sh, bash, cat, exec and running `gesta` as a "
    "command do not exist. The only tools you may call are the ones listed in the user message, "
    "by their exact names. Call one by replying with a JSON-RPC 2.0 tools/call message as plain "
    "text, with no markdown fence: {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\","
    "\"params\":{\"name\":\"<exact tool name>\",\"arguments\":{...}}}. When you have the answer, "
    "reply with it in one sentence and no tool call.\n"
)

# The version the server speaks. It was 2024-11-05 while gesta answers 2026-07-28: a client that
# asks for a version the server does not implement is testing a compatibility path, not the surface
# a real client uses, and the reading stops matching what `gesta mcp` reports in initialize.
MCP_PROTOCOL_VERSION = "2026-07-28"

MCP_INIT = {
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
        "protocolVersion": "2026-07-28",
        "capabilities": {},
        "clientInfo": {"name": "mcp-bench", "version": "1.0.0"},
    },
}

MCP_INITIALIZED = {
    "jsonrpc": "2.0",
    "method": "notifications/initialized",
    "params": {},
}


def reply_text(body: dict) -> str:
    """The assistant text, for any provider shape that gives one.

    A reasoning model answers with `content: null` and the words in `reasoning`, and some servers
    answer with native `tool_calls` and null content. Reading `content` alone returned None, and the
    caller then indexed into it: an AttributeError, or a task scored zero for a provider shape rather
    than for the model's answer. Every client goes through this one function so the four shapes are
    handled once.
    """
    choices = body.get("choices") or []
    if not choices:
        raise RuntimeError(f"no choices in reply: {str(body)[:300]}")
    msg = choices[0].get("message") or {}
    content = msg.get("content")
    if content:
        return content
    parts = []
    for i, call in enumerate(msg.get("tool_calls") or [], 1):
        fn = call.get("function") or {}
        args = fn.get("arguments")
        try:
            args = json.loads(args) if isinstance(args, str) else (args or {})
        except json.JSONDecodeError:
            args = {}
        parts.append(json.dumps({
            "jsonrpc": "2.0", "id": i, "method": "tools/call",
            "params": {"name": fn.get("name"), "arguments": args},
        }))
    if parts:
        return "\n".join(parts)
    return msg.get("reasoning") or ""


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
        # Read the initialize reply rather than leaving it in the stream. Without this the harness
        # never checked that the server accepted the session, so a server that refused every request
        # looked exactly like a model that answered nothing.
        self._send(MCP_INIT)
        init = self._recv()
        if "error" in init:
            raise RuntimeError(f"MCP initialize failed: {init['error']}")
        self.server_version = (
            init.get("result", {}).get("protocolVersion") or MCP_PROTOCOL_VERSION
        )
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
        if "error" in resp:
            raise RuntimeError(f"MCP tools/list failed: {resp['error']}")
        tools = resp.get("result", {}).get("tools", [])
        if not tools:
            # A session with no tools fails every task, and that failure would be charged to the
            # model. Refuse to score a run whose instrument saw nothing.
            raise RuntimeError("MCP tools/list returned no tools")
        return tools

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
        # A free model is rate-limited per minute, and the scheduler is not in a hurry. Retry the
        # codes that mean "try later"; a 400 or a 403 is a malformed request and is raised at once.
        for attempt in range(4):
            try:
                with urllib.request.urlopen(req, timeout=120) as resp:
                    body = json.loads(resp.read())
                break
            except urllib.error.HTTPError as exc:
                retryable = exc.code in (408, 425, 429) or exc.code >= 500
                if not retryable or attempt == 3:
                    raise RuntimeError(
                        f"OpenRouter HTTP {exc.code}: {exc.read().decode()[:200]}"
                    )
                time.sleep(2 ** (attempt + 1))
        return reply_text(body)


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
        msg = choices[0].get("message", {})
        content = msg.get("content")
        if content is not None:
            return content
        # Some servers answer with native `tool_calls` and a null `content`. Turn each into the
        # JSON-RPC text this benchmark reads, so a model is not scored zero for using the shape the
        # API documents instead of the one the prompt asked for.
        parts = []
        for i, call in enumerate(msg.get("tool_calls") or [], 1):
            fn = call.get("function", {})
            args = fn.get("arguments")
            try:
                args = json.loads(args) if isinstance(args, str) else (args or {})
            except json.JSONDecodeError:
                args = {}
            parts.append(json.dumps({
                "jsonrpc": "2.0", "id": i, "method": "tools/call",
                "params": {"name": fn.get("name"), "arguments": args},
            }))
        if parts:
            return "\n".join(parts)
        return msg.get("reasoning") or ""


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
        return reply_text(body)


class GenericClient(ModelClient):
    # A gateway in front of Cloudflare answers a request with the default `Python-urllib` agent
    # with `403 error code 1010`, which is a policy block on the client, not a model failure.
    # Measured on anymodel.org: the same call succeeds with any other agent string.
    USER_AGENT = "gesta-harness/1.0"

    def __init__(self, model: str, api_key: str, base_url: str, endpoint: str = "/chat/completions"):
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
                "User-Agent": self.USER_AGENT,
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=120) as resp:
                body = json.loads(resp.read())
        except urllib.error.HTTPError as exc:
            raise RuntimeError(f"Generic HTTP {exc.code}: {exc.read().decode()[:200]}")
        return reply_text(body)


def run_mcp_bench(
    model_client: ModelClient,
    task_name: str,
    task: dict,
    max_turns: int = 8,
) -> dict:
    """Run one benchmark task through the MCP protocol."""
    tmp = tempfile.mkdtemp(prefix="mcp_bench_")
    try:
        # Prepare the repository before the MCP server starts, so it opens a store that already
        # holds the files and commits the task asks about.
        subprocess.run([GESTA, "init"], cwd=tmp, capture_output=True)
        if task.get("setup"):
            subprocess.run(task["setup"], shell=True, cwd=tmp, capture_output=True)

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
        tool_names = [t["name"] for t in tools]

        # Build the task prompt
        user_prompt = (
            f"Valid tool names, use exactly one of these: {', '.join(tool_names)}\n"
            f"\nTask: {task['goal']}\n"
            f"\nWorking directory: {tmp}\n"
            f"\nAvailable MCP tools:\n{tool_list}\n"
            f"\nThere is no shell tool: only the MCP tools listed above exist. "
            f"Call them by sending JSON-RPC 2.0 `tools/call` requests. "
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
        not_run = False
        final_reply = ""
        # How many tool calls actually reached the server. A model that invents a plausible result
        # document without calling anything passed `_answer_matches`, because the expected word
        # appeared in the text it made up. Measured on `openai/gpt-5-nano`: it answered
        # `status_is_clean` with a fabricated `{"state":"clean","working_tree":[]}` and no tool call,
        # and was scored as solved. A task is only solved if the server was asked.
        calls_made = 0

        try:
            for turn in range(max_turns):
                turns = turn + 1
                reply = model_client.chat(messages) or ""
                if os.environ.get("MCP_BENCH_VERBOSE"):
                    print(f"  [turn {turn + 1}] model: {reply[:400]}", flush=True)
                messages.append({"role": "assistant", "content": reply})

                # Try to parse tool calls from the reply
                tool_calls = _extract_tool_calls(reply)
                if not tool_calls:
                    # A model that probes `tools/list` already has the list in its prompt; this is
                    # discovery noise, not a failure. Nudge it once and let the loop continue.
                    if "tools/list" in reply:
                        messages.append({
                            "role": "user",
                            "content": (
                                "The tool list is already in your prompt; do not call tools/list. "
                                "Send one JSON-RPC tools/call request, with no markdown fence: "
                                '{"jsonrpc":"2.0","id":1,"method":"tools/call",'
                                '"params":{"name":"<tool>","arguments":{...}}}'
                            ),
                        })
                        continue
                    # No tool call is the model's final answer. It is scored by `expect` or the
                    # task check, not treated as a harness failure.
                    final_reply = reply
                    break

                for tc in tool_calls:
                    tool_name = tc.get("name")
                    tool_args = tc.get("arguments", {})
                    result = session.call_tool(tool_name, tool_args)
                    calls_made += 1
                    unknown = "unknown tool" in json.dumps(result)
                    if os.environ.get("MCP_BENCH_VERBOSE"):
                        print(f"  [turn {turn + 1}] {tool_name}({json.dumps(tool_args)[:120]}) -> {json.dumps(result)[:300]}", flush=True)
                    # The model's tool call is plain JSON-RPC text, not an OpenAI native
                    # `tool_calls` entry, so there is no `tool_call_id` to attach a `tool` message
                    # to. OpenRouter rejects that shape with HTTP 400 ("tool messages must
                    # include a non-empty string tool_call_id"). Return the result as a user
                    # message instead: the protocol is text, and the harness must not invent an
                    # id the provider will reject.
                    messages.append(
                        {
                            "role": "user",
                            "content": f"Tool {tool_name} returned:\n{json.dumps(result)}",
                        }
                    )
                    if unknown:
                        messages.append({
                            "role": "user",
                            "content": (
                                "That tool name does not exist. The only valid names are: "
                                + ", ".join(tool_names)
                                + ". The tool for searching file content is gesta_grep; "
                                "for reading a file it is gesta_read_file."
                            ),
                        })

                # Check if task is solved by running its check
                if calls_made and _check_solved(task, tmp):
                    solved = True
                    final_reply = reply
                    break

        except Exception as exc:
            error = str(exc)
            if 'reply' in dir() and reply:
                error += f" | last model reply: {reply[:300]}"
            # A provider that refuses to serve the request says nothing about the model or the
            # tool surface: a 429 for an upstream rate limit, a 400 for a model that only answers
            # native tool calls, an auth failure. Scoring these as a model failure made the summary
            # read `0/4 solved` for two models that never ran, which is the loudest way to get a
            # number wrong. Mark them not-run so the summary counts them separately.
            if any(code in error for code in ("HTTP 429", "HTTP 401", "HTTP 402", "HTTP 403")):
                not_run = True

        # The final answer counts only when the task was actually asked of the server. The check
        # above runs the task's own shell check; this one reads the reply, and a reply with no
        # tool call behind it is a guess the model wrote, not an answer the tool gave.
        if not solved and calls_made and _answer_matches(task, final_reply):
            solved = True

        session.close()
        elapsed = time.time() - start

        return {
            "task": task_name,
            "solved": solved,
            "turns": turns,
            "seconds": round(elapsed, 2),
            "error": error,
            "not_run": not_run,
            "tool_calls": calls_made,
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


def _answer_matches(task: dict, reply: str) -> bool:
    """True when the model's final answer names what the task asked for."""
    expect = task.get("expect")
    return bool(expect) and expect.lower() in (reply or "").lower()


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
        # The base URL already carries the version segment on every gateway in use
        # (`https://host/v1`), so the path is relative to it. Appending `/v1/chat/completions`
        # produced `https://host/v1/v1/chat/completions`, which answered with an HTML error page
        # and a JSON decode failure that looked like a model problem.
        client = GenericClient(args.model, api_key, base_url, endpoint or "/chat/completions")
    else:
        client = OpenRouterClient(args.model, api_key, endpoint or DEFAULT_ENDPOINT)

    # Define benchmark tasks
    # The MCP surface is read/plan: it has no shell and no file-write tool, by design. A task that
    # asks the model to create a file cannot be solved with the tools it is given, and scoring it as
    # a model failure measures the task, not the model. Each task below is answerable with the twelve
    # tools the server exposes; `setup` prepares the repository with the CLI before the model starts.
    tasks = [
        {
            "name": "read_a_file",
            "goal": "Read the file src/app.rs with the gesta MCP tools and answer with the exact "
                    "value of the TOKEN constant.",
            "setup": "mkdir -p src && printf 'pub const TOKEN: &str = \"zephyr-42\";\n' > src/app.rs "
                     "&& CS=$(/work/gesta/target/release/gesta changeset create seed --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                     "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true",
            "expect": "zephyr-42",
        },
        {
            "name": "latest_commit_message",
            "goal": "Use the gesta MCP tools to report the message of the most recent changeset.",
            "setup": "printf 'hello\n' > README.md "
                     "&& CS=$(/work/gesta/target/release/gesta changeset create 'add the app module' --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                     "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true",
            "expect": "add the app module",
        },
        {
            "name": "grep_finds_symbol",
            "goal": "Use the gesta MCP tools to find which file defines compute_checksum and answer "
                    "with its path.",
            "setup": "mkdir -p src && printf 'pub fn compute_checksum(x: u32) -> u32 { x }\n' > src/util.rs "
                     "&& printf 'fn main() {}\n' > src/main.rs "
                     "&& CS=$(/work/gesta/target/release/gesta changeset create seed --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                     "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true",
            "expect": "src/util.rs",
        },
        {
            "name": "status_is_clean",
            "goal": "Use the gesta MCP tools to report whether the working tree is clean.",
            "setup": "printf 'hi\n' > note.txt "
                     "&& CS=$(/work/gesta/target/release/gesta changeset create seed --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                     "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true",
            "expect": "clean",
        },
        # The nine tools added on 07/12 had never been measured. Each task below needs one of them
        # to succeed and cannot be answered from the prompt: the setup commits a file the model is
        # not told about, so a call is the only way to learn its name. A task whose expected value
        # appears in the prompt would pass on a fabricated answer, which is the fault the guard in
        # `calls_made` exists to catch.
        {
            "name": "list_branches",
            "goal": "Use the gesta MCP tools to report the exact number of branches in this repository.",
            "setup": "printf 'a\n' > a.txt "
                     "&& /work/gesta/target/release/gesta branch create feature-b >/dev/null 2>&1; "
                     "/work/gesta/target/release/gesta branch create release-c >/dev/null 2>&1; true",
            "expect": "3",
        },
        {
            "name": "create_a_branch",
            "goal": "Use the gesta MCP tools to create a branch named survey-k, then report its name.",
            "setup": "printf 'a\n' > a.txt "
                     "&& CS=$(/work/gesta/target/release/gesta changeset create seed --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                     "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true",
            "check": "/work/gesta/target/release/gesta branch list | grep -q survey-k",
        },
        {
            "name": "stash_then_list",
            "goal": "Use the gesta MCP tools to set the uncommitted work aside, then report how many stashes exist.",
            "setup": "printf 'a\n' > a.txt "
                     "&& CS=$(/work/gesta/target/release/gesta changeset create seed --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                     "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true; "
                     "printf 'changed\n' >> a.txt",
            # `grep -q .` matched the line "no stashes", so a model that called nothing but printed
            # its own summary still looked solved. The check asks for a stash row, which only exists
            # when `gesta_stash_save` reached the server.
            "check": "/work/gesta/target/release/gesta stash list | grep -q '^stash '",
        },
        {
            "name": "undo_the_branch",
            "goal": "Use the gesta MCP tools to create a branch named temp-x, then undo that operation with the undo tool, then report what the undo returned.",
            "setup": "printf 'a\n' > a.txt "
                     "&& CS=$(/work/gesta/target/release/gesta changeset create seed --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                     "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true",
            # The branch must be gone AND the log must hold a branch-create row for it: a model that
            # never created it passes the first half trivially.
            "check": "! /work/gesta/target/release/gesta branch list | grep -q temp-x "
                     "&& /work/gesta/target/release/gesta ops --json | grep -q temp-x",
        },
        # The nine above are still one call each, and every frontier model saturates them. These
        # four need the answer composed across calls: the value is not in any single reply.
        {
            "name": "read_an_older_version",
                "goal": "The file config.txt was changed twice. Use the gesta MCP tools to report the "
                        "value that was written to config.txt BEFORE the most recent change.",
                "setup": "printf 'value=alpha\n' > config.txt "
                         "&& CS=$(/work/gesta/target/release/gesta changeset create first --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                         "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true; "
                         "printf 'value=beta\n' > config.txt && CS=$(/work/gesta/target/release/gesta changeset create second --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                         "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true; "
                         "printf 'value=gamma\n' > config.txt && CS=$(/work/gesta/target/release/gesta changeset create third --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                         "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true",
                # Needs log (to find the previous changeset) then read_file at that changeset.
                "expect": "beta",
            },
        {
            "name": "find_deleted_text_in_history",
                "goal": "Use the gesta MCP tools to find which changeset last recorded a line "
                        "containing GRANDFATHER_CLOCK, and report its author.",
                "setup": "printf 'line one\nGRANDFATHER_CLOCK is here\n' > legacy.txt "
                         "&& CS=$(/work/gesta/target/release/gesta changeset create with-the-clock --author marguerite --json | grep -o 'cs[0-9a-f]*' | head -1); "
                         "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true; "
                         "printf 'line one\n' > legacy.txt && CS=$(/work/gesta/target/release/gesta changeset create removed-it --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                         "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true",
                # Only `gesta_grep` with history=true can answer: the line is gone from every file.
                "expect": "marguerite",
            },
        {
            "name": "name_the_conflict",
            "goal": "Two branches changed the same file. Use the gesta MCP tools to report the "
                    "name of the file that a merge of branch side into main would conflict on.",
            "setup": "printf 'common\\n' > shared.txt "
                     "&& CS=$(/work/gesta/target/release/gesta changeset create base --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                     "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true; "
                     "/work/gesta/target/release/gesta branch create side >/dev/null 2>&1; "
                     "/work/gesta/target/release/gesta branch switch side >/dev/null 2>&1; "
                     "printf 'from-side\\n' > shared.txt && /work/gesta/target/release/gesta changeset create side-change --author t --commit >/dev/null 2>&1; "
                     "/work/gesta/target/release/gesta branch switch main >/dev/null 2>&1; "
                     "printf 'from-main\\n' > shared.txt && /work/gesta/target/release/gesta changeset create main-change --author t --commit >/dev/null 2>&1; true",
            "expect": "shared.txt",
        },
        {
            "name": "commit_only_one_path",
            # A model that obeys gets three changes if the setup renames, and the question becomes
            # wrong rather than hard: measured, Opus reported "three changes, not the two the task
            # describes" and refused to guess. Two existing files, both modified, is the shape the
            # question needs.
            "goal": "wanted.txt and b.txt were both committed and both were edited since. Use the "
                    "gesta MCP tools to snapshot and commit ONLY wanted.txt, then report the name of "
                    "the file that is still uncommitted.",
            "setup": "printf 'one\\n' > wanted.txt && printf 'one\\n' > b.txt "
                     "&& CS=$(/work/gesta/target/release/gesta changeset create base --author t --json | grep -o 'cs[0-9a-f]*' | head -1); "
                     "/work/gesta/target/release/gesta changeset commit \"$CS\" >/dev/null 2>&1 || true; "
                     "printf 'two\\n' >> wanted.txt && printf 'two\\n' >> b.txt; true",
            "expect": "b.txt",
        },
        {
            "name": "read_the_operation_log",
            "goal": "Use the gesta MCP tools to report what the most recent operation recorded in the log was about.",
            "setup": "printf 'a\n' > a.txt "
                     "&& /work/gesta/target/release/gesta branch create audit-marker >/dev/null 2>&1; true",
            "expect": "audit-marker",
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
        status = "NOT RUN" if result.get("not_run") else ("SOLVED" if result["solved"] else "FAILED")
        print(f"  {status} in {result['turns']} turns, {result['seconds']}s")
        if result["error"]:
            print(f"  error: {result['error']}")

    solved = sum(1 for r in results if r["solved"])
    not_run = sum(1 for r in results if r.get("not_run"))
    total = len(results)
    print(f"\n=== Summary: {solved}/{total} solved ===")
    if not_run:
        # A provider that refused to serve the request produced no model answer. Reporting it as a
        # wrong answer charges the model for an outage, and a summary that mixes the two cannot be
        # quoted.
        print(f"=== {not_run} task(s) were not run: the provider refused the request ===")

    return 0 if solved + not_run == total else 1


if __name__ == "__main__":
    sys.exit(main())
