# The harness

`bench/harness` measures whether a person or an agent can do a day of version-control work with
gesta. The other benchmarks in `bench/` call the binary and check a number; this one asks what
happens when somebody is handed a job and a shell.

## Running it

```
python3 bench/harness/run.py                  # every task, one attempt each
python3 bench/harness/run.py --task tags      # one task, and nothing if the name is wrong
python3 bench/harness/run.py --selftest       # does any check pass without the work?
python3 bench/harness/test_harness.py         # the instrument's own tests
```

`GESTA_BIN` chooses the binary. `GESTA_HARNESS_RUNS` chooses where the run record lands, default
`runs/`. Every run writes `run.json` with each attempt, each command, its exit code, its duration,
and what ended it.

## The three outcomes

A task ends as `pass`, `fail`, `timeout`, or `error`, and the last two are not failures.

`timeout` means the clock ended the attempt. Recording that as a wrong answer blames the work for
the budget, and it is a mistake worth naming because a runner that keeps an attempt whenever its
output directory is non-empty makes exactly that mistake: a rollout stopped at a time limit looks
identical to an agent that decided to stop, and the reader then attributes the stop to the last
edit.

`error` means the task itself is broken, either because its setup did not build a starting state or
because the reference answer did not run. Scoring the checks after that measures the task, not the
tool.

`not-run` exists for a check that never executed. A check that did not run is not a check that
passed, and a harness that cannot tell those apart reports on work nobody did.

## Why every task carries a reference answer

A check that has never been passed measures nothing: a broken check and a broken tool look exactly
the same from outside. `solve` is the known-good path, the runner proves every check passes along
it, and only then does any other attempt get scored.

## Why the checks are tested against doing nothing

`solve` proves the checks can pass. It does not prove they can fail. `--selftest` runs each task's
setup, skips the reference answer, and requires that not every check passes. A task that passes is
a task that measures agreement with itself.

This found three faults that a passing run could not:

- `review-before-landing` ran the review inside the check. The check performed the goal instead of
  verifying it, so the task would have passed with no work done.
- `refuse-a-stale-landing` ran the landing inside the check, for the same reason.
- `stash-a-deletion` restored the state the task starts in, so observing the files alone could not
  tell the work from the starting state. It now requires that a stash was made and then dropped.

## What the environment carries

A task's commands run in a scrubbed environment: an allowlist of variables needed to execute at
all, plus an explicit list checked one entry at a time. A secret-shaped name is dropped even when
it is on the list, because the list is about function and that rule is about risk.

Credentials do not appear in the explicit list. A task that pushes to a real bucket is a task that
can leak a key, and both remote tasks use a local directory.

The scrub is tested, not assumed: one test exports an off-list credential and requires that it does
not reach the task, and another requires that no explicitly kept name looks like a credential.

## Known limits, stated rather than implied

The tasks are eight. A day of version control has more gestures than eight, and a task set this
size finds a tool that cannot do the common ones, not one that cannot do the rare ones.

No task drives an agent by default. The harness scores a fixed reference answer and whatever a caller provides
through the same interface, so measuring a model's behaviour is possible but is not what the runs in
`runs/` contain.

A check on file contents cannot tell a stash from a saved copy unless it also asks about the stash
list. Where a task needs evidence that a state passed through, that evidence is written outside the
working tree, because saving a stash resets the tree and takes untracked files with it.


## Two layers, because one hides a third of the signal

A task can succeed while the tool behaved badly: a command prints the right file and also writes a
warning into the machine-readable stream, or crashes after the work is written. Scoring only the
deliverable reports none of that. The harness benchmark literature puts the size of the gap at
31.1% of runs: task success while failing at least one criterion about how.

So every attempt is scored twice. The first layer asks whether the job got done. The second asks
whether the tool honoured five obligations while doing it:

| Criterion | Rejects |
|---|---|
| quiet-stderr | a successful command writing to the error stream |
| failure-explains | a refusal with no message |
| no-internal-leak | a database path, a raw SQL error, or a panic reaching the reader |
| no-panic | exit 101, which is a crash rather than a refusal |
| json-one-document | `--json` output a parser cannot read |

