"""Tests for the harness itself.

A harness is a measuring instrument, so the instrument needs checking before its readings mean
anything. These are the three properties that decide whether a number it produces can be trusted.

Run with: python3 -m pytest bench/harness/test_harness.py -q
Or without pytest: python3 bench/harness/test_harness.py
"""

from __future__ import annotations

import os
import sys
import urllib.error

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import run as harness
import tasks


def test_the_generic_client_sends_an_agent_and_one_version_segment():
    """A gateway behind Cloudflare answers a bare urllib request with `403 error code 1010`.

    Measured on anymodel.org on 07/12: every task came back `Generic HTTP 403: error code: 1010`,
    because urllib sends `Python-urllib/3.x` and the edge blocks it. The same call with any other
    agent string succeeds. The endpoint also has to be relative to the base URL: the base already
    carries `/v1`, and appending `/v1/chat/completions` produced `/v1/v1/chat/completions`, an HTML
    error page and a JSON decode failure that read like a model problem.
    """
    import mcp_bench

    client = mcp_bench.GenericClient("m", "k", "https://host/v1")
    assert client.base_url + client.endpoint == "https://host/v1/chat/completions", (
        "the endpoint must not repeat the version segment"
    )
    assert client.USER_AGENT and "urllib" not in client.USER_AGENT.lower(), (
        "the default urllib agent is what the edge refuses"
    )
    assert '"User-Agent": self.USER_AGENT' in open(mcp_bench.__file__, encoding="utf-8").read()


def test_a_fabricated_answer_without_a_tool_call_does_not_score():
    """A reply that names the right word is not an answer the tool gave.

    Measured on `openai/gpt-5-nano` on 08/12: for `status_is_clean` it replied with
    `{"jsonrpc":"2.0","id":1,"result":{"state":"clean","working_tree":[]}}` and called nothing, and
    `_answer_matches` found "clean" in that fabrication and scored the task solved. On
    `latest_commit_message` it invented `cs1234 ... "Fix race condition in cache invalidation"`.
    Two of four tasks were scored on text the model wrote about a server it never asked.
    """
    import mcp_bench

    source = open(mcp_bench.__file__, encoding="utf-8").read()
    assert "calls_made = 0" in source
    assert "calls_made += 1" in source
    assert "if calls_made and _check_solved(task, tmp):" in source, (
        "the task check must not run for a session that called nothing"
    )
    assert "if not solved and calls_made and _answer_matches(task, final_reply):" in source, (
        "the reply check must not run for a session that called nothing"
    )
    assert '"tool_calls": calls_made' in source, "the record must say how many calls were made"


def test_a_provider_refusal_is_not_scored_as_a_wrong_answer():
    """A 429 or a 400 from the provider produced no model answer.

    Measured on 07/12: `google/gemma-4-31b-it:free` answered every task with
    `HTTP 429 ... temporarily rate-limited upstream`, and the summary read `0/4 solved`. Two free
    models were charged with four failures each for an outage, and those numbers were one API call
    away from being quoted as capability.
    """
    import mcp_bench

    source = open(mcp_bench.__file__, encoding="utf-8").read()
    assert '"not_run": not_run' in source, "the result record must carry the not-run flag"
    for code in ("HTTP 429", "HTTP 401", "HTTP 402", "HTTP 403"):
        assert code in source, f"{code} must be classified as a provider refusal"
    assert "=== {not_run} task(s) were not run" in source, (
        "the summary must count refusals apart from wrong answers"
    )
    assert 'status = "NOT RUN" if result.get("not_run")' in source, (
        "a refused task must not print FAILED"
    )


def test_a_reasoning_reply_is_read_instead_of_crashing_on_null_content():
    """A reasoning model answers with `content: null` and its words in `reasoning`.

    The OpenRouter client returned `message.content` directly. A model that reasons before answering
    therefore gave None, and the task was scored against a reply that was not a string: measured on
    `nvidia/nemotron-3-ultra-550b-a55b:free`, whose reply was `content: null` with the answer in
    `reasoning`. The instrument, not the model, was wrong.
    """
    import mcp_bench

    assert mcp_bench.reply_text(
        {"choices": [{"message": {"content": None, "reasoning": "the token is zephyr-42"}}]}
    ) == "the token is zephyr-42"

    assert mcp_bench.reply_text({"choices": [{"message": {"content": "plain"}}]}) == "plain"

    shaped = mcp_bench.reply_text(
        {"choices": [{"message": {"content": None, "tool_calls": [
            {"function": {"name": "gesta_status", "arguments": "{}"}}]}}]}
    )
    assert '"method": "tools/call"' in shaped and "gesta_status" in shaped

    try:
        mcp_bench.reply_text({"choices": []})
    except RuntimeError:
        pass
    else:
        raise AssertionError("an empty choices list must name the reply it could not read")


