# Reviewing a pull request

Every pull request gets one automated first read from `pr-agent`, as a comment. It summarises the
diff and lists what looks wrong.

It is advice, not a gate. The gate decides whether a tree is releasable and its answer decides a
merge; a model's opinion does not, and a step whose reply differs between runs has no business in
that position.

The run uses free models from OpenRouter, in fallback order, with auto-approval off. If none of
them answers, the run fails without spending anything.

One PR, one comment: the workflow does not run on `synchronize`, so pushing more commits to a pull
request does not add another review.

## Model order

The largest model in the free set answers first. It is a shared pool, so a rate limit still falls
through to the next entry rather than failing the run; `output_run_details` names whichever model
actually replied.