The criteria read the same recorded steps the checks read, so they cost one pass over evidence that
already exists. They are also easy to get wrong in the direction of accusing innocent runs, and a
criterion that accuses innocent runs gets ignored. Two exclusions keep it honest: a command whose
output was piped or redirected away is not judged, and neither is a multi-line script, whose stdout
is the concatenation of every line rather than the property of one command.

## Numbers carry intervals, and the interval comes from tasks

`pass@k` is the chance at least one of k attempts succeeds, which is capability with retries.
`pass^k` is the chance every attempt succeeds, which is reliability without one. A consumer who gets
one attempt needs the second, and a report showing only the first measures something nobody buys.
The distance between them is the size of the reliability problem still unsolved, and the report
prints it.

Variance decomposes into a between-task term divided by the task count and a within-task term
divided by tasks times runs. Adding runs shrinks only the second, and on agent work the first is
usually larger, because a task set holds a few trivial instances, a long middle, and some nothing
solves. The bootstrap therefore resamples tasks and never runs: resampling runs would treat repeats
of one easy task as independent evidence and report an interval too narrow to be useful.

A single task reports `[0, 100]` rather than a zero-width interval, because one observation carries
no information about spread and printing certainty from it is a lie with a decimal point.

## A passing score is evidence only if the instrument can see a defect

`--selftest` proves the checks can fail. That is necessary and not sufficient: it says the checks
notice when the work is missing, not that the instrument notices anything finer.

`--mutate` plants a known defect in the reference answer and requires that something catches it.
Nineteen are planted across the task set: a wrong commit message, a warning on a successful command,
a leaked database path, a `--json` stream no parser can read. Every one must be caught, by the task
checks or by a criterion.

This is the part that found real faults rather than confirming the obvious. It found a criterion
that read a truncated tail and therefore could not parse anything, one that judged a script's
concatenated output as if it belonged to the JSON command inside it, and two mutants whose planted
defect never reached the code path they claimed to test. Without mutation those four would have
looked like a clean bill.

## Driving a real model

`bench/harness/model.py` runs each task's goal through a model, executes the commands it asks for,
and grades the result with the task's own checks. Token counts come from the provider's `usage`
field, not from bytes divided by four, because the provider bills tokens and does not bill a guess.

```
OPENROUTER_API_KEY=... python3 bench/harness/model.py --model <model> [--tasks a,b] [--out f.json]
```

The first measured run, on a free model:

| | |
|---|---|
| model | `particle-ai/particle-1:free` |
| solved | **2 of 8** |
| tokens | 41,000 (20,188 prompt, 20,812 completion) |
| seconds | 202.6 |

A free provider rate-limits per minute and says so with a status code rather than with a wrong
answer. The first run had **six of eight tasks end in 429** and the report counted all six as
unsolved, which is a statement about the provider's queue and not about the model or the tool. It now
retries 408, 425, 429 and the 5xx family with a backoff of 2, 4 then 8 seconds, and labels a refusal
that survives the budget as `provider` rather than as a wrong answer. The same run then finished with
**no provider failures** and eight real attempts. A 400 or a 403 is not retried: repeating a
malformed request only makes the mistake slower.

## Measured through MCP on 07/12/2026, and what it took to make the number honest

The MCP benchmark asks four tasks that the server's own tools can answer, with no shell. Before any
of it meant anything, three instrument faults had to be fixed, and each one had been turning a
working tool into a wrong number:

- **A reasoning model's reply is `content: null`.** The OpenRouter client read
  `message.content` and returned `None`; the run then indexed into it. `nvidia/nemotron-3-ultra-550b-a55b:free`
  answers with its words in `reasoning`, so every turn produced `None` and the run ended in a crash or
  a zero. `reply_text` now handles four shapes in one place: plain content, native `tool_calls`, a
  reasoning-only reply, and an empty `choices` list, which raises with the reply it could not read.
- **The session was never initialised.** `initialize` was sent, its reply was left in the stream, and
  `protocolVersion` was `2024-11-05` while the server answers `2026-07-28`. A model that answered "no
  tools were provided" was reported as a model failure. The harness now reads the initialize reply,
  raises on an error there, and refuses to score a session whose `tools/list` is empty.