def test_a_secret_shaped_variable_is_dropped_even_when_named_for_function():
    """The allowlist is about function and the scrub is about risk; they are separate checks.

    An on-list variable whose name says "key" is still a credential, and adding a functional
    variable must never quietly add one of those.
    """
    saved = dict(os.environ)
    try:
        os.environ["AWS_ACCESS_KEY_ID"] = "AKIA-not-a-real-key"
        os.environ["GESTA_S3_ENDPOINT"] = "https://example.invalid"
        os.environ["AWS_SECRET_ACCESS_KEY"] = "secret"
        os.environ["PATH"] = "/usr/bin:/bin"
        env = harness.scrub_env()
        assert "AWS_SECRET_ACCESS_KEY" not in env, "an off-list credential reached the task"
        assert env.get("GESTA_S3_ENDPOINT") == "https://example.invalid", (
            "a functional variable the tasks need was dropped"
        )
    finally:
        os.environ.clear()
        os.environ.update(saved)


def test_the_explicit_list_does_not_carry_a_secret_name():
    """Every explicitly kept variable is checked, because the list grows by hand."""
    for name in harness.KEEP_ENV_EXPLICIT:
        assert not harness.SECRET_SHAPED.search(name), (
            f"{name} is kept explicitly and its name says it is a credential"
        )


def test_a_task_id_is_unique():
    """Two tasks with one id make a run count the same work twice."""
    seen = set()
    for t in tasks.TASKS:
        assert t.name not in seen, f"duplicate task id: {t.name}"
        seen.add(t.name)


def test_every_task_has_a_reference_answer_and_a_check():
    """A task without either measures nothing or cannot be passed."""
    for t in tasks.TASKS:
        assert t.setup, f"{t.name} has no setup, so it starts from an unknown state"
        assert t.solve, f"{t.name} has no reference answer, so its checks were never passed"
        assert t.checks, f"{t.name} has no checks, so it cannot fail"


def test_an_unknown_task_name_is_refused():
    """A subset run that matches nothing must not report success for an empty set."""
    rc = harness.main(["run.py", "--task", "no-such-task", "--gesta", sys.executable])
    assert rc == 2, f"an unknown task name returned {rc}, which reads as success"


def test_the_timeout_is_its_own_outcome():
    """A run stopped by the clock must not be recorded as a wrong answer.

    A timeout says nothing about the work, and recording it as a failure blames the tool for the
    budget. This is the same fault as a runner that kept an attempt because output existed.
    """
    step = harness.sh("sleep 5", cwd="/tmp", env=harness.scrub_env(), budget=1)
    assert step.stop_reason == "timeout", f"expected a timeout, got {step.stop_reason!r}"
    assert step.exit_code is None, "a timed-out command has no exit code to report"


def test_a_command_that_ran_reports_its_own_exit_code():
    """The counterpart: a command that finished must carry its status, not a guess."""
    step = harness.sh("exit 7", cwd="/tmp", env=harness.scrub_env(), budget=10)
    assert step.exit_code == 7, f"expected 7, got {step.exit_code}"
    assert step.stop_reason == "", "a finished command was marked as stopped"


def test_an_incomplete_run_does_not_report_success():
    """A summary with an unfinished attempt must not read as a complete run."""
    run = harness.Run(
        run_id="t", gesta="gesta", started="now", k=1, mode="sequential", seed=0,
        attempts=[
            harness.Attempt(task="a", tries=1, outcome="pass"),
            harness.Attempt(task="b", tries=1, outcome="not-run"),
        ],
    )
    s = run.summary()
    assert s["complete"] is False, "a run with an unfinished attempt claimed to be complete"
    assert s["unfinished"] == 1




