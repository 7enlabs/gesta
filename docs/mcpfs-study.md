# mcpfs: a source study and an MCP upgrade plan for gesta

Snapshot taken on 2026-12-07: `openai/mcpfs` at commit `48b359f59fb58b7d679594d42dadaa205fd2e62c`,
the first public release on 2026-12-01, Apache-2.0, 2,832 stars, 156 forks, 55 files. This is an
OpenAI demo whose README says it is "not production ready". The purpose of this study is to borrow
ideas, not to copy the implementation.

## 1. What mcpfs does

mcpfs turns one or more MCP servers into a read-only filesystem. On Linux it mounts through FUSE or
serves a guest over vhost-user virtio-fs. Every tool becomes an executable file; resources and skills
become ordinary files; a local `search` command searches the cached catalog.

Three binaries: `mcpfs-fusefs`, `mcpfs-virtiofs`, `mcpfs` (guest helper). Four crates: `vfs` (session,
namespace, cache, tool invocation), `ioctl` (the tool-call ABI), `fusefs` and `virtiofs`. Rust edition
2024, `rmcp = 3.6.0`. One VFS core serves both adapters. That is the architectural lesson worth keeping:
the hard part is not FUSE, it is the data model and the session lifecycle.

## 2. Namespace model

For a server advertising `foo://a/b/c`, a skill `demo` and a tool `do_stuff`, the tree is:

```text
search
resources/foo/a/b/c
resources/skill/demo/SKILL.md
skills/demo/SKILL.md
skills/demo/references/guide.txt
tools/do_stuff
```

The three namespaces `tools`, `resources` and `skills` are merged across servers. Duplicate names are
kept when unique; duplicates become `server:name`; a server named `tools`, `resources` or `skills` is
renamed to `~server-`. Duplicate resource paths collide and are not renamed. That is deliberate:
resource collisions must be visible, not hidden.

File names are not raw URIs. Scheme, authority, `/`, unusual bytes, `%`, `~`, `.` and `..` are encoded;
an empty component becomes `~empty`; a non-hierarchical URI becomes `~opaque`; query and fragment go
behind `~suffix`; an overlong component becomes `~sha256-...`. The original URI and tool name live in
xattrs. This is the right way to map external identities onto filesystem names without losing data.

## 3. A tool is a program

Each tool is a Bash script generated from its `inputSchema`:

- `--help` prints the name, description and schema, capped at 64 KiB.
- Options are named `--query VALUE` or `--query=VALUE`; JSON values keep their type.
- With no option, the script reads one JSON object from stdin; an empty object schema sends `{}`.
- `--pretty` changes formatting. `--` separates tool options from wrapper options.
- A result is `structuredContent` when present, otherwise `content`; a single text block is printed
  verbatim, anything else is printed as JSON.
- A tool error, protocol error or bad input returns a non-zero exit code.

The script does not execute the tool. It calls a helper through the `APPEND`, `RUN` and `NEXT` ioctls;
the daemon keeps per-open state. Reading a script therefore does not invoke a tool, and each invocation
is still one MCP request. The boundary is good: the file is the interface; the daemon holds the
credentials and the session.

## 4. Cache and consistency

- At most 256 entries and 16 MiB of resource bytes and MIME metadata per server.
- TTL is 30 seconds; a resource's shorter `ttlMs` wins, including zero.
- An open file keeps its own snapshot across seek, partial read, TTL expiry and invalidation.
- Re-reading identical bytes preserves mtime; changed bytes advance it.
- A tool call clears that server's cached resource and skill bytes when it completes.
- With subscriptions, the mount watches up to eight recently read cacheable URIs; a resource update
  evicts that URI, and a list change clears the server's cache. Without subscriptions, TTL decides.
- Discovery runs once at mount. New tools or changed schemas require a remount.

The useful lesson is that the cache is tied to a session and to events, not a global cache that never
expires. The part not to copy is the 30-second TTL: that is far too stale for a VCS where a commit has
just changed the tree.

## 5. Limits and trust model

Real numbers from the README and source:

- At most 262,144 nodes per mount; 64 MiB for the whole catalog.
- 64 KiB for one tool's help and option table; 8 MiB for one tool input.
- 16 MiB for one JSON body or SSE event over Streamable HTTP.
- 1,024 open files, 64 MiB of resource snapshots, 64 MiB of tool buffers, 8 concurrent tool calls over
  virtio-fs.
- A resource read or tool call is cancelled after five seconds without a response; a timed-out tool may
  already have changed remote state.
- Mount work runs during catalog discovery, before a file is opened; a slow server slows the mount.
- Prompts, sampling, elicitation and interactive OAuth have no filesystem mapping.

The trust model is explicit: the filesystem is read-only, but tools execute. A process that can read
the mount and run a tool can act with the backend's credentials. The README says to use only trusted
servers and `https://` when a bearer token is involved, because `http://` sends the token in clear.
That is a direct security lesson for gesta: a convenience feature must not turn read access into write
access by accident.

## 6. Where gesta stands

gesta is one binary, no daemon, embedded SQLite and a sidecar object/chunk store. MCP is stdio,
protocol `2026-07-28`, with 12 tools. P9 added a coverage table for 66 commands: 11 commands travel
through MCP, and the rest are operator actions, long-running servers or reports that belong in a shell.

Existing strengths:

- `tools/list` already returns `ttlMs` 3,600,000 and `cacheScope` `private`.
- Tool schemas are written by hand and are stable, with no generated code dependency.
- The CLI and MCP share one repository core, so there are not two definitions of "commit".
- A coverage check and a 425-step gate mean a new surface must come with tests.

Gaps against mcpfs:

| Capability | mcpfs | gesta before P10.1 | Work to do |
| --- | --- | --- | --- |
| Resources | resource files with URI, xattr, cache | tools only | Add `resources/list`, `resources/templates/list`, `resources/read` |
| Skills | `skills/` namespace, SHA-256 checked | none | Expose docs/guides as resources with a digest |
| Tool outside an MCP client | script with `--help`, JSON stdin | requires an MCP client | Add `gesta mcp call` and a generated launcher |
| Catalog merge | many servers, collision rules | one repository | Not needed; keep one repository per server |
| Catalog search | local search over names and descriptions | `gesta_grep` searches content | Add `gesta mcp search` over tool names/descriptions |
| Catalog limits | 64 MiB, 262k nodes, 64 KiB help | unmeasured | Measure and cap schemas before adding tools |
| Resource cache | TTL, subscription, invalidation | tools/list hint only | Cache resource reads by changeset; invalidate on head change |
| Tool safety | credential warning, read-only FS | no annotations | Add `readOnlyHint`, `destructiveHint`, `idempotentHint` |

## 7. Upgrade plan for gesta

### P10.1: read-only resources first, tools later

This is the highest-value, lowest-risk step. Proposed URIs:

```text
gesta://head/README.md
gesta://changeset/<id>/src/main.rs
gesta://branch/<name>/docs/roadmap.md
```

`resources/templates/list` publishes the three shapes. `resources/read` returns `text` for UTF-8 and a
base64 `blob` for binary bytes, with a `mimeType`. `resources/list` lists only the root and templates,
not the whole tree, because a large repository can exceed 262k nodes. Resources are read-only: there is
no write path.

Cache design: key by `(changeset_id, path)`, use a short TTL of 1 to 5 seconds, and clear on a head or
branch pointer change. Do not copy mcpfs's 30-second TTL: a commit just created must be readable at
once. After a write tool, the changed changeset gives a new key, so the next read sees the new bytes.

Acceptance: a test reads a resource before and after a commit and sees the new content; a binary file
returns a blob; a traversal such as `../../etc/passwd` is refused; a bad URI returns the right JSON-RPC
error.

### P10.2: `gesta mcp call`, a bridge for agents without an MCP client

mcpfs uses Bash scripts because it lives on Linux. gesta runs on Windows, macOS and Linux, so do not
generate Bash. Use:

```bash
gesta mcp call gesta_status --json
gesta mcp call gesta_read_file --path README.md
gesta mcp call gesta_create_changeset --json '{"message":"..."}'
gesta mcp call --list
gesta mcp search 'changeset'
```

The same dispatch as the stdio server, with no socket and no daemon. `--list` prints names,
descriptions and schemas; `search` finds a literal in names and descriptions. This is the portable
version of "a tool is a program" while keeping one binary and no FUSE.

### P10.3: catalog cap and pagination

Before adding resources and tools, measure the current `tools/list`: JSON bytes, largest schema bytes
and generation time. Set a soft cap of 256 KiB for the catalog and 64 KiB for one schema. When the cap
is exceeded, `tools/list` pages with `nextCursor` instead of silently truncating. mcpfs chose 64 MiB
and 262k nodes because it merges many servers; gesta is much smaller, so a lower cap is correct.

### P10.4: safety annotations

Add to every tool:

- `readOnlyHint: true` for status, log, ls, read_file, diff, blame, grep and brief.
- `destructiveHint: true` for commit, create_changeset and merge when they write.
- `idempotentHint` per tool.
- `openWorldHint: false` because gesta touches only the local repository.

This is not decoration. A client uses annotations to decide whether to ask a person before running a
tool. Without annotations every tool looks dangerous, which makes the read-only tools less useful.

### P10.5: what not to copy

- FUSE and virtio-fs: Linux-only, incompatible with one binary on Windows and macOS.
- ioctl ABI and Bash scripts: more attack surface, difficult to test on Windows.
- A 30-second TTL: too stale for a VCS.
- Multi-server merging: gesta is one repository; the complexity has no user.
- Tool-result caching: mcpfs does not cache tool results, and gesta should not either, because commits
  and merges are not idempotent over time.

## 8. Order of work and acceptance

1. Measure the catalog and add the cap and pagination. Cheap, and prevents future debt.
2. Add read-only annotations and a test that a client sees them.
3. Add resource templates and `resources/read`, keyed by changeset.
4. Add `gesta mcp call --list`, `--json` and `search`.
5. Only then consider `resources/subscribe`; P10.1 is enough for the daily loop.

Each step needs a real JSON-RPC test, a green gate, updated docs and a before/after measurement. Do not
add a new tool before annotations and a catalog cap exist.

## 9. Sources

- `openai/mcpfs` README at commit `48b359f`: sections Files and names, Tool arguments, Mount cache,
  Invocation ABI, Tests.
- `vfs/src/tree.rs`: component encoding, URI to path, xattrs.
- `vfs/src/tool.rs`: script generation from inputSchema, help and option limits.
- `vfs/src/cache.rs`: 30-second TTL, 256 entries, 16 MiB, snapshots.
- `vfs/src/mcp.rs`: discovery, subscriptions, invalidation, timeout.
- `vfs/src/lib.rs`: handle, snapshot and 8 MiB tool-input limits.
- gesta: `src/transport/mcp.rs`, `docs/mcp-coverage.md`, `docs/roadmap.md`.

## 10. Status after the study

On 2026-12-07 the first four steps landed in gesta's MCP surface: catalog cap and pagination,
`readOnlyHint`/`destructiveHint` annotations, read-only resources with three URI templates, and
`gesta mcp call` plus `gesta mcp search`. Step 5, `resources/subscribe`, remains open until there is a
real client need.