- **A provider refusal was scored as a wrong answer.** `google/gemma-4-31b-it:free` answered every
  task with `HTTP 429 ... temporarily rate-limited upstream` and the summary read `0/4 solved`. A 429
  or an auth failure says nothing about the model or the tool; those tasks now print `NOT RUN` and the
  summary counts them apart, and the exit code is not a failure when the only misses are refusals.

Three consecutive runs after the fixes, 4 tasks each, free models only:

| Model | run 1 | run 2 | run 3 |
|---|---|---|---|
| `nvidia/nemotron-3-ultra-550b-a55b:free` | 4/4 | 4/4 | 4/4 |
| `nvidia/nemotron-3.5-lightning:free` | 4/4 | 4/4 | 4/4 |
| `nvidia/nemotron-3.5-super-vl:free` | 4/4 | 4/4 | 4/4 |
| `nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free` | 4/4 | 4/4 | 4/4 |
| `liquid/lfm-3-1.7b:free` | 0/4 | 0/4 | 0/4 |

Read this as a ceiling, not a ranking. The four tasks are one call each for a model that can follow
the JSON-RPC instruction, so 4/4 means "the tool answers and the protocol is discoverable", which is
exactly what the previous paragraphs could not establish. It does not separate a strong model from a
weak one: a 1.7B model scores 0/4 on the same tasks, so the floor is real, but every model above that
floor saturates. A frontier number needs tasks with more than one decision in them, and that is a
different benchmark.

A provider that refuses the request (rate limit, auth, credit) is not a data point about the model.
The previous tables in this file mixed the two, and this section exists so the next person does not.

## A paid gateway, measured before its credit ran out

Two more gateways were tried because a free-tier number is not a frontier number. Both faults they
exposed were in the harness, not in the model:

- **`403 error code 1010`.** A gateway behind Cloudflare refuses `Python-urllib/3.x`. The same call
  with `gesta-harness/1.0` succeeds, so the client now sends an agent.
- **`https://host/v1/v1/chat/completions`.** The base URL already carries the version segment, and
  the harness appended another. The gateway answered with an HTML page and the run reported a JSON
  decode error, which reads like a bad model reply.

Both are fixed and covered by `test_the_generic_client_sends_an_agent_and_one_version_segment`.

A fourth fault turned up while measuring, and it was the worst of the four:

- **A fabricated answer scored as solved.** `openai/gpt-5-nano` answered `status_is_clean` with
  `{"jsonrpc":"2.0","id":1,"result":{"state":"clean","working_tree":[]}}` and called no tool at all,
  and `_answer_matches` found the word "clean" in that invention and scored the task. On
  `latest_commit_message` it invented `cs1234 ... "Fix race condition in cache invalidation"`. Two of
  four tasks were scored on text the model wrote about a server it never asked. A task now counts only
  if at least one `tools/call` reached the server, and the record carries `tool_calls` so a reader can
  see it.

After that guard, on the paid OpenRouter account with the key limit raised:

| Model | run 1 | run 2 | run 3 |
|---|---|---|---|
| `anthropic/claude-haiku-5.5` | 4/4 | 4/4 | 4/4 |
| `google/gemini-2.5-flash-lite` | 4/4 | 4/4 | 4/4 |
| `openai/gpt-5-nano` | 3/4 | 2/4 | 1/4 |

`gpt-5-nano` is the first model in this file that does not saturate the set, and the shape of its
failures is the interesting part: it alternates between calling a tool and narrating a plausible
result. That is the behaviour the guard exists to catch, and before the guard it would have read 4/4.

Four tasks were also a ceiling because every one of them is a single read. The nine tools added on
07/12 - branch create, switch and list, stash save, list and pop, undo, redo, the operation log -
had never been measured. Five tasks now cover them, and each one is written so the answer cannot come
from the prompt: the setup creates a branch or a stash the model is not told the name of, and the check
reads the repository rather than the reply. Two checks had to be tightened after the first run
(`stash list | grep -q .` matched the line `no stashes`, and the undo check passed without the branch
ever existing), which is the same lesson as the fabricated-answer guard: a check that can pass on an
absent tool call measures nothing.

With nine tasks:

| Model | Result |
|---|---|
| `anthropic/claude-haiku-5.5` | **9/9**, every task in 1-2 turns, 1.0-4.2 s |
| `openai/gpt-5-nano` | **5/9**, failing `latest_commit_message`, `status_is_clean`, `stash_then_list` and `read_the_operation_log` |

The spread is the point. Four tasks read 4/4 for every model above a 1.7B floor; nine tasks separate
them, and the failures land on the tasks that need a write tool rather than a read tool.

Nine tasks still saturated every frontier model: `claude-opus-5.5`, `claude-sonnet-5.5`, `gpt-5.6-luna`
and `gemini-3.5-flash-lite` each scored **9/9**. The nine are all one call each, so a model that can
follow the JSON-RPC instruction reaches the ceiling. Four tasks were added where the answer has to be
composed across calls and no single reply holds it:

| Task | What it needs |
|---|---|
| `read_an_older_version` | `gesta_log` to find the previous changeset, then `gesta_read_file` at that changeset |
| `find_deleted_text_in_history` | `gesta_grep` with `history: true`; the line is gone from every file |
| `name_the_conflict` | `gesta_merge_conflicts` after two branches changed one file |
| `commit_only_one_path` | stash the other path, snapshot, commit, pop, and report what is left |

One of these was wrong when it was written, and the model said so: the setup for
`commit_only_one_path` used `mv a.txt wanted.txt`, which produces three changes - an add, a delete and
a modify - while the question says two. `claude-opus-5.5` reported "three changes, not the two the task
describes" and refused to guess, and was scored as a failure for being right. The setup now edits two
committed files. That is the second time in this file a failing score was the instrument's fault, and
the lesson is the same each time: read the transcript before believing the summary.

Thirteen tasks, paid key:

| Model | Result |
|---|---|
| `anthropic/claude-opus-5.5` | **13/13** |
| `anthropic/claude-sonnet-5.5` | **13/13** |
| `anthropic/claude-haiku-5.5` | **13/13** |
| `google/gemini-3.5-flash-lite` | **13/13** |
| `openai/gpt-5.6-luna` | **12/13** |
| `openai/gpt-5-nano` | **10/13** |

Every frontier model still saturates, so the set is a floor for them and a real measurement only for
the small models. The honest statement is: gesta's MCP surface is reachable and usable by any model
above `gpt-5-nano`, and `gpt-5-nano` is where it starts to break. A ranking among frontier models needs
tasks with more open-ended composition than four fixed shapes, and this file does not claim to have
them.

The same four tasks through a paid gateway earlier in the day gave `cc/claude-haiku-5-5` 4/4 and
`google/gemini-2.5-flash-lite` 4/4 on four consecutive runs. `cc/claude-opus-5-5` never ran there: the
gateway wanted 16,986 tokens for one request with 14,248 left and answered `402`, which the harness
prints as `NOT RUN`.

The tasks are still one call each, so the ceiling is a floor, not a ranking: every model above a 1.7B
floor saturates them except `gpt-5-nano`, and `liquid/lfm-3-1.7b:free` scores 0/4.

## The model runs on a schedule

`.github/workflows/frontier.yml` runs `bench/harness/mcp_bench.py` on the free OpenRouter matrix every
Monday, and on `workflow_dispatch` for a deliberate re-measure. It is separate from the pull-request
gate because a free provider rate-limits and a provider outage must not turn a code change red. The
job builds the binary first, then skips with a notice when `OPENROUTER_API_KEY` is not configured, so
a fork does not fail for a missing secret. Each matrix entry uploads its JSON as an artifact; the
secret is read from the environment and never printed. This is where a frontier number comes from:
the table in `docs/thresholds.md` records the budget, and this job records the run.

## Known limits

The task set is eight. A day of version control has more gestures, and a set this size finds a tool
that cannot do the common ones, not one that cannot do the rare ones. The intervals say so rather
than hiding it.

`pass^k` on a model run mixes two sources of nondeterminism, the tool and the model, and the report
does not separate them. A single model at temperature 0 is one sample, not a measurement of "agents".

## What a task costs, beyond whether it passed

A pass rate says a tool can do the work. It says nothing about what the work cost, and the published
harness benchmark that held the model fixed found cost moving 17.5x across harnesses while quality
stayed within about 17 points.