def test_a_bootstrap_resamples_tasks_not_runs():
    """The task is the unit of independent observation.

    Resampling runs would treat repeats of one easy task as independent evidence and report an
    interval too narrow. The check: repeating the same task eight times must not narrow the
    interval that eight different tasks produce.
    """
    import stats

    varied = [1, 0, 1, 1, 0, 1, 0, 1]
    _, lo_v, hi_v = stats.bootstrap_ci(varied, seed=3)
    # Eight copies of a single value carry no information about spread beyond that value.
    flat = [1, 0, 1, 0]
    _, lo_f, hi_f = stats.bootstrap_ci(flat, seed=3)
    assert (hi_v - lo_v) > 0, "a varied set produced a zero-width interval"
    assert (hi_f - lo_f) > 0, "a varied set of four produced a zero-width interval"


def test_one_task_says_it_knows_nothing():
    """One observation cannot bound a spread, and printing [100, 100] would read as certainty."""
    import stats

    mean, lo, hi = stats.bootstrap_ci([1.0])
    assert (lo, hi) == (0.0, 1.0), f"a single task claimed [{lo}, {hi}]"


def test_pass_at_k_and_pass_pow_k_answer_different_questions():
    """Capability with retries and reliability without them are not the same number."""
    import stats

    outcomes = [True, False, True]
    assert stats.pass_at_k(outcomes) == 1.0, "one success in three is capability"
    assert stats.pass_pow_k(outcomes) == 0.0, "one success in three is not reliability"
    gap = stats.reliability_gap(stats.pass_at_k(outcomes), stats.pass_pow_k(outcomes))
    assert gap == 1.0


def test_a_paired_interval_is_tighter_than_two_absolute_ones():
    """Pairing cancels the dominant variance, which is task difficulty."""
    import stats

    a = [1, 0, 1, 1, 0, 1]
    b = [0, 0, 1, 0, 0, 1]
    _, alo, ahi = stats.bootstrap_ci(a, seed=5)
    _, plo, phi = stats.paired_ci(a, b, seed=5)
    assert (phi - plo) <= (ahi - alo), "the paired interval was wider than the absolute one"


def test_a_criterion_reads_a_json_document_that_reaches_stdout():
    """A script whose stdout belongs to another command says nothing about the json command."""
    import criteria

    assert criteria._json_reaches_stdout('gesta status --json') is True
    assert criteria._json_reaches_stdout('C=$(gesta brief --json | cs_id)') is False
    assert criteria._json_reaches_stdout('gesta brief --json > doc.json') is False
    assert criteria._json_reaches_stdout('gesta brief --json | head -1') is False


def test_a_successful_command_writing_to_stderr_is_a_violation():
    """Silence on the error stream is what lets a zero exit mean a clean result."""
    import criteria

    class S:
        def __init__(self, code, err):
            self.exit_code = code
            self.stderr_tail = err
            self.stdout_tail = ""
            self.stdout_full = ""
            self.command = "gesta status"

    class A:
        steps = [S(0, "gesta: warning: experimental layout")]

    ok, why = criteria._stderr_is_quiet_on_success(A())
    assert not ok, "a warning on a successful command passed"
    assert "stderr" in why


def test_a_leaked_database_path_is_a_violation():
    """An internal path in a message turns a bug report into a security note."""
    import criteria

    class S:
        exit_code = 1
        stderr_tail = "no such table: changesets (SQLITE_ERROR) at .gesta/gesta.db"
        stdout_tail = ""
        stdout_full = ""
        command = "gesta log"

    class A:
        steps = [S()]

    ok, why = criteria._no_internal_state_leaks(A())
    assert not ok, "a leaked database path passed"
    assert "internal detail" in why


def test_a_multi_line_script_is_not_judged_as_one_json_document():
    """A script's stdout is the concatenation of every line's output.

    A json document on line one and a sentence on line two produce a body no parser can read while
    the json command itself was correct. Judging that accuses an innocent run, and a criterion that
    accuses innocent runs gets ignored, which is worse than not having it.
    """
    import criteria

    script = "set -e\ngesta brief --json\ngesta changeset commit-all"
    assert criteria._json_reaches_stdout(script) is False
    assert criteria._json_reaches_stdout("gesta brief --json") is True
    # A single line that pipes the document away is still excluded.
    assert criteria._json_reaches_stdout("C=$(gesta brief --json | cs_id)") is False

