# Approval policy

`gesta` already refuses a push to a protected branch unless somebody other than the pusher signed
off on the changeset. An approval policy extends that from "this branch is protected" to "these
changes need a sign-off": it applies to `gesta land` and to a push, whether or not the branch is
protected.

The policy is a JSON file in the store, at `<repo>/.gesta/policy.json`. It is local configuration,
not a tracked file. If it is absent there is no policy. A file that exists and does not parse is
refused instead of ignored, so a typo cannot silently remove the gate.

An optional `"version": 1` pins the schema. A policy without a version is read as version 1 so existing repositories keep working, and an unsupported version is refused instead of being interpreted under rules it did not declare.

```json
{
  "version": 1,
  "required_approvals": 1,
  "sensitive": ["src/crypto/**", "deploy/**"],
  "owners": {
    "src/**": ["alice"],
    "database/**": ["alice", "bob"]
  }
}
```

Fields:

- `required_approvals` (default `0`): distinct signers other than the person pushing or landing.
- `sensitive`: glob patterns for paths that need at least one approval even when
  `required_approvals` is `0`.
- `owners`: pattern to list of names. For every pattern that matches a changed path, at least one
  of the listed names must have approved. If several patterns match the same path, each rule needs
  its owner.

A sign-off counts only if it comes from somebody other than the actor. When the policy has any
active rule, an anonymous push is refused because it cannot supply a named sign-off. Sign-offs are
recorded per changeset with `gesta approve <changeset>`.

The changed paths are the tree difference between the merge base of the old and new tips and the
new tip. For a new branch with no old tip, every path in the new tip is treated as changed.

Every refusal names the rule that failed and the owner names it expected. A refused landing leaves
the target branch where it was.