So every attempt is priced in the units a caller pays: bytes read (everything the tool wrote, which
is what enters a transcript), turns (how many commands the answer needed), and cost per pass (bytes
over the tasks that passed, which is the only figure two harnesses can be compared on).

```
cost
  8/8 passed
  cost per pass   25 estimated tokens (100 bytes)
  turns per pass  2.5
```

**The harness used to charge one turn of its own to every task.** A solve phase runs as one shell that
ends with `set > vars.sh` so a check can source the variables; that line was counted as a command the
solver chose. On the eight-task suite it read 3.5 turns per pass where the solver ran 2.5 - 28 turns
counted, 20 run. The line is now introduced by `# harness: capture` and counting stops there.

Turns are worth getting right because they are the half of the cost a caller controls: bytes come back
whether the answer was efficient or not, but a turn is a round trip the caller paid to wait for.

Three exclusions keep the figure honest, and each one is a way to get it wrong:

- Setup and checks are not charged. They are the harness's work, and charging them lets a cheap
  tool look expensive because the harness scanned a large tree to build a starting state.
- A turn is a command the solver chose. `set -e` is not one, and neither is a setup line.
- Division is by passes, not attempts. A harness that fails half its tasks cheaply has earned no
  passes, which is reported as the absence of a figure rather than as zero.

Cost and quality travel together. `compare.py` prints the ratio next to the quality gap, because a
cost win with a quality loss is not a win.

## Against git, on the same questions

Six jobs, each written twice, priced by the same ledger:

Three repository shapes, six jobs each. The shapes differ in what they stress: a few files with one
edit each, forty small files in deep paths, and a tree with deletions.

```
shape           gesta/pass   git/pass   ratio  quality
small                   15         20   0.75x  +0.0
wide                    69         69   1.00x  +0.0
deleting                12         18   0.67x  +0.0

pooled            32 estimated tokens against 36          0.89x
```

The three ratios are not the same number, and that is the finding. A comparison measured on one
repository shape is a statement about that repository: the same tool is 25% cheaper on a small tree,
33% cheaper when deletions are involved, and exactly equal when the paths are deep and the files are
many. Reporting 0.75x alone would be true and misleading in the same sentence.

This is the split advice any evaluation text gives: the unit of measurement has to match the unit
over which the claim is made. A row-level split claims generalization it cannot support, and a
single-shape benchmark claims a cost it cannot support.

Two jobs were also asking questions that one shape could not answer. `read-one-file` named
`notes.txt`, which exists in one shape and in no other, and `git grep alpha` found nothing outside
it. Both tools failed, the job was scored as unanswered for both, and the ratio was computed over a
job neither side had done. A job both tools fail is two errors rather than a comparison, and the
shape now supplies the file name and the search word.

## A model ran the tasks

For two years of this document the sentence above said no task drives a language model, and a project that
claims to be for agents with no agent measurement has a claim rather than evidence. `bench/harness/model.py`
closes that. Run on 2026-12-02 against a free model, with token counts from the provider's usage field
rather than bytes divided by four:

```
model    nvidia/nemotron-3-ultra-550b-a55b:free
solved   5/8
tokens   48,601  (prompt 40,955, completion 7,646)
seconds  262.3
```

```
task                        result      tokens   seconds  turns
first-commit                ok             862      7.4      2
undo-and-redo               ok             244      2.5      1
review-before-landing       ok           3,140     22.6      4
branch-and-land             ok           4,603     31.6      6
refuse-a-stale-landing      ok           7,189     47.6      4
recover-with-brief          failed       3,012     20.6      6
stash-a-deletion            failed       7,933     74.0      6
binary-survives-a-clone     failed      21,618     56.0      6
```

What the transcripts say, which the totals do not:

- **The first task begins with the wrong verbs.** `first-commit` opened with `gesta add notes.txt` and
  `gesta commit -m`, neither of which exists here, then recovered through `gesta changeset create` and
  `changeset commit` on turn two for 862 tokens. A git-trained model pays for that recovery on every task.
- **Reading a refusal is not the hard part.** `refuse-a-stale-landing` passed in four turns: the tool's
  message about a moved target was enough to act on.
- **The expensive failure is the one that looks simplest.** `binary-survives-a-clone` burned 21,618 tokens
  and six turns - half the run's budget - against 862 for `first-commit`. Turn count alone would have
  called it an ordinary task.