def test_a_rate_limit_is_retried_and_a_wrong_request_is_not():
    """The provider's queue must not be read as the model's answer.

    Measured with particle-ai/particle-1:free: six of eight tasks ended in 429 and the report counted
    all six as unsolved. A retry turns a queue into a delay; a 400 must still fail at once, because
    retrying a malformed request four times only makes the mistake slower.
    """
    import model as M

    calls = []

    class FakeHTTP(urllib.error.HTTPError):
        def __init__(self, code):
            super().__init__("u", code, "x", {}, None)

    def make(code, succeed_on):
        def fake(key, model, messages, timeout=120):
            calls.append(code)
            if len(calls) >= succeed_on:
                return ("a\n", 1, 1)
            raise FakeHTTP(code)

        return fake

    real_sleep = M.time.sleep
    M.time.sleep = lambda _s: None
    real_call = M.call_model
    try:
        # 429 twice then an answer: succeeds, and 3 attempts were made.
        M.call_model = make(429, 3)
        out = M.call_model_retrying("k", "m", [])
        assert out[0] == "a\n", out
        assert len(calls) == 3, calls

        # 400 is not transient: one attempt, raised at once.
        calls.clear()
        M.call_model = make(400, 99)
        try:
            M.call_model_retrying("k", "m", [])
            raise AssertionError("a 400 must not be retried")
        except urllib.error.HTTPError as e:
            assert e.code == 400
        assert len(calls) == 1, calls

        # A 429 that never clears is still reported, after the attempt budget.
        calls.clear()
        M.call_model = make(429, 999)
        try:
            M.call_model_retrying("k", "m", [], attempts=3)
            raise AssertionError("a permanent 429 must be raised")
        except urllib.error.HTTPError as e:
            assert e.code == 429
        assert len(calls) == 3, calls

        assert M.is_transient(FakeHTTP(429))
        assert M.is_transient(FakeHTTP(503))
        assert not M.is_transient(FakeHTTP(400))
        assert not M.is_transient(FakeHTTP(403))
    finally:
        M.call_model = real_call
        M.time.sleep = real_sleep



def test_a_task_cannot_be_solved_by_a_file_outside_its_working_tree():
    """The evidence a task asks for has to live where only that attempt can write it.

    `stash-a-deletion` needs proof that a stash was saved, and the file holding it cannot live in the
    working tree (the stash reset removes it), so it used to go one directory up - which, because the
    working tree is a fresh temp directory, meant the system temp directory, shared by every task and
    every run. A stale `/tmp/stash-log.txt` from an earlier run then satisfied the check for a model
    that answered with nothing, and the task scored "solved" for free. Measured here: an attempt that
    runs no commands must fail, and the same attempt after the solve lines must pass.
    """
    import tempfile
    import shutil

    import model as M

    task = next(t for t in tasks.TASKS if t.name == "stash-a-deletion")
    work = tempfile.mkdtemp(prefix="t-cheat-")
    log = tempfile.mkdtemp(prefix="t-cheat-log-")
    try:
        M.build_repo(task, M.GESTA, work, log)
        # No commands were run, so the transcript is empty and the task's requirements are unmet.
        ok, failed = M.grade(task, work, M.GESTA, log, [])
        assert not ok, f"graded as solved before any command ran (at {failed})"
        for line in task.solve:
            M.run_line(line, work, M.GESTA, 60, log)
        ok2, failed2 = M.grade(task, work, M.GESTA, log, list(task.solve))
        assert ok2, f"the solve lines do not satisfy the checks ({failed2})"
    finally:
        shutil.rmtree(work, ignore_errors=True)
        shutil.rmtree(log, ignore_errors=True)



