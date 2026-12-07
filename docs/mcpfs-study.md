# mcpfs: nghiên cứu và hướng nâng cấp MCP của gesta

Ảnh chụp ngày 07/12/2026: `openai/mcpfs` commit `48b359f59fb58b7d679594d42dadaa205fd2e62c`,
bản phát hành công khai đầu tiên ngày 01/12/2026, Apache-2.0, 2.832 sao, 156 fork, 55 file.
Đây là demo của OpenAI, README tự ghi "not production ready". Nghiên cứu để lấy ý tưởng, không
coi là chuẩn để sao chép nguyên trạng.

## 1. mcpfs làm gì

mcpfs biến một hoặc nhiều MCP server thành filesystem chỉ đọc. Trên Linux, nó mount bằng FUSE
hoặc phục vụ guest qua vhost-user virtio-fs. Mỗi tool trở thành một file thực thi; resource và
skill trở thành file thường; một lệnh `search` tìm trong catalog đã cache.

Ba binary: `mcpfs-fusefs`, `mcpfs-virtiofs`, `mcpfs` (guest helper). Bốn crate: `vfs` (session,
namespace, cache, tool invocation), `ioctl` (ABI gọi tool), `fusefs`, `virtiofs`. Rust edition
2024, `rmcp = 3.6.0`. Cùng một lõi VFS phục vụ hai adapter, đây là điểm đáng học nhất về kiến trúc:
phần khó không nằm ở FUSE mà ở mô hình dữ liệu và vòng đời session.

## 2. Mô hình namespace

Với server quảng bá `foo://a/b/c`, skill `demo`, tool `do_stuff`, cây là:

```text
search
resources/foo/a/b/c
resources/skill/demo/SKILL.md
skills/demo/SKILL.md
skills/demo/references/guide.txt
tools/do_stuff
```

Ba namespace `tools`, `resources`, `skills` được merge qua nhiều server. Tên trùng giữ nguyên
khi duy nhất; trùng thì thành `server:name`; server tên `tools`, `resources`, `skills` bị đổi
thành `~server-`. Resource trùng đường dẫn thì va nhau, không tự đổi tên. Đây là quyết định có
chủ ý: va chạm resource phải lộ ra, không được che.

Tên file không dùng nguyên URI. Scheme, authority, dấu `/`, byte lạ, `%`, `~`, `.` và `..` đều
được mã hóa; component rỗng thành `~empty`; URI không phân cấp thành `~opaque`; query và fragment
nằm sau `~suffix`; component quá dài thành `~sha256-...`. URI gốc và tool name nằm trong xattr.
Đây là cách đúng để đưa định danh ngoài filesystem vào tên file mà không mất dữ liệu.

## 3. Tool như một chương trình

Mỗi tool là script Bash sinh ra từ `inputSchema`:

- `--help` in tên, mô tả và schema, tối đa 64 KiB.
- Có option tên `--query VALUE` hoặc `--query=VALUE`, giá trị JSON được giữ đúng kiểu.
- Không có option thì đọc một object JSON từ stdin; schema object rỗng thì gửi `{}`.
- `--pretty` đổi cách in; `--` tách option của tool khỏi option của wrapper.
- Kết quả: `structuredContent` nếu có, nếu không thì `content`; một text block duy nhất được in
  nguyên văn, còn lại in JSON.
- Lỗi tool, lỗi giao thức hoặc input sai trả exit code khác 0.

Phần thực thi không nằm trong script. Script gọi helper qua ioctl `APPEND`, `RUN`, `NEXT`; daemon
giữ state của từng lần mở. Nhờ vậy đọc script không chạy tool, và mỗi invocation vẫn là một MCP
request riêng. Đây là ranh giới tốt: file là giao diện, daemon là nơi giữ credential và session.

## 4. Cache và tính nhất quán

- Tối đa 256 entry, 16 MiB nội dung resource và MIME cho mỗi server.
- TTL 30 giây; `ttlMs` ngắn hơn của resource được ưu tiên, kể cả 0.
- Mỗi file đang mở giữ snapshot riêng qua seek, partial read, hết TTL và invalidation.
- Đọc lại cùng byte giữ nguyên mtime; byte đổi thì mtime tăng.
- Tool call xong xóa cache resource và skill của server đó.
- Có subscription thì theo dõi tối đa 8 URI đọc gần đây; resource update xóa URI, list change xóa
  cả cache. Không có subscription thì TTL quyết định độ mới.