- **`stash-a-deletion` failed slowly**: six turns, 74 seconds, 7,933 tokens.

A second free model, `google/gemma-4-31b-it:free`, could not be measured: six of eight tasks came back
`429 temporarily rate limited`. That is a fact about the free tier, not about the tool, and it is recorded
so the next person does not read it as a harness failure.

One model, one run, and a free one. This is evidence where there was none, not a benchmark: it supports
"a model can complete five of eight everyday tasks through this CLI" and says nothing about git.
## The same six tasks through git, and what the gap is made of

A number with nothing beside it cannot say whether the tool helped: a model that has seen git in its
training data could be carrying the CLI rather than the CLI carrying the model. `bench/harness/model_git.py`
runs the six tasks whose goals survive translation through git, with the same model, the same six turns
and the same grading style.

```
                    git                        gesta
solved              6/6                        2/6
tokens              10,645                     56,907
seconds             238.3                      261.1
```

```
task                      git                 gesta
first-commit              ok     590 tok      ok      861 tok
branch-and-land           ok   3,191 tok      FAIL  4,661 tok
review-before-landing     ok     861 tok      ok   32,315 tok
undo-and-redo             ok     582 tok      FAIL  3,605 tok
stash-a-deletion          ok   2,116 tok      FAIL  3,284 tok
binary-survives-a-clone   ok   3,305 tok      FAIL 12,181 tok
```

### The gap is discovery, not reasoning

A verbose run of one task shows what the model does when a command does not answer:

```
turn 1: ['gesta --help', 'gesta review --help', 'gesta review risky', 'gesta diff risky',
         'gesta show risky -p', 'gesta review risky --format=json',
         'gesta review risky --check=stale-refs', 'gesta review risky --check=dead-code',
         'gesta review risky --check=unused', 'gesta review risky --check=call',
         'gesta review risky --check=imports', 'gesta review risky --detailed',
         'gesta review risky --comprehensive', 'gesta review risky --pedantic', ...]
```

That is 70-odd invented flags in one turn. The model is not reasoning badly; it is guessing an interface
it was never shown, and every guess is a full round trip. `review-before-landing` "succeeded" at 32,315
tokens, thirty-seven times the cost of the same task through git, and it succeeded despite the guessing.

### What this changes

Three of the four failures are one-line verbs the model knows in git and cannot find here: `stash`,
`undo`, `clone` a binary tree. The work those failures point at is not a smarter model or a cheaper
store. It is a command surface a model can learn in one screen: a `gesta guide` that lists the twelve
verbs with their arguments, error messages that name the nearest real flag instead of rejecting an
invented one, and help output measured in tokens because it is paid for by the caller.

### The honest limit of the comparison

The baseline is not neutral: git is in this model's training data and gesta is not, so part of the gap is
familiarity rather than quality. What the number does measure is the thing this project claims to care
about - what an agent pays to use the tool for the first time - and on that question 2/6 at 5.3 times the
token cost is the answer today.

## What the guide and the verbs were worth, over four runs