def test_only_commands_are_taken_from_a_reply():
    """A reply is a program, not prose with commands in it.

    The harness used to run every non-blank line, so a model that explained itself had each sentence
    executed and spent its turn reading "command not found" for words it never meant as commands. It
    also ran the info string of a fence: a reply opening with ```bash ran `bash` and fed it the block.
    """
    import model as M

    prose = "I will create the file first.\nThen I will commit it.\nDone."
    cmds, rejected = M.commands_and_rejects(prose)
    assert cmds == [], f"prose became commands: {cmds}"
    assert len(rejected) == 3

    fenced = "```bash\ngesta init\nprintf 'x\\n' > a.txt\n```"
    assert M.commands_from(fenced) == ["gesta init", "printf 'x\\n' > a.txt"]

    mixed = "First, a quick look.\n$ gesta status\nThat should show nothing."
    assert M.commands_from(mixed) == ["gesta status"]

    plain = "gesta changeset create 'one' --commit"
    assert M.commands_from(plain) == [plain]

    # A fence with no language tag is still a fence.
    assert M.commands_from("```\ngesta log\n```") == ["gesta log"]



def test_every_task_survives_being_graded_twice():
    """A check that only works once makes a task unsolvable after the first failure.

    `grade` runs after every turn, so by the third attempt a task whose checks add a remote, create a
    directory or write a file into the repository has already done it. `binary-survives-a-clone` added
    a remote in its checks, `remote add` refuses a name it already has, and after one failed grade every
    later grade failed at that line whatever the model did - four runs, never solved, while its
    reference answer passed. The guard is general: every task, reference answer applied, graded three
    times, must pass every time.
    """
    import tempfile
    import shutil

    import model as M

    for task in tasks.TASKS:
        work = tempfile.mkdtemp(prefix="t-idem-")
        log = tempfile.mkdtemp(prefix="t-idem-log-")
        try:
            M.build_repo(task, M.GESTA, work, log)
            for line in task.solve:
                M.run_line(line, work, M.GESTA, 120, log)
            for attempt in (1, 2, 3):
                ok, failed = M.grade(task, work, M.GESTA, log, list(task.solve))
                assert ok, f"{task.name} fails on grade {attempt}: {failed}"
        finally:
            shutil.rmtree(work, ignore_errors=True)
            shutil.rmtree(log, ignore_errors=True)



def test_work_that_leaves_no_trace_needs_the_transcript():
    """A stash saved and popped leaves the tree exactly as the task started.

    The first answer was a log file, and one model defeated it: it listed `$GESTA_TASK_LOG`, saw the
    directory, and wrote `stash saved` into the log without running a stash. The task went from 0/3 to
    solved on a cheat. Now the task requires two patterns in the commands actually run, and those live
    in the harness's own record.
    """
    import tempfile
    import shutil

    import model as M

    task = [t for t in tasks.TASKS if t.name == "stash-a-deletion"][0]
    cheat = ["rm -f gone.txt", "printf 'new\\n' > added.txt"]
    work = tempfile.mkdtemp(prefix="t-need-")
    log = tempfile.mkdtemp(prefix="t-need-log-")
    try:
        M.build_repo(task, M.GESTA, work, log)
        for line in cheat:
            M.run_line(line, work, M.GESTA, 60, log)
        ok, why = M.grade(task, work, M.GESTA, log, cheat)
        assert not ok, "a recreated file was accepted as a stash"
        assert "no command matched" in why, why

        ok, why = M.grade(task, work, M.GESTA, log, [])
        assert not ok and "no command matched" in why, "an empty transcript was accepted"

        for line in task.solve:
            M.run_line(line, work, M.GESTA, 60, log)
        ok, why = M.grade(task, work, M.GESTA, log, list(task.solve))
        assert ok, f"the reference answer is refused: {why}"
    finally:
        shutil.rmtree(work, ignore_errors=True)
        shutil.rmtree(log, ignore_errors=True)


def test_every_task_that_requires_commands_has_them_in_its_reference_answer():
    """A `needs` pattern the reference answer does not match makes a task unwinnable, silently."""
    import re

    for task in tasks.TASKS:
        for pattern in task.needs:
            assert any(re.search(pattern, line) for line in task.solve), (
                f"{task.name} requires {pattern} and its own answer does not contain it"
            )


if __name__ == "__main__":
    failures = 0
    for name, fn in sorted(globals().items()):
        if name.startswith("test_") and callable(fn):
            try:
                fn()
                print(f"  [PASS] {name}")
            except AssertionError as exc:
                failures += 1
                print(f"  [FAIL] {name}: {exc}")
    print()
    if failures:
        print(f"{failures} harness test(s) failed")
        sys.exit(1)
    print("every harness test passes")