- Discovery chạy một lần lúc mount; thêm tool hay đổi schema phải remount.

Điểm đáng học: cache gắn với session và với sự kiện, không phải cache toàn cục không bao giờ mất.
Điểm không nên bê nguyên: TTL 30 giây là quá lâu cho một VCS nơi một commit vừa đổi cây.

## 5. Giới hạn và mô hình tin cậy

Các con số có thật trong README và mã:

- 262.144 node tối đa cho toàn mount; 64 MiB catalog chung.
- 64 KiB cho help và bảng option của một tool; 8 MiB input một lần gọi.
- 16 MiB cho một JSON body hoặc SSE event của Streamable HTTP.
- 1.024 file mở, 64 MiB snapshot resource, 64 MiB buffer tool, 8 tool call đồng thời trên virtio-fs.
- Request resource/tool bị hủy sau 5 giây không có phản hồi; tool đã chạy có thể đã đổi trạng thái.
- Mount xử lý catalog ngay, trước khi mở file; server chậm làm chậm cả mount.
- Prompt, sampling, elicitation và OAuth tương tác không có ánh xạ filesystem.

Mô hình tin cậy rất rõ: filesystem chỉ đọc nhưng tool thì chạy. Process đọc được mount và thực thi
tool có thể hành động bằng credential của backend. README khuyên chỉ dùng server tin cậy, dùng
`https://` khi có bearer token vì `http://` gửi token dạng rõ. Đây là bài học bảo mật trực tiếp cho
gesta: đừng để một tính năng tiện dụng vô tình biến quyền đọc repo thành quyền ghi.

## 6. gesta đang ở đâu

gesta là một binary, không daemon, SQLite nhúng, sidecar object/chunk. MCP là stdio, protocol
`2026-07-28`, 12 tool. P9 vừa lập bảng phủ 66 command: 11 command đi qua MCP, phần còn lại là
hành động operator, server dài hạn hoặc báo cáo nên ở CLI.

Điểm mạnh đã có:

- `tools/list` đã trả `ttlMs` 3.600.000 và `cacheScope` `private`.
- Tool schema viết tay, ổn định, không phụ thuộc thư viện sinh code.
- Cùng một lõi repo dùng cho CLI và MCP, nên không có hai định nghĩa "commit là gì".
- Có coverage check và gate 425 bước, nên thêm bề mặt phải thêm test.

Khoảng trống so với mcpfs:

| Năng lực | mcpfs | gesta | Việc nên làm |
| --- | --- | --- | --- |
| Resource | resource thành file, có URI, xattr, cache | chỉ tool | Thêm `resources/list`, `resources/templates/list`, `resources/read` |
| Skill | namespace `skills/`, kiểm SHA-256 | không có | Đưa docs/guide thành resource có digest, không cần namespace riêng |
| Tool ngoài MCP client | script `--help`, JSON stdin | phải gọi MCP | Thêm `gesta mcp call` và catalog sinh launcher |
| Catalog merge | nhiều server, chống trùng tên | một repo | Không cần merge; giữ một repo một server |
| Search catalog | tìm cục bộ trên tên và mô tả | `gesta_grep` tìm nội dung | Thêm `gesta mcp search` tìm trong tool name/description |
| Giới hạn catalog | 64 MiB, 262k node, 64 KiB help | chưa đo | Đo và đặt trần schema trước khi thêm tool |
| Cache resource | TTL, subscription, invalidation | chỉ cache list tool | Cache read resource theo changeset head, xóa khi head đổi |
| An toàn tool | cảnh báo credential, chỉ đọc | thiếu annotation | Thêm `readOnlyHint`, `destructiveHint`, `idempotentHint` |

## 7. Hướng nâng cấp cho gesta

### P10.1: Resource read-only trước, tool sau

Đây là phần đáng làm nhất và ít rủi ro nhất. Đề xuất URI:

```text
gesta://head/README.md
gesta://changeset/<id>/src/main.rs
gesta://branch/<name>/docs/roadmap.md
```

`resources/templates/list` công bố ba mẫu; `resources/read` trả `text` cho file UTF-8 và `blob`
cho file nhị phân, có `mimeType`. `resources/list` chỉ liệt kê root và template, không walk cả cây,
vì một repo lớn có thể vượt 262k node. Resource là read-only, không có đường ghi.