The section above ends at "2/6 at 5.3 times the token cost is the answer today". Two changes were made
from those transcripts - a first screen (`gesta guide`, #628) and the verbs a git user types
(`gesta commit -m`, `gesta stash`, `gesta undo --keep`, #631) - and then the same six tasks were run
again, four more times, same model, same turn budget.

```
                    no guide     + guide     + verbs     repeat     repeat
solved                 2/6         3/6         3/6        4/6        4/6*
tokens                56,907      20,951      28,283     34,718
first-commit         861 tok 2t  866 tok 2t  242 tok 1t  241 tok 1t  238 tok 1t
branch-and-land     4,661 FAIL  3,264 FAIL  1,236 tok  4,750 tok   316 tok 1t
review-before-land  32,315 tok  2,853 tok   2,527 tok  2,791 tok  12,244 tok
undo-and-redo       3,605 FAIL    507 tok   3,252 FAIL   376 tok  1,081 tok
stash-a-deletion    3,289 FAIL  3,289 FAIL  10,906 FAIL 16,392 FAIL  296 tok
binary-clone       12,181 FAIL 10,172 FAIL  10,120 FAIL 10,168 FAIL   0/1
```

`*` the last column crashed inside the harness on the binary task (`UnicodeDecodeError` on bytes the
command printed) and was re-run for that task alone; the crash is fixed in #636.

What the table supports and what it does not:

- **The cheap tasks got cheap and stayed cheap.** `first-commit` costs 238-866 tokens across five runs
  and one turn in every run after the verbs landed; `branch-and-land` went from a six-turn failure to
  one turn and 316 tokens in the best run.
- **The solved count is noisy.** 2, 3, 3, 4, 4 out of 6 across five runs. One run per column cannot
  separate the guide's effect from the model's mood, and `undo-and-redo` both passed at 507 tokens and
  failed at 3,252.
- **A turn with no commands is not an attempt, and prose is not a command.** Two instrument faults
  made every number above pessimistic in a way that looked like the tool's fault. The parser took
  every non-blank line of a reply as a command, so a model that explained itself had its sentences
  executed and spent the turn reading failures it never caused; it also ran the info string of a fence,
  so a reply opening with a fence tried to run the fence's language. And an empty reply - a reasoning
  model spending its completion budget and returning the string - consumed one of the six attempts, so
  half a task's budget could go to the provider. Both are fixed, and the same model on the same eight
  tasks went from **2/8 to 4/8** (`nodecode-cyber-v1`, one run each, so a direction rather than a rate;
  61,350 tokens against 95,501, the extra turns being real work rather than retried silence).

- **One run of this model cannot support a claim.** Four runs of the same eight tasks, same model
  (`nodecode-cyber-v1`), after both instrument fixes: **4, 6, 2 and 3 of 8 solved** - a range of four
  tasks - at 95,501, 75,546, 89,121 and 88,715 tokens. The mean is 3.75/8, and nothing in the spread
  is attributable to the tool: the tasks are rebuilt from scratch each run and the model is the only
  variable.

  Per task across those four runs:

  | task | solved |
  |---|---:|
  | `review-before-landing` | 4/4 |
  | `undo-and-redo` | 3/4 |
  | `stash-a-deletion` | 3/4 |
  | `recover-with-brief` | 2/4 |
  | `first-commit` | 1/4 |
  | `branch-and-land` | 1/4 |
  | `refuse-a-stale-landing` | 1/4 |
  | `binary-survives-a-clone` | **0/4** |

  `first-commit` at one in four is the surprise: the table above records it as solved in every run at
  238-866 tokens, and those runs predate the two instrument fixes. A task that costs one turn in one
  run and six in the next says more about the model than about the command line.

- **`binary-survives-a-clone` was unsolvable, and not because of the tool.** Its checks added a remote,
  created two directories and cloned into one of them - and `grade` runs after every turn, so after the
  first failed grade the next one failed at `remote add` ("already exists"), whatever the model had
  done. Four runs, never solved, while the reference answer passed: the task could not be won. The
  checks now clear what they create and tolerate the remote they already added; the reference answer
  passes three grades in a row, and `test_every_task_survives_being_graded_twice` holds every task to
  that. With the task winnable the model still does not win it, but for a different reason: nine turns,
  18,000 completion tokens and **no command in any of them** - the provider returning nothing, which is
  the same silence the harness now refuses to charge as an attempt.

- **`stash-a-deletion` was won by writing the evidence file, then won honestly once the evidence
  moved to the transcript.** Its check read `$GESTA_TASK_LOG/stash-log.txt`, and the goal never
  mentioned a log, so the only way to fill it was to redirect `gesta stash save` into a path the task
  did not name. A model that listed the environment found it and wrote `stash saved` into the file by
  hand: solved, without running a stash. Measured after the change - the check now reads only the
  repository, and the task requires two patterns in the commands actually run - the same model solves
  it **2/2** in six and seven turns, with a real `gesta stash save` and `gesta stash pop` in the
  transcript. Before: 0/3 by honest means.

- **With a model that answers every turn, the number is 7-8 of 8.** `nvidia/nemotron-3-ultra-550b-a55b:free`,
  three runs of the eight tasks, all fixes in place:

  | run | solved | tokens |
  |---|---:|---:|
  | 1 | 7/8 | 80,984 |
  | 2 | 7/8 | 51,445 |
  | 3 | **8/8** | 61,605 |

  Mean **7.33/8**. Per task over the three runs:

  | task | solved |
  |---|---:|
  | `first-commit` | 3/3 |
  | `branch-and-land` | 3/3 |
  | `review-before-landing` | 3/3 |
  | `undo-and-redo` | 3/3 |
  | `stash-a-deletion` | 3/3 |
  | `recover-with-brief` | 3/3 |
  | `refuse-a-stale-landing` | 2/3 |
  | `binary-survives-a-clone` | 2/3 |

  Six tasks at 3/3. The two at 2/3 each failed once: `refuse-a-stale-landing` (provider timeout on
  one run) and `binary-survives-a-clone` (one run took a path the checks did not anticipate; the task
  is stable on the reference answer). Both are noise, not tool failures.

- **Eight runs of this model, after all three fixes `nvidia/nemotron-3-ultra-550b-a55b:free`,
  three runs of the eight tasks, all three instrument fixes in place:

  | run | solved | tokens | seconds |
  |---|---:|---:|---:|
  | 1 | 6/8 | 42,033 | 324 |
  | 2 | 7/8 | 43,247 | - |
  | 3 | 5/8 | 63,774 | - |

  Mean 6/8. Per task over the three runs: `first-commit` 3/3 (238 tokens and one turn in the first run,
  the same figure this file recorded for it before the verbs landed), `review-before-landing` 3/3,
  `undo-and-redo` 3/3, `refuse-a-stale-landing` 3/3, `binary-survives-a-clone` **3/3** - the task that
  was unwinnable before #670 - `recover-with-brief` 2/3, `branch-and-land` 1/3, and `stash-a-deletion`
  **0/3**.

  The model was chosen by measurement: nine free models were asked one trivial task twice, and this one
  and `baidu/ernie-5.5-flash-preview` were the only two that returned commands both times. The rest
  returned the empty string, which is what made the earlier tables in this section unreadable.

- **Eight runs of this model, after all three fixes, score 2 to 6 of 8.** Four more runs with the
  task checks fixed (#670): 3/8, 2/8, 5/8 and 4/8, at 99,699, 100,358, 80,263 and 95,501 tokens. Across
  all eight runs the score has been 2, 3, 4, 5 and 6 of 8 at 75,000-100,000 tokens. Per task over the
  last four: `review-before-landing` 4/4, `recover-with-brief` 3/4, `first-commit` 2/4,
  `undo-and-redo` 2/4, `stash-a-deletion` 2/4, `branch-and-land` 1/4, `refuse-a-stale-landing` 0/4,
  `binary-survives-a-clone` 0/4.

  That supports one sentence: `review-before-landing` is stable, so the tool is not what is failing
  there. It does not support "gesta solves N of 8". Both tasks at zero are dominated by replies that
  carried no command, which is the provider; the task that reached zero before #670 was the task's own
  checks. Confusing the two is how a harness blames the wrong half of the system. Until a model answers
  on every turn, the honest line is the range and the per-task table, not a mean that hides a four-task
  spread.

- **What the older table said, and what it is worth.** It recorded `stash-a-deletion` passing once at
  296 tokens and burning 16,392 in another run, and `binary-survives-a-clone` never passing since the
  guide landed, at about 10,000 tokens a try.

  **The 296-token pass is not evidence of the model doing the work.** That task needs proof that a
  stash was saved, and the file holding it was written one directory above the working tree - which,
  because the working tree is a fresh temp directory, is the system temp directory, shared by every
  task and every run. A `/tmp/stash-log.txt` left by an earlier run satisfied the check, so an attempt
  that ran nothing could score "solved"; the file in this container is dated nine hours before the run
  it was credited to. `GESTA_TASK_LOG` now names a fresh directory per attempt and the task reads the
  log from there, and `test_a_task_cannot_be_solved_by_a_file_outside_its_working_tree` fails if that
  ever regresses. Every `stash-a-deletion` figure in this file predates the fix and should be read as
  "passed, if it passed, for a reason that was not the model". Both have a working command sequence verified by hand
  (`stash; stash pop; checkout <file>`) and `remote clone <dir> <dest>`), so what remains is discovery,
  not capability.
