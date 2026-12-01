## What was wrong

The defect, in the terms a user would describe it. If it is a feature, what did not exist and what a
user had to do instead.

## Why this fix

Not "I changed the function" but why this function is the right place. If there was a competing fix,
say why this one.

## The check

Which test or command fails without this change, and its output. Paste the run, not a claim:

```
cargo test --release <name>
```

## Measured, if it is about cost

Before and after, on the same machine, with the same input. A change that claims to be faster without
a number is not faster yet.

## Left undone

What this deliberately does not fix, so a reviewer does not have to guess whether it was missed or
decided.