Cache: key theo `(changeset_id, path)`, TTL ngắn 1 đến 5 giây, xóa khi head hoặc branch pointer đổi.
Không dùng TTL 30 giây của mcpfs: một commit vừa tạo phải đọc được ngay. Khi client đọc resource
sau một tool call ghi, server trả version mới vì key đã đổi theo changeset.

Kiểm chứng: một test đọc file qua resource trước và sau commit, thấy nội dung mới; test file nhị phân
trả blob; test path traversal `../../etc/passwd` bị từ chối; test URI sai trả lỗi JSON-RPC đúng.

### P10.2: `gesta mcp call`, cầu nối cho agent không có MCP client

mcpfs dùng script Bash vì nó sống trên Linux. gesta chạy Windows, macOS và Linux, nên đừng sinh
script Bash. Thay vào đó:

```bash
gesta mcp call gesta_status --json
gesta mcp call gesta_read_file --path README.md
gesta mcp call gesta_create_changeset --json '{"message":"..."}'
gesta mcp call --list
gesta mcp search 'changeset'
```

Cùng một hàm dispatch với server stdio, không mở socket, không cần daemon. `--list` in tên, mô tả và
schema; `search` tìm literal trong tên và mô tả. Đây là bản portable của ý tưởng "tool là chương
trình", giữ được một binary và không thêm FUSE.

### P10.3: Trần catalog và phân trang

Trước khi thêm resource và tool, đo `tools/list` hiện tại: số byte JSON, số byte schema lớn nhất,
thời gian sinh. Đặt trần mềm 256 KiB cho toàn catalog, 64 KiB cho một schema. Nếu vượt, `tools/list`
phân trang bằng `nextCursor` thay vì cắt im lặng. mcpfs chọn 64 MiB và 262k node vì nó chứa nhiều
server; gesta nhỏ hơn nhiều, trần thấp hơn là đúng.

### P10.4: Annotation an toàn

Thêm vào mỗi tool:

- `readOnlyHint: true` cho status, log, ls, read_file, diff, blame, grep, brief.
- `destructiveHint: true` cho commit, create_changeset, merge_conflicts nếu có ghi.
- `idempotentHint` theo từng tool.
- `openWorldHint: false` vì gesta chỉ chạm repo cục bộ.

Đây không phải trang trí. Client dùng annotation để quyết định có hỏi người dùng trước khi chạy.
Thiếu annotation thì client phải coi mọi tool là nguy hiểm, làm giảm giá trị của các tool chỉ đọc.

### P10.5: Điều không nên sao chép

- FUSE và virtio-fs: Linux-only, không hợp với mục tiêu một binary chạy Windows/macOS.
- ioctl ABI và script Bash: tăng bề mặt tấn công, khó test trên Windows.
- TTL 30 giây: quá cũ cho VCS.
- Merge nhiều server: gesta là một repo, thêm phức tạp mà không có người dùng.
- Cache tool call: mcpfs không cache kết quả tool; gesta cũng không nên, vì commit và merge không
  idempotent theo thời gian.

## 8. Thứ tự làm và tiêu chí nghiệm thu

1. Đo catalog hiện tại và thêm trần, phân trang. Rẻ, chặn nợ về sau.
2. Thêm annotation read-only và test client thấy đúng.
3. Thêm resource template và `resources/read`, cache theo changeset.
4. Thêm `gesta mcp call --list`, `--json`, `search`.
5. Chỉ sau bốn bước trên mới cân nhắc `resources/subscribe`; P10.1 đã đủ cho daily loop.

Mỗi bước phải có: test JSON-RPC thật, gate xanh, docs cập nhật, và một số đo trước/sau. Không thêm
tool mới khi chưa có annotation và trần catalog.

## 9. Nguồn

- `openai/mcpfs` README, commit `48b359f`: mục Files and names, Tool arguments, Mount cache,
  Invocation ABI, Tests.
- `vfs/src/tree.rs`: mã hóa component, URI thành path, xattr.
- `vfs/src/tool.rs`: sinh script từ inputSchema, giới hạn help và option.
- `vfs/src/cache.rs`: TTL 30 giây, 256 entry, 16 MiB, snapshot.
- `vfs/src/mcp.rs`: discovery, subscription, invalidation, timeout.
- `vfs/src/lib.rs`: giới hạn handle, snapshot, tool input 8 MiB.
- gesta: `src/transport/mcp.rs`, `docs/mcp-coverage.md`, `docs/roadmap.md`.
